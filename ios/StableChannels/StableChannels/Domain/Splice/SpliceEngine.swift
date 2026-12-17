import Foundation

/// Minimal channel snapshot needed for splice validation, funding lookup, and surplus checks.
struct SpliceChannelSnapshot: Equatable {
    let channelId: String
    let userChannelId: String
    let counterpartyNodeId: String
    let isChannelReady: Bool
    let outboundCapacityMsat: UInt64
    let nextOutboundHtlcLimitMsat: UInt64
    let confirmations: UInt32?
    let fundingTxid: String?
    let fundingVout: UInt32?
}

/// Outpoint value free of `LDKNode` types.
struct SpliceOutpoint: Equatable {
    let txid: String
    let vout: UInt32
}

/// Unique key identifying a Lightning channel for `O(1)` live-funding lookups.
struct SpliceChannelLookupKey: Hashable {
    let userChannelId: String
    let channelId: String
}

/// Result of classifying an inbound `spliceNegotiated` event against persisted operations.
enum PendingSpliceOwnership: Equatable {
    case userMove
    case lspSplice
    case unmatched
}

/// Decision for handling an LDK `spliceNegotiationFailed` event.
enum SpliceNegotiationFailureAction: Equatable {
    case keepNegotiatedSplice(txid: String)
    case logLspSpliceFailed
    case failPendingMove
}

/// Result of checking whether an outgoing spend or splice-out consumes unsettled LSP surplus.
struct UnsettledSurplusCheck: Equatable {
    let owedUSD: Double?
    let missingChannelTotal: Int?
}

/// Pure domain rules for splice target selection, recovery lookups, ownership classification,
/// negotiation failures, and unsettled-surplus spend guards.
enum SpliceEngine {
    /// Returns the single confirmed ready channel eligible for Move splice-in. A zero-conf channel
    /// is ready before its funding reaches the chain, and a splice of it could never broadcast (#467).
    static func moveTargetChannel(in channels: [SpliceChannelSnapshot]) -> SpliceChannelSnapshot? {
        channels.first {
            ChannelPresence.isMoveTarget(isChannelReady: $0.isChannelReady, confirmations: $0.confirmations)
        }
    }

    /// Returns the single live funding outpoint for `(userChannelId, channelId)`, or `nil` when absent or ambiguous.
    static func liveFunding(
        in channels: [SpliceChannelSnapshot],
        userChannelId: String,
        channelId: String
    ) -> SpliceOutpoint? {
        var match: SpliceChannelSnapshot?
        for channel in channels where channel.userChannelId == userChannelId && channel.channelId == channelId {
            if match != nil { return nil }
            match = channel
        }
        guard let txid = match?.fundingTxid, let vout = match?.fundingVout else { return nil }
        return SpliceOutpoint(txid: txid, vout: vout)
    }

    /// Indexes live channel fundings once in `O(C)` so batch recovery runs in `O(E + C)` instead of
    /// scanning `channels` per pending event; duplicate keys resolve to `nil` (ambiguous).
    static func liveFundingIndex(in channels: [SpliceChannelSnapshot]) -> [SpliceChannelLookupKey: SpliceOutpoint] {
        var resolved: [SpliceChannelLookupKey: SpliceOutpoint?] = [:]
        resolved.reserveCapacity(channels.count)
        for channel in channels {
            let key = SpliceChannelLookupKey(
                userChannelId: channel.userChannelId,
                channelId: channel.channelId
            )
            if resolved.index(forKey: key) != nil {
                resolved[key] = .some(nil)
            } else if let txid = channel.fundingTxid, let vout = channel.fundingVout {
                resolved[key] = .some(SpliceOutpoint(txid: txid, vout: vout))
            } else {
                resolved[key] = .some(nil)
            }
        }
        return resolved.compactMapValues { $0 }
    }

    /// Classifies a persisted negotiation as a user Move, an LSP splice, or an unmatched event.
    static func classifyPendingSplice(isPendingUserMove: Bool, isLspSplice: Bool) -> PendingSpliceOwnership {
        if isPendingUserMove { return .userMove }
        if isLspSplice { return .lspSplice }
        return .unmatched
    }

    /// Determines how to process an LDK `spliceNegotiationFailed` notification.
    static func negotiationFailureAction(
        capturedTxid: String?,
        expectsLspSplice: Bool,
        lspHoldsMove: Bool
    ) -> SpliceNegotiationFailureAction {
        if let capturedTxid, !capturedTxid.isEmpty {
            return .keepNegotiatedSplice(txid: capturedTxid)
        }
        if expectsLspSplice || lspHoldsMove {
            return .logLspSpliceFailed
        }
        return .failPendingMove
    }

    /// Returns `nil` when spending `amountSats` is allowed, or the owed USD when blocked by LSP surplus.
    static func evaluateUnsettledSurplus(
        stableChannel: StableChannel,
        price: Double,
        amountSats: UInt64,
        overrideCapacityMsat: UInt64?,
        channels: [SpliceChannelSnapshot]
    ) -> UnsettledSurplusCheck? {
        guard stableChannel.isStableReceiver, !stableChannel.userChannelId.isEmpty else { return nil }
        guard price > 0.0 else { return nil }
        guard StabilityService.spendConsumesLspSurplus(stableChannel, price: price, amountSats: amountSats) else {
            return nil
        }

        let matchingChannel = channels.first {
            $0.isChannelReady && $0.userChannelId == stableChannel.userChannelId
        }
        let missingChannelTotal = matchingChannel == nil ? channels.count : nil
        // When remaining residue cannot be settled via keysend (only unspendable reserve remains or
        // next outbound HTLC limit is 0), release the guard so user funds never stay permanently trapped.
        let capacity = overrideCapacityMsat ?? matchingChannel.map {
            min($0.outboundCapacityMsat, $0.nextOutboundHtlcLimitMsat)
        }
        if let capacity, capacity == 0 {
            return missingChannelTotal.map { UnsettledSurplusCheck(owedUSD: nil, missingChannelTotal: $0) }
        }
        let owedUSD = BitcoinUnits.usd(sats: stableChannel.backingSats, price: price) - stableChannel.expectedUSD.amount
        return UnsettledSurplusCheck(owedUSD: owedUSD, missingChannelTotal: missingChannelTotal)
    }

    /// Avoids bumping `spliceGeneration` when resuming an already-active confirmation monitor.
    static func shouldSkipGenerationBumpOnResume(
        monitorActive: Bool,
        monitoredTxid: String?,
        resumedTxid: String?
    ) -> Bool {
        let normalizedResumed = resumedTxid?.trimmingCharacters(in: .whitespacesAndNewlines)
        return monitorActive && monitoredTxid != nil && monitoredTxid == normalizedResumed
    }
}
