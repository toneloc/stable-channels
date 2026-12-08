import Foundation
import LDKNode

/// Funds from a closed channel that are not in the onchain wallet yet (#358). After a force close
/// they are timelocked on chain, then LDK sweeps them to the wallet. Open channels are left out. A
/// coop close pays straight to the wallet, so it is left out whether or not it has confirmed. A
/// sweep is counted until LDK broadcasts it: the wallet counts it from its next sync.
struct ClosedChannelFunds: Equatable {
    let amountSats: UInt64
    let blocksLeft: UInt32?
    /// The part in sweeps LDK has not broadcast. The rest is in LDK's lightning balance.
    var sweepSats: UInt64 = 0

    /// Only the sweeps LDK has not broadcast, for a total that counts LDK's lightning balance.
    var sweepsOnly: ClosedChannelFunds? {
        sweepSats > 0 ? ClosedChannelFunds(amountSats: sweepSats, blocksLeft: nil, sweepSats: sweepSats) : nil
    }

    /// Without the sweeps LDK has not broadcast, for a total that counts them.
    var withoutSweeps: ClosedChannelFunds? {
        amountSats > sweepSats ? ClosedChannelFunds(amountSats: amountSats - sweepSats, blocksLeft: blocksLeft) : nil
    }

    /// Whether LDK still handles a close itself. Its sweep counts until it confirms, though the card
    /// leaves it out once it is broadcast.
    static func ldkHandlesClose(_ ldk: ClosedChannelFunds?, pendingSweeps: [PendingSweepBalance]) -> Bool {
        ldk != nil || pendingSweeps.contains {
            if case .broadcastAwaitingConfirmation = $0 { return true }
            return false
        }
    }

    /// Sweeps LDK has not broadcast yet. A broadcast sweep is left out, as the wallet counts it once it
    /// sees the tx. LDK re-signs an unconfirmed sweep each block to a new wallet address, so its latest
    /// txid is often not the one the mempool and the wallet have.
    static func unbroadcastSweepSats(_ pendingSweeps: [PendingSweepBalance]) -> UInt64 {
        pendingSweeps.reduce(0) { sum, sweep in
            if case let .pendingBroadcast(_, amount) = sweep { return sum + amount }
            return sum
        }
    }

    /// What LDK's Lightning balance counts for `channelIds`. A channel that closed with a funding that never
    /// reached the network holds nothing, yet LDK lists its amount until it sees a close on chain that cannot come.
    static func neverFundedSats(_ lightningBalances: [LightningBalance], channelIds: Set<String>) -> UInt64 {
        lightningBalances.reduce(0) { sum, balance in
            if case let .claimableOnChannelClose(channelId, _, amount, _, _, _, _, _) = balance,
               channelIds.contains(channelId) { return sum + amount }
            return sum
        }
    }

    static func isCooperative(_ reason: ClosureReason?) -> Bool {
        switch reason {
        case .legacyCooperativeClosure, .counterpartyInitiatedCooperativeClosure,
             .locallyInitiatedCooperativeClosure:
            true
        default:
            false
        }
    }

    static func from(
        lightningBalances: [LightningBalance],
        pendingSweeps: [PendingSweepBalance],
        openChannelIds: Set<String>,
        coopClosedChannelIds: Set<String>,
        currentHeight: UInt32
    ) -> ClosedChannelFunds? {
        var amountSats: UInt64 = 0
        var unlockHeight: UInt32?
        for balance in lightningBalances {
            switch balance {
            // The wallet shows a coop close as soon as it sees the close tx.
            case let .claimableOnChannelClose(channelId, _, amount, _, _, _, _, _):
                if openChannelIds.contains(channelId) || coopClosedChannelIds.contains(channelId) { continue }
                amountSats += amount
            case let .claimableAwaitingConfirmations(_, _, amount, confirmationHeight, source):
                if source == .coopClose { continue }
                amountSats += amount
                unlockHeight = max(unlockHeight ?? confirmationHeight, confirmationHeight)
            case let .contentiousClaimable(_, _, amount, _, _, _):
                amountSats += amount
            // Counted as LDK's claimable_amount_satoshis counts them: an HTLC of our own payment, or
            // one waiting for a preimage, may never come back to us. An open channel lists its
            // pending HTLCs too.
            case let .maybeTimeoutClaimableHtlc(channelId, _, amount, _, _, outboundPayment):
                if outboundPayment || openChannelIds.contains(channelId) { continue }
                amountSats += amount
            case .maybePreimageClaimableHtlc:
                break
            case let .counterpartyRevokedOutputClaimable(_, _, amount):
                amountSats += amount
            }
        }
        let sweepSats = unbroadcastSweepSats(pendingSweeps)
        amountSats += sweepSats
        guard amountSats > 0 else { return nil }
        return ClosedChannelFunds(
            amountSats: amountSats,
            blocksLeft: unlockHeight.map { $0 > currentHeight ? $0 - currentHeight : 0 },
            sweepSats: sweepSats
        )
    }

    /// "1 block (about 10 minutes)", "288 blocks (about 2 days)", rounding up.
    static func blocksText(_ blocks: UInt32) -> String {
        let minutes = blocks * 10
        let about = if minutes < 60 {
            "\(minutes) minutes"
        } else if minutes < 24 * 60 {
            count((minutes + 59) / 60, "hour")
        } else {
            count((minutes + 24 * 60 - 1) / (24 * 60), "day")
        }
        return "\(count(blocks, "block")) (about \(about))"
    }

    private static func count(_ n: UInt32, _ unit: String) -> String {
        n == 1 ? "1 \(unit)" : "\(n) \(unit)s"
    }

    /// LDK's funds when it tracks a close, else what the on-chain recovery found (#364).
    static func orRecovered(_ ldk: ClosedChannelFunds?, recoveredSats: UInt64) -> ClosedChannelFunds? {
        ldk ?? (recoveredSats > 0 ? ClosedChannelFunds(amountSats: recoveredSats, blocksLeft: nil) : nil)
    }

    func message(btcPrice: Double) -> String {
        let amount = btcPrice > 0
            ? (Double(amountSats) / Double(Constants.satsInBTC) * btcPrice).usdFormatted
            : "\(amountSats.btcSpacedFormatted) BTC"
        let safe = String(
            localized: "info_closed_channel_safe",
            defaultValue: "\(amount) is safe on the Bitcoin blockchain."
        )
        let timing = if let blocksLeft, blocksLeft > 0 {
            String(
                localized: "info_closed_channel_unlocks",
                defaultValue: "It unlocks in \(Self.blocksText(blocksLeft)), then moves to your onchain wallet automatically."
            )
        } else {
            String(
                localized: "info_closed_channel_moves",
                defaultValue: "It moves to your onchain wallet automatically, which can take about a day."
            )
        }
        let keep = String(
            localized: "info_closed_channel_keep_app",
            defaultValue: "Keep the app installed until it arrives."
        )
        return "\(safe) \(timing) \(keep)"
    }
}

/// Text rules for the emergency force close sheet (#363).
enum ForceCloseConfirmation {
    static let phrase = "FORCE CLOSE"

    static func isConfirmed(_ input: String) -> Bool {
        input.trimmingCharacters(in: .whitespaces) == phrase
    }
}

/// The emergency close (#363): a normal close while the LSP is online, otherwise a force close. LDK
/// refuses a normal close while one is under way, also after a restart or when the LSP started it, so a
/// close under way is forced, as is a normal close that LDK refuses.
enum EmergencyClose {
    /// Why the emergency close is off while a move is not final (#456).
    static var movePending: String {
        String(
            localized: "info_force_close_move_pending",
            defaultValue: "Not available until the provider finishes your move."
        )
    }

    /// A force close refused because a move is not final.
    struct MovePending: LocalizedError {
        var errorDescription: String? { EmergencyClose.movePending }
    }

    /// Whether to force close without trying a normal close first.
    static func forcesAtOnce(closeStarted: Bool, lspOnline: Bool, shutdownState: ChannelShutdownState?) -> Bool {
        closeStarted || !lspOnline || (shutdownState.map { $0 != .notShuttingDown } ?? false)
    }

    /// Runs `close`, or `forceClose` when `force` or when `close` throws. Returns whether it force closed.
    @discardableResult
    static func closeChannel(
        force: Bool,
        close: () async throws -> Void,
        forceClose: () async throws -> Void
    ) async throws -> Bool {
        if !force {
            do {
                try await close()
                return false
            } catch {
                // NodeService logs the refusal.
            }
        }
        try await forceClose()
        return true
    }
}
