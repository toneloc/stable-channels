import Foundation

/// Minimal channel state needed to evaluate and size a stability settlement.
struct StabilityChannelState: Equatable {
    let userChannelId: String
    let isChannelReady: Bool
    let outboundCapacityMsat: UInt64
    let nextOutboundHtlcLimitMsat: UInt64?
}

/// Direction of a stability settlement payment.
enum SettlementDirection: String, Equatable {
    case userToLsp = "user_to_lsp"
    case lspToUser = "lsp_to_user"
}

/// Uncapped vs. capacity-capped settlement amounts when bounded by channel or HTLC limits.
struct SettlementCap: Equatable {
    let uncappedMsat: UInt64
    let cappedMsat: UInt64

    var residueMsat: UInt64 {
        uncappedMsat - cappedMsat
    }
}

/// Payload for a stability payment that `AppState` should execute.
struct SettlementDecision: Equatable {
    let amountMsat: UInt64
    let direction: SettlementDirection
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

/// Outcome of a pure stability check.
enum SettlementIntent: Equatable {
    case noAction(StabilityNoActionReason)
    case skip(StabilitySkipReason)
    case pay(SettlementDecision)
}

/// Pure point-in-time inputs read by `StabilityEngine.decide(_:)`.
struct StabilitySnapshot: Equatable {
    let hasDatabase: Bool
    let hasPendingSendInFlight: Bool
    let price: Double
    let isPriceTrusted: Bool
    let isPriceQuarantined: Bool
    let isPriceStale: Bool
    let stableChannel: StableChannel
    let channels: [StabilityChannelState]
    let lightningSyncAgeSecs: UInt64?
    let nowSecs: Int64
    var awaitingLspBooks: Bool = false
}

/// First-pass inputs that require neither channel capacity mapping nor an FFI sync-age read.
struct StabilityPreflightInputs: Equatable {
    let hasDatabase: Bool
    let hasPendingSendInFlight: Bool
    let price: Double
    let isPriceTrusted: Bool
    let isPriceQuarantined: Bool
    let isPriceStale: Bool
    let hasAnyChannel: Bool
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
        readAwaitsLspBooks: () -> Bool = { false }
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
        guard inputs.isPriceTrusted,
              !inputs.isPriceStale,
              inputs.price.isFinite,
              inputs.price > 0 else {
            return .skip(.stalePrice)
        }
        guard inputs.hasAnyChannel else {
            return .noAction(.noChannels)
        }
        guard inputs.stableChannel.expectedUSD.amount > 0
            || inputs.stableChannel.backingSats > 0 else {
            return .noAction(.noPosition)
        }

        let checkResult = StabilityService.checkStabilityAction(
            inputs.stableChannel,
            price: inputs.price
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
        isStableReceiver: Bool,
        channels: [StabilityChannelState],
        userChannelId: String,
        readSyncAge: () -> UInt64?
    ) -> SettlementIntent {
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

        let direction: SettlementDirection = isStableReceiver ? .userToLsp : .lspToUser
        return .pay(SettlementDecision(
            amountMsat: amountMsat,
            direction: direction,
            price: price,
            dollarsFromPar: dollarsFromPar,
            percentFromPar: percentFromPar,
            cap: cap
        ))
    }

    static func decide(_ snapshot: StabilitySnapshot) -> SettlementIntent {
        let outcome = preflight(StabilityPreflightInputs(
            hasDatabase: snapshot.hasDatabase,
            hasPendingSendInFlight: snapshot.hasPendingSendInFlight,
            price: snapshot.price,
            isPriceTrusted: snapshot.isPriceTrusted,
            isPriceQuarantined: snapshot.isPriceQuarantined,
            isPriceStale: snapshot.isPriceStale,
            hasAnyChannel: !snapshot.channels.isEmpty,
            stableChannel: snapshot.stableChannel,
            nowSecs: snapshot.nowSecs
        ), readAwaitsLspBooks: { snapshot.awaitingLspBooks })
        switch outcome {
        case .noAction(let reason):
            return .noAction(reason)
        case .skip(let reason):
            return .skip(reason)
        case let .needsChannelSizing(dollarsFromPar, percentFromPar):
            return finalizeDecision(
                dollarsFromPar: dollarsFromPar,
                percentFromPar: percentFromPar,
                price: snapshot.price,
                isStableReceiver: snapshot.stableChannel.isStableReceiver,
                channels: snapshot.channels,
                userChannelId: snapshot.stableChannel.userChannelId,
                readSyncAge: { snapshot.lightningSyncAgeSecs }
            )
        }
    }
}
