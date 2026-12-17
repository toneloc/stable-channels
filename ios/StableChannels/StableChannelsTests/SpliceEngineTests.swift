import XCTest
@testable import StableChannels

final class SpliceEngineTests: XCTestCase {
    private func makeChannel(
        channelId: String = "chan-id-1",
        userChannelId: String = "user-chan-1",
        isReady: Bool = true,
        outboundMsat: UInt64 = 50_000_000,
        htlcLimitMsat: UInt64 = 50_000_000,
        confirmations: UInt32? = 6,
        fundingTxid: String? = "fund-tx-1",
        fundingVout: UInt32? = 0
    ) -> SpliceChannelSnapshot {
        SpliceChannelSnapshot(
            channelId: channelId,
            userChannelId: userChannelId,
            counterpartyNodeId: "02" + String(repeating: "11", count: 32),
            isChannelReady: isReady,
            outboundCapacityMsat: outboundMsat,
            nextOutboundHtlcLimitMsat: htlcLimitMsat,
            confirmations: confirmations,
            fundingTxid: fundingTxid,
            fundingVout: fundingVout
        )
    }

    func testMoveTargetChannelRequiresReadyAndConfirmed() {
        let unconfirmed = makeChannel(channelId: "zero-conf", isReady: true, confirmations: 0)
        let unready = makeChannel(channelId: "unready", isReady: false, confirmations: 6)
        let confirmed = makeChannel(channelId: "ready", isReady: true, confirmations: 1)

        XCTAssertNil(SpliceEngine.moveTargetChannel(in: [unconfirmed, unready]))
        XCTAssertEqual(SpliceEngine.moveTargetChannel(in: [unconfirmed, unready, confirmed])?.channelId, "ready")
    }

    func testLiveFundingIndexResolvesUniqueKeysAndDropsAmbiguousKeys() {
        let unique = makeChannel(channelId: "c1", userChannelId: "u1", fundingTxid: "tx-1", fundingVout: 2)
        let dupA = makeChannel(channelId: "c2", userChannelId: "u2", fundingTxid: "tx-a", fundingVout: 0)
        let dupB = makeChannel(channelId: "c2", userChannelId: "u2", fundingTxid: "tx-b", fundingVout: 1)
        let noFunding = makeChannel(channelId: "c3", userChannelId: "u3", fundingTxid: nil, fundingVout: nil)

        let index = SpliceEngine.liveFundingIndex(in: [unique, dupA, dupB, noFunding])

        XCTAssertEqual(
            index[SpliceChannelLookupKey(userChannelId: "u1", channelId: "c1")],
            SpliceOutpoint(txid: "tx-1", vout: 2)
        )
        XCTAssertNil(index[SpliceChannelLookupKey(userChannelId: "u2", channelId: "c2")])
        XCTAssertNil(index[SpliceChannelLookupKey(userChannelId: "u3", channelId: "c3")])

        XCTAssertEqual(
            SpliceEngine.liveFunding(in: [unique, dupA, dupB, noFunding], userChannelId: "u1", channelId: "c1"),
            SpliceOutpoint(txid: "tx-1", vout: 2)
        )
        XCTAssertNil(
            SpliceEngine.liveFunding(in: [unique, dupA, dupB, noFunding], userChannelId: "u2", channelId: "c2")
        )
        XCTAssertNil(
            SpliceEngine.liveFunding(in: [unique, dupA, dupB, noFunding], userChannelId: "u3", channelId: "c3")
        )
        XCTAssertNil(
            SpliceEngine.liveFunding(in: [unique, dupA, dupB, noFunding], userChannelId: "missing", channelId: "c1")
        )
    }

    func testNegotiationFailureActionRoutesPriorities() {
        XCTAssertEqual(
            SpliceEngine.negotiationFailureAction(
                capturedTxid: "tx-9",
                expectsLspSplice: true,
                lspHoldsMove: true
            ),
            .keepNegotiatedSplice(txid: "tx-9")
        )
        XCTAssertEqual(
            SpliceEngine.negotiationFailureAction(
                capturedTxid: nil,
                expectsLspSplice: true,
                lspHoldsMove: false
            ),
            .logLspSpliceFailed
        )
        XCTAssertEqual(
            SpliceEngine.negotiationFailureAction(
                capturedTxid: "",
                expectsLspSplice: false,
                lspHoldsMove: true
            ),
            .logLspSpliceFailed
        )
        XCTAssertEqual(
            SpliceEngine.negotiationFailureAction(
                capturedTxid: nil,
                expectsLspSplice: false,
                lspHoldsMove: false
            ),
            .failPendingMove
        )
    }

    func testClassifyPendingSplicePrioritizesUserMoveOverLsp() {
        XCTAssertEqual(SpliceEngine.classifyPendingSplice(isPendingUserMove: true, isLspSplice: true), .userMove)
        XCTAssertEqual(SpliceEngine.classifyPendingSplice(isPendingUserMove: false, isLspSplice: true), .lspSplice)
        XCTAssertEqual(SpliceEngine.classifyPendingSplice(isPendingUserMove: false, isLspSplice: false), .unmatched)
    }

    func testEvaluateUnsettledSurplusBlocksWhenOwedAndRespectsZeroCapacityOverride() {
        var sc = StableChannel.default
        sc.userChannelId = "user-chan-1"
        sc.isStableReceiver = true
        sc.expectedUSD = USD(amount: 50.0)
        sc.backingSats = 100_000
        sc.stableReceiverBTC = Bitcoin(sats: 100_000)

        let ready = makeChannel(outboundMsat: 50_000_000, htlcLimitMsat: 50_000_000)
        let blocked = SpliceEngine.evaluateUnsettledSurplus(
            stableChannel: sc, price: 100_000.0, amountSats: 60_000, overrideCapacityMsat: nil, channels: [ready]
        )
        XCTAssertNotNil(blocked)
        XCTAssertEqual(blocked?.owedUSD ?? 0, 50.0, accuracy: 1e-9)
        XCTAssertNil(blocked?.missingChannelTotal)

        // Zero capacity releases the guard so reserve sats don't trap funds.
        XCTAssertNil(
            SpliceEngine.evaluateUnsettledSurplus(
                stableChannel: sc, price: 100_000.0, amountSats: 60_000, overrideCapacityMsat: 0, channels: [ready]
            )
        )

        // Missing matching channel reports total channels for audit logging.
        let missing = SpliceEngine.evaluateUnsettledSurplus(
            stableChannel: sc, price: 100_000.0, amountSats: 60_000, overrideCapacityMsat: nil, channels: []
        )
        XCTAssertEqual(missing?.missingChannelTotal, 0)

        // Zero capacity with no matching channel still reports missingChannelTotal while releasing owedUSD.
        let missingZeroCap = SpliceEngine.evaluateUnsettledSurplus(
            stableChannel: sc, price: 100_000.0, amountSats: 60_000, overrideCapacityMsat: 0, channels: []
        )
        XCTAssertEqual(missingZeroCap, UnsettledSurplusCheck(owedUSD: nil, missingChannelTotal: 0))
    }

    func testShouldSkipGenerationBumpOnResume() {
        XCTAssertTrue(SpliceEngine.shouldSkipGenerationBumpOnResume(
            monitorActive: true, monitoredTxid: "tx-1", resumedTxid: "tx-1"
        ))
        XCTAssertTrue(SpliceEngine.shouldSkipGenerationBumpOnResume(
            monitorActive: true, monitoredTxid: "tx-1", resumedTxid: " tx-1\n"
        ))
        XCTAssertFalse(SpliceEngine.shouldSkipGenerationBumpOnResume(
            monitorActive: false, monitoredTxid: "tx-1", resumedTxid: "tx-1"
        ))
        XCTAssertFalse(SpliceEngine.shouldSkipGenerationBumpOnResume(
            monitorActive: true, monitoredTxid: "tx-1", resumedTxid: "tx-2"
        ))
        XCTAssertFalse(SpliceEngine.shouldSkipGenerationBumpOnResume(
            monitorActive: true, monitoredTxid: nil, resumedTxid: "tx-1"
        ))
    }
}
