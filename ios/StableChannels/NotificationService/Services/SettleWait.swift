import Foundation
import LDKNode

/// Before the extension stops its node, wait for the run's payments to be settled off the LSP
/// channel.
///
/// A payment is not finished when LDK reports it sent or received: the HTLC stays in the channel
/// until both sides exchange one more round of commitment updates. Stopping the node before that
/// leaves the HTLC unsettled until the phone next connects, and if that is past the HTLC's expiry
/// (about a day) the LSP force-closes the channel to claim it on-chain. On 2026-12-12 that closed
/// a channel over a 541-sat stability payment sent by a background run that stopped its node a
/// second later (Android; this extension stopped its node the same way).
enum SettleWait {
    /// Longest wait for HTLCs to clear; the extension's own deadline may cut it shorter.
    static let maxWait: TimeInterval = 15
    static let poll: TimeInterval = 0.25
    /// After the HTLCs clear on our side, time for our last revoke_and_ack to reach the LSP: our
    /// balances clear when we receive the LSP's commitment, one message before the LSP has ours.
    static let grace: TimeInterval = 2

    enum Outcome: Equatable {
        case settled(waited: TimeInterval)
        /// `unsettledMsat` is the last successful read, or nil if none succeeded.
        case timedOut(waited: TimeInterval, unsettledMsat: UInt64?)
        /// The extension's time expired mid-wait; its expiry handler stops the node.
        case cancelled(waited: TimeInterval)
    }

    // MARK: - Payment activity for this run

    private static let lock = NSLock()
    private static var activity = false

    /// Start of a run: forget the previous run's activity.
    static func resetActivity() {
        lock.lock(); activity = false; lock.unlock()
    }

    /// This run sent a payment (call before sending: LDK may add the HTLC even if the call throws).
    static func noteSend() {
        lock.lock(); activity = true; lock.unlock()
    }

    /// Record a payment event seen by a handler's event loop.
    static func note(_ event: Event) {
        switch event {
        case .paymentReceived, .paymentSuccessful, .paymentFailed:
            noteSend()
        default:
            break
        }
    }

    /// Whether this run moved a payment. Only then does it wait, so a channel holding some
    /// unrelated stuck HTLC does not make every run wait out its budget.
    static var hadActivity: Bool {
        lock.lock(); defer { lock.unlock() }
        return activity
    }

    // MARK: - Waiting

    /// Msat still held in HTLCs on open channels with `peer`, in either direction.
    static func unsettledMsat(_ balances: [LightningBalance], peer: String) -> UInt64 {
        balances.reduce(0) { sum, balance in
            guard case let .claimableOnChannelClose(
                _, counterpartyNodeId, _, _,
                outboundPayment, outboundForwarded, inboundClaiming, inboundPending
            ) = balance, counterpartyNodeId == peer else { return sum }
            return sum + outboundPayment + outboundForwarded + inboundClaiming + inboundPending
        }
    }

    /// Poll `unsettled` until it reads 0, then hold for `grace`; give up after `maxWait`, or as
    /// soon as `isCancelled` returns true. A failed read counts as unsettled. Never waits past
    /// `maxWait` in total.
    static func waitUntilSettled(
        unsettled: () throws -> UInt64,
        maxWait: TimeInterval = SettleWait.maxWait,
        now: () -> Date = Date.init,
        sleep: (TimeInterval) -> Void = { Thread.sleep(forTimeInterval: $0) },
        isCancelled: () -> Bool = { false },
        poll: TimeInterval = SettleWait.poll,
        grace: TimeInterval = SettleWait.grace
    ) -> Outcome {
        let start = now()
        let deadline = start.addingTimeInterval(max(0, maxWait))
        var lastRead: UInt64?
        while true {
            if isCancelled() { return .cancelled(waited: now().timeIntervalSince(start)) }
            let read = try? unsettled()
            if let read { lastRead = read }
            if read == 0 {
                let graceLeft = min(grace, deadline.timeIntervalSince(now()))
                if graceLeft > 0 { sleep(graceLeft) }
                return .settled(waited: now().timeIntervalSince(start))
            }
            let left = deadline.timeIntervalSince(now())
            if left <= 0 { return .timedOut(waited: now().timeIntervalSince(start), unsettledMsat: lastRead) }
            sleep(min(poll, left))
        }
    }
}
