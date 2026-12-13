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
    case zeroSettlementAmount(dollarsFromPar: Double, missingReadyChannel: Bool)
    case staleLightningSync(syncAgeSecs: UInt64?, cap: SettlementCap?)

    var auditReason: String? {
        switch self {
        case .databaseUnavailable, .pendingSendInFlight: return nil
        case .quarantinedPrice: return "quarantined_price"
        case .stalePrice: return "stale_price"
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

    static func decide(_ snapshot: StabilitySnapshot) -> SettlementIntent {
        guard snapshot.hasDatabase else {
            return .skip(.databaseUnavailable)
        }
        guard !snapshot.hasPendingSendInFlight else {
            return .skip(.pendingSendInFlight)
        }
        if snapshot.isPriceQuarantined {
            return .skip(.quarantinedPrice)
        }
        guard snapshot.isPriceTrusted,
              !snapshot.isPriceStale,
              snapshot.price.isFinite,
              snapshot.price > 0 else {
            return .skip(.stalePrice)
        }
        guard !snapshot.channels.isEmpty else {
            return .noAction(.noChannels)
        }
        guard snapshot.stableChannel.expectedUSD.amount > 0
            || snapshot.stableChannel.backingSats > 0 else {
            return .noAction(.noPosition)
        }

        let checkResult = StabilityService.checkStabilityAction(
            snapshot.stableChannel,
            price: snapshot.price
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

        guard snapshot.nowSecs - snapshot.stableChannel.lastStabilityPayment
            >= Int64(Constants.stabilityPaymentCooldownSecs) else {
            return .noAction(.cooldown)
        }

        let readyChannel = matchingReadyChannel(
            in: snapshot.channels,
            userChannelId: snapshot.stableChannel.userChannelId
        )
        let amountMsat: UInt64 = readyChannel.map {
            settlementAmountMsat(
                dollarsFromPar: checkResult.dollarsFromPar,
                price: snapshot.price,
                readyChannel: $0
            )
        } ?? 0

        guard amountMsat > 0 else {
            return .skip(.zeroSettlementAmount(
                dollarsFromPar: checkResult.dollarsFromPar,
                missingReadyChannel: readyChannel == nil
            ))
        }

        let uncappedMsat = StabilityService.calculateSettlementAmountMsat(
            dollarsFromPar: checkResult.dollarsFromPar,
            price: snapshot.price
        )
        let cap: SettlementCap? = amountMsat < uncappedMsat
            ? SettlementCap(uncappedMsat: uncappedMsat, cappedMsat: amountMsat)
            : nil

        guard let syncAge = snapshot.lightningSyncAgeSecs,
              syncAge <= Constants.stabilityMaxLightningSyncAgeSecs else {
            return .skip(.staleLightningSync(syncAgeSecs: snapshot.lightningSyncAgeSecs, cap: cap))
        }

        let direction: SettlementDirection = snapshot.stableChannel.isStableReceiver ? .userToLsp : .lspToUser
        return .pay(SettlementDecision(
            amountMsat: amountMsat,
            direction: direction,
            price: snapshot.price,
            dollarsFromPar: checkResult.dollarsFromPar,
            percentFromPar: checkResult.percentFromPar,
            cap: cap
        ))
    }
}
