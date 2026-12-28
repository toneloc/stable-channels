import LDKNode
@testable import StableChannels
import XCTest

final class SettleWaitTests: XCTestCase {
    private let lsp = "03" + String(repeating: "b", count: 64)
    private let other = "02" + String(repeating: "c", count: 64)

    private func onClose(
        _ peer: String,
        outboundPayment: UInt64 = 0,
        outboundForwarded: UInt64 = 0,
        inboundClaiming: UInt64 = 0,
        inboundPending: UInt64 = 0
    ) -> LightningBalance {
        .claimableOnChannelClose(
            channelId: "chan-\(peer)",
            counterpartyNodeId: peer,
            amountSatoshis: 50_000,
            transactionFeeSatoshis: 300,
            outboundPaymentHtlcRoundedMsat: outboundPayment,
            outboundForwardedHtlcRoundedMsat: outboundForwarded,
            inboundClaimingHtlcRoundedMsat: inboundClaiming,
            inboundHtlcRoundedMsat: inboundPending
        )
    }

    /// A fake clock: sleeping advances it, so waits finish instantly.
    private final class Clock {
        var now = Date(timeIntervalSince1970: 1_800_000_000)
        var sleeps: [TimeInterval] = []
        func sleep(_ s: TimeInterval) {
            sleeps.append(s)
            now = now.addingTimeInterval(s)
        }
    }

    private func wait(
        _ clock: Clock,
        maxWait: TimeInterval = SettleWait.maxWait,
        isCancelled: @escaping () -> Bool = { false },
        _ unsettled: @escaping () throws -> UInt64
    ) -> SettleWait.Outcome {
        SettleWait.waitUntilSettled(
            unsettled: unsettled,
            maxWait: maxWait,
            now: { clock.now },
            sleep: clock.sleep,
            isCancelled: isCancelled
        )
    }

    func testSumsEveryHtlcFieldOnTheLspsChannelsOnly() {
        let balances: [LightningBalance] = [
            onClose(lsp, outboundPayment: 541_000),
            onClose(lsp, outboundForwarded: 1, inboundClaiming: 2_000, inboundPending: 3_000),
            onClose(other, outboundPayment: 99_000),
            .claimableAwaitingConfirmations(
                channelId: "closed",
                counterpartyNodeId: lsp,
                amountSatoshis: 10_000,
                confirmationHeight: 900_000,
                source: .holderForceClosed
            ),
        ]
        XCTAssertEqual(SettleWait.unsettledMsat(balances, peer: lsp), 546_001)
        XCTAssertEqual(SettleWait.unsettledMsat([onClose(lsp)], peer: lsp), 0)
    }

    func testAlreadySettledStillHoldsTheGrace() {
        let clock = Clock()
        XCTAssertEqual(wait(clock) { 0 }, .settled(waited: SettleWait.grace))
        XCTAssertEqual(clock.sleeps, [SettleWait.grace])
    }

    func testWaitsForTheHtlcToClearThenTheGrace() {
        // The 2026-12-12 case: a 541-sat keysend still in the channel for the first few polls.
        let clock = Clock()
        var reads: [UInt64] = [541_000, 541_000, 541_000, 0]
        let outcome = wait(clock) { reads.removeFirst() }
        XCTAssertEqual(outcome, .settled(waited: 3 * SettleWait.poll + SettleWait.grace))
    }

    func testGivesUpAtTheCapAndReportsWhatIsUnsettled() {
        let clock = Clock()
        XCTAssertEqual(
            wait(clock) { 541_000 },
            .timedOut(waited: SettleWait.maxWait, unsettledMsat: 541_000)
        )
    }

    func testRespectsAShorterBudgetFromTheExtensionWindow() {
        let clock = Clock()
        XCTAssertEqual(
            wait(clock, maxWait: 3) { 541_000 },
            .timedOut(waited: 3, unsettledMsat: 541_000)
        )
        // The grace is cut to what is left, never past the budget.
        let late = Clock()
        var reads: [UInt64] = [1, 1, 1, 0] // clears at 0.75 s of a 1 s budget
        XCTAssertEqual(wait(late, maxWait: 1) { reads.removeFirst() }, .settled(waited: 1))
    }

    func testStopsWhenTheWindowExpires() {
        let clock = Clock()
        var polls = 0
        let outcome = wait(clock, isCancelled: { polls >= 2 }) {
            polls += 1
            return 541_000
        }
        XCTAssertEqual(outcome, .cancelled(waited: SettleWait.poll * 2))
    }

    func testFailedReadsCountAsUnsettledAndKeepTheLastGoodValue() {
        struct NodeStopped: Error {}
        let clock = Clock()
        var calls = 0
        let outcome = wait(clock) {
            calls += 1
            if calls == 1 { return 541_000 }
            throw NodeStopped()
        }
        XCTAssertEqual(outcome, .timedOut(waited: SettleWait.maxWait, unsettledMsat: 541_000))

        let never = Clock()
        XCTAssertEqual(
            wait(never) { throw NodeStopped() },
            .timedOut(waited: SettleWait.maxWait, unsettledMsat: nil)
        )
    }

    func testOnlyPaymentEventsCountAsActivity() {
        SettleWait.resetActivity()
        XCTAssertFalse(SettleWait.hadActivity)
        SettleWait.note(.channelPending(
            channelId: "c", userChannelId: "1", formerTemporaryChannelId: "t",
            counterpartyNodeId: lsp, fundingTxo: OutPoint(txid: String(repeating: "0", count: 64), vout: 0)
        ))
        XCTAssertFalse(SettleWait.hadActivity)
        SettleWait.noteSend()
        XCTAssertTrue(SettleWait.hadActivity)
        SettleWait.resetActivity()
        XCTAssertFalse(SettleWait.hadActivity)
    }
}
