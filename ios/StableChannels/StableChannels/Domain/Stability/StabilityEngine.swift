import Foundation

/// Minimal channel state needed to evaluate and size a stability settlement.
struct StabilityChannelState: Equatable {
    let userChannelId: String
    let isChannelReady: Bool
    let outboundCapacityMsat: UInt64
    let nextOutboundHtlcLimitMsat: UInt64?
}

/// Uncapped vs. capacity-capped settlement amounts when bounded by channel or HTLC limits.
struct SettlementCap: Equatable {
    let uncappedMsat: UInt64
    let cappedMsat: UInt64

    var residueMsat: UInt64 {
        uncappedMsat - cappedMsat
    }
}

/// Payload for a user-to-LSP stability settlement executed by `StabilityCoordinator`.
struct SettlementDecision: Equatable {
    let amountMsat: UInt64
    let price: Double
    let dollarsFromPar: Double
    let percentFromPar: Double
    let cap: SettlementCap?
}

/// Why a stability tick produced no action without logging a skip warning.
enum StabilityNoActionReason: Equatable {
    case noChannels
    case noPosition
    case withinThreshold
    case highRisk
    case counterpartyOwes
    case cooldown
}

/// Why a stability tick skipped sending a payment.
enum StabilitySkipReason: Equatable {
    case databaseUnavailable
    case pendingSendInFlight
    case quarantinedPrice
    case stalePrice
    case awaitingLspBooks
    case zeroSettlementAmount(dollarsFromPar: Double, missingReadyChannel: Bool)
    case staleLightningSync(syncAgeSecs: UInt64?, cap: SettlementCap?)

    var auditReason: String? {
        switch self {
        case .databaseUnavailable, .pendingSendInFlight: return nil
        case .quarantinedPrice: return "quarantined_price"
        case .stalePrice: return "stale_price"
        case .awaitingLspBooks: return "awaiting_lsp_books"
        case .zeroSettlementAmount: return "zero_settlement_amount"
        case .staleLightningSync: return "stale_lightning_sync"
        }
    }
}

/// Outcome of evaluating channel sizing and Lightning sync freshness on a `.pay`-eligible tick.
enum StabilityFinalDecision: Equatable {
    case skip(StabilitySkipReason)
    case pay(SettlementDecision)
}

/// First-pass inputs that require neither channel capacity mapping nor an FFI sync-age read.
struct StabilityPreflightInputs: Equatable {
    let hasDatabase: Bool
    let hasPendingSendInFlight: Bool
    let accountingPrice: Double
    let isPriceQuarantined: Bool
    let stableChannel: StableChannel
    let nowSecs: Int64
}

/// Outcome of gate evaluation before channel sizing and sync freshness are read.
enum StabilityPreflightOutcome: Equatable {
    case noAction(StabilityNoActionReason)
    case skip(StabilitySkipReason)
    case needsChannelSizing(dollarsFromPar: Double, percentFromPar: Double)
}

/// Pure decision engine for foreground stability checks; delegates math and par rules to `StabilityService`.
enum StabilityEngine {
    /// Finds the channel that backs `userChannelId` (or any ready channel when `userChannelId` is empty).
    static func matchingReadyChannel(
        in channels: [StabilityChannelState],
        userChannelId: String
    ) -> StabilityChannelState? {
        channels.first {
            $0.isChannelReady && (userChannelId.isEmpty || $0.userChannelId == userChannelId)
        }
    }

    /// Sizes a settlement payment against `readyChannel`'s outbound capacity and HTLC limit.
    static func settlementAmountMsat(
        dollarsFromPar: Double,
        price: Double,
        readyChannel: StabilityChannelState
    ) -> UInt64 {
        StabilityService.calculateSettlementAmountMsat(
            dollarsFromPar: dollarsFromPar,
            price: price,
            outboundCapacityMsat: readyChannel.outboundCapacityMsat,
            nextOutboundHtlcLimitMsat: readyChannel.nextOutboundHtlcLimitMsat
        )
    }

    /// Re-evaluates and sizes a settlement against `channels` after reloading books from DB.
    static func recheckSettlement(
        channel: StableChannel,
        price: Double,
        in channels: [StabilityChannelState]
    ) -> (amountMsat: UInt64, missingReadyChannel: Bool) {
        let check = StabilityService.checkStabilityAction(channel, price: price)
        guard check.action == .pay else { return (0, false) }
        guard let readyChannel = matchingReadyChannel(in: channels, userChannelId: channel.userChannelId) else {
            return (0, true)
        }
        return (
            settlementAmountMsat(dollarsFromPar: check.dollarsFromPar, price: price, readyChannel: readyChannel),
            false
        )
    }

    static func preflight(
        _ inputs: StabilityPreflightInputs,
        hasAnyChannel: () -> Bool,
        readAwaitsLspBooks: () -> Bool
    ) -> StabilityPreflightOutcome {
        guard inputs.hasDatabase else {
            return .skip(.databaseUnavailable)
        }
        guard !inputs.hasPendingSendInFlight else {
            return .skip(.pendingSendInFlight)
        }
        if inputs.isPriceQuarantined {
            return .skip(.quarantinedPrice)
        }
        guard inputs.accountingPrice.isFinite, inputs.accountingPrice > 0 else {
            return .skip(.stalePrice)
        }
        guard hasAnyChannel() else {
            return .noAction(.noChannels)
        }
        guard inputs.stableChannel.expectedUSD.amount > 0
            || inputs.stableChannel.backingSats > 0 else {
            return .noAction(.noPosition)
        }

        let checkResult = StabilityService.checkStabilityAction(
            inputs.stableChannel,
            price: inputs.accountingPrice
        )
        switch checkResult.action {
        case .stable:
            return .noAction(.withinThreshold)
        case .highRiskNoAction:
            return .noAction(.highRisk)
        case .checkOnly:
            return .noAction(.counterpartyOwes)
        case .pay:
            break
        }

        if readAwaitsLspBooks() {
            return .skip(.awaitingLspBooks)
        }

        guard inputs.nowSecs - inputs.stableChannel.lastStabilityPayment
            >= Int64(Constants.stabilityPaymentCooldownSecs) else {
            return .noAction(.cooldown)
        }

        return .needsChannelSizing(
            dollarsFromPar: checkResult.dollarsFromPar,
            percentFromPar: checkResult.percentFromPar
        )
    }

    static func finalizeDecision(
        dollarsFromPar: Double,
        percentFromPar: Double,
        price: Double,
        channels: [StabilityChannelState],
        userChannelId: String,
        readSyncAge: () -> UInt64?
    ) -> StabilityFinalDecision {
        let readyChannel = matchingReadyChannel(in: channels, userChannelId: userChannelId)
        let amountMsat: UInt64 = readyChannel.map {
            settlementAmountMsat(dollarsFromPar: dollarsFromPar, price: price, readyChannel: $0)
        } ?? 0

        guard amountMsat > 0 else {
            return .skip(.zeroSettlementAmount(
                dollarsFromPar: dollarsFromPar,
                missingReadyChannel: readyChannel == nil
            ))
        }

        let uncappedMsat = StabilityService.calculateSettlementAmountMsat(
            dollarsFromPar: dollarsFromPar,
            price: price
        )
        let cap: SettlementCap? = amountMsat < uncappedMsat
            ? SettlementCap(uncappedMsat: uncappedMsat, cappedMsat: amountMsat)
            : nil

        let syncAge = readSyncAge()
        guard let syncAge, syncAge <= Constants.stabilityMaxLightningSyncAgeSecs else {
            return .skip(.staleLightningSync(syncAgeSecs: syncAge, cap: cap))
        }

        return .pay(SettlementDecision(
            amountMsat: amountMsat,
            price: price,
            dollarsFromPar: dollarsFromPar,
            percentFromPar: percentFromPar,
            cap: cap
        ))
    }
}

extension StabilityService {
    /// The peg check Stable Position shows, nil while there is no price or no stable position to check.
    static func pegStatus(_ sc: StableChannel, price: Double) -> StabilityCheckResult? {
        guard price > 0, sc.expectedUSD.amount > 0 else { return nil }
        return checkStabilityAction(sc, price: price)
    }
}
