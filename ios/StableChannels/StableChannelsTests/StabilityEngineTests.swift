import XCTest
@testable import StableChannels

final class StabilityEngineTests: XCTestCase {
    private let baseNow: Int64 = 1_700_000_000

    private func makeStableChannel(
        userChannelId: String = "chan-1",
        expectedUSD: Double = 100.0,
        backingSats: UInt64 = 100_000,
        isStableReceiver: Bool = true,
        riskLevel: Int32 = 0,
        lastStabilityPayment: Int64 = 0
    ) -> StableChannel {
        var sc = StableChannel.default
        sc.userChannelId = userChannelId
        sc.channelId = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20"
        sc.expectedUSD = USD(amount: expectedUSD)
        sc.backingSats = backingSats
        sc.isStableReceiver = isStableReceiver
        sc.riskLevel = riskLevel
        sc.lastStabilityPayment = lastStabilityPayment
        return sc
    }

    private func makeChannel(
        userChannelId: String = "chan-1",
        isReady: Bool = true,
        outboundMsat: UInt64 = 200_000_000,
        htlcLimitMsat: UInt64? = 200_000_000
    ) -> StabilityChannelState {
        StabilityChannelState(
            userChannelId: userChannelId,
            isChannelReady: isReady,
            outboundCapacityMsat: outboundMsat,
            nextOutboundHtlcLimitMsat: htlcLimitMsat
        )
    }

    private enum EvaluatedOutcome: Equatable {
        case noAction(StabilityNoActionReason)
        case skip(StabilitySkipReason)
        case pay(SettlementDecision)
    }

    private func evaluate(
        hasDatabase: Bool = true,
        hasPendingSendInFlight: Bool = false,
        accountingPrice: Double = 200_000.0,
        isPriceQuarantined: Bool = false,
        stableChannel: StableChannel? = nil,
        channels: [StabilityChannelState]? = nil,
        lightningSyncAgeSecs: UInt64? = 10,
        nowSecs: Int64? = nil,
        awaitingLspBooks: Bool = false
    ) -> EvaluatedOutcome {
        let sc = stableChannel ?? makeStableChannel()
        let channelList = channels ?? [makeChannel()]
        let preflight = StabilityEngine.preflight(
            StabilityPreflightInputs(
                hasDatabase: hasDatabase,
                hasPendingSendInFlight: hasPendingSendInFlight,
                accountingPrice: accountingPrice,
                isPriceQuarantined: isPriceQuarantined,
                stableChannel: sc,
                nowSecs: nowSecs ?? baseNow
            ),
            hasAnyChannel: { !channelList.isEmpty },
            readAwaitsLspBooks: { awaitingLspBooks }
        )
        switch preflight {
        case .noAction(let reason):
            return .noAction(reason)
        case .skip(let reason):
            return .skip(reason)
        case let .needsChannelSizing(dollarsFromPar, percentFromPar):
            switch StabilityEngine.finalizeDecision(
                dollarsFromPar: dollarsFromPar,
                percentFromPar: percentFromPar,
                price: accountingPrice,
                channels: channelList,
                userChannelId: sc.userChannelId,
                readSyncAge: { lightningSyncAgeSecs }
            ) {
            case .skip(let reason): return .skip(reason)
            case .pay(let decision): return .pay(decision)
            }
        }
    }

    // MARK: - Preconditions & Price Table

    func testPreconditionAndPriceGates() {
        let cases: [(name: String, actual: EvaluatedOutcome, expected: EvaluatedOutcome)] = [
            (
                "missing database skips without log",
                evaluate(hasDatabase: false),
                .skip(.databaseUnavailable)
            ),
            (
                "pending send in flight skips",
                evaluate(hasPendingSendInFlight: true),
                .skip(.pendingSendInFlight)
            ),
            (
                "quarantined price skips with quarantined reason",
                evaluate(accountingPrice: 0.0, isPriceQuarantined: true),
                .skip(.quarantinedPrice)
            ),
            (
                "quarantined zero accounting price prefers quarantined reason over stale",
                evaluate(accountingPrice: 200_000.0, isPriceQuarantined: true),
                .skip(.quarantinedPrice)
            ),
            (
                "zero accounting price without quarantine maps to stale reason",
                evaluate(accountingPrice: 0.0, isPriceQuarantined: false),
                .skip(.stalePrice)
            ),
            (
                "nan price skips with stale reason",
                evaluate(accountingPrice: .nan),
                .skip(.stalePrice)
            )
        ]

        for testCase in cases {
            XCTAssertEqual(testCase.actual, testCase.expected, testCase.name)
        }
    }

    // MARK: - No-Action Outcomes Table

    func testNoActionOutcomes() {
        let cases: [(name: String, actual: EvaluatedOutcome, expected: EvaluatedOutcome)] = [
            (
                "no channels returns noAction",
                evaluate(channels: []),
                .noAction(.noChannels)
            ),
            (
                "zero target and zero backing has no position",
                evaluate(stableChannel: makeStableChannel(expectedUSD: 0.0, backingSats: 0)),
                .noAction(.noPosition)
            ),
            (
                "positive target with zero backing is stable",
                evaluate(stableChannel: makeStableChannel(expectedUSD: 100.0, backingSats: 0)),
                .noAction(.withinThreshold)
            ),
            (
                "below threshold is stable",
                evaluate(
                    accountingPrice: 100_000.0,
                    stableChannel: makeStableChannel(expectedUSD: 100.0, backingSats: 100_000)
                ),
                .noAction(.withinThreshold)
            ),
            (
                "high risk suppresses stability payment",
                evaluate(stableChannel: makeStableChannel(riskLevel: Constants.maxRiskLevel + 1)),
                .noAction(.highRisk)
            ),
            (
                "receiver below par waits for LSP payment",
                evaluate(
                    accountingPrice: 50_000.0,
                    stableChannel: makeStableChannel(expectedUSD: 100.0, backingSats: 100_000, isStableReceiver: true)
                ),
                .noAction(.counterpartyOwes)
            ),
            (
                "provider above par waits for counterparty",
                evaluate(
                    accountingPrice: 200_000.0,
                    stableChannel: makeStableChannel(expectedUSD: 100.0, backingSats: 100_000, isStableReceiver: false)
                ),
                .noAction(.counterpartyOwes)
            ),
            (
                "cooldown active at 119s blocks payment",
                evaluate(
                    stableChannel: makeStableChannel(
                        lastStabilityPayment: baseNow - Int64(Constants.stabilityPaymentCooldownSecs) + 1
                    )
                ),
                .noAction(.cooldown)
            )
        ]

        for testCase in cases {
            XCTAssertEqual(testCase.actual, testCase.expected, testCase.name)
        }
    }

    // MARK: - Channel Capacity, Sync Gate & Pay Table

    func testSkipAndPayOutcomes() {
        let cases: [(name: String, actual: EvaluatedOutcome, expected: EvaluatedOutcome)] = [
            (
                "unready channel logs missing matching channel",
                evaluate(channels: [makeChannel(isReady: false)]),
                .skip(.zeroSettlementAmount(dollarsFromPar: 100.0, missingReadyChannel: true))
            ),
            (
                "mismatched userChannelId logs missing matching channel",
                evaluate(channels: [makeChannel(userChannelId: "other-chan", isReady: true)]),
                .skip(.zeroSettlementAmount(dollarsFromPar: 100.0, missingReadyChannel: true))
            ),
            (
                "zero outbound capacity skips with zero settlement amount",
                evaluate(channels: [makeChannel(outboundMsat: 0, htlcLimitMsat: 0)]),
                .skip(.zeroSettlementAmount(dollarsFromPar: 100.0, missingReadyChannel: false))
            ),
            (
                "missing lightning sync skips",
                evaluate(lightningSyncAgeSecs: nil),
                .skip(.staleLightningSync(syncAgeSecs: nil, cap: nil))
            ),
            (
                "stale lightning sync preserves cap info for audit parity",
                evaluate(
                    channels: [makeChannel(outboundMsat: 30_000_000, htlcLimitMsat: 30_000_000)],
                    lightningSyncAgeSecs: Constants.stabilityMaxLightningSyncAgeSecs + 1
                ),
                .skip(.staleLightningSync(
                    syncAgeSecs: Constants.stabilityMaxLightningSyncAgeSecs + 1,
                    cap: SettlementCap(uncappedMsat: 50_000_000, cappedMsat: 30_000_000)
                ))
            ),
            (
                "exact sync and cooldown boundaries pay uncapped settlement",
                evaluate(
                    stableChannel: makeStableChannel(
                        lastStabilityPayment: baseNow - Int64(Constants.stabilityPaymentCooldownSecs)
                    ),
                    lightningSyncAgeSecs: Constants.stabilityMaxLightningSyncAgeSecs
                ),
                .pay(SettlementDecision(
                    amountMsat: 50_000_000,
                    price: 200_000.0,
                    dollarsFromPar: 100.0,
                    percentFromPar: 100.0,
                    cap: nil
                ))
            ),
            (
                "htlc limit caps settlement below outbound capacity",
                evaluate(channels: [makeChannel(outboundMsat: 40_000_000, htlcLimitMsat: 25_000_000)]),
                .pay(SettlementDecision(
                    amountMsat: 25_000_000,
                    price: 200_000.0,
                    dollarsFromPar: 100.0,
                    percentFromPar: 100.0,
                    cap: SettlementCap(uncappedMsat: 50_000_000, cappedMsat: 25_000_000)
                ))
            ),
            (
                "zero target with residual backing settles surplus",
                evaluate(
                    accountingPrice: 100_000.0,
                    stableChannel: makeStableChannel(expectedUSD: 0.0, backingSats: 10_000)
                ),
                .pay(SettlementDecision(
                    amountMsat: 10_000_000,
                    price: 100_000.0,
                    dollarsFromPar: 10.0,
                    percentFromPar: 100_000.0,
                    cap: nil
                ))
            ),
            (
                "ready channel with disconnected LSP still decides pay today",
                evaluate(
                    stableChannel: makeStableChannel(userChannelId: ""),
                    channels: [makeChannel(userChannelId: "", isReady: true, outboundMsat: 80_000_000)]
                ),
                .pay(SettlementDecision(
                    amountMsat: 50_000_000,
                    price: 200_000.0,
                    dollarsFromPar: 100.0,
                    percentFromPar: 100.0,
                    cap: nil
                ))
            ),
            (
                "zero target with backing and channels decides pay",
                evaluate(
                    accountingPrice: 100_000.0,
                    stableChannel: makeStableChannel(expectedUSD: 0.0, backingSats: 5_000)
                ),
                .pay(SettlementDecision(
                    amountMsat: 5_000_000,
                    price: 100_000.0,
                    dollarsFromPar: 5.0,
                    percentFromPar: 50_000.0,
                    cap: nil
                ))
            ),
            (
                "zero target without backing and with channels decides noPosition",
                evaluate(
                    accountingPrice: 100_000.0,
                    stableChannel: makeStableChannel(expectedUSD: 0.0, backingSats: 0)
                ),
                .noAction(.noPosition)
            ),
            (
                "zero target with backing and no channels decides noChannels",
                evaluate(
                    accountingPrice: 100_000.0,
                    stableChannel: makeStableChannel(expectedUSD: 0.0, backingSats: 5_000),
                    channels: []
                ),
                .noAction(.noChannels)
            )
        ]

        for testCase in cases {
            XCTAssertEqual(testCase.actual, testCase.expected, testCase.name)
        }
    }

    func testRecheckSettlementReusesChannelMatchingAndSizing() {
        let ready = makeChannel(userChannelId: "chan-1", isReady: true, outboundMsat: 80_000_000)
        let drifty = makeStableChannel(expectedUSD: 100.0, backingSats: 100_000)
        XCTAssertEqual(
            StabilityEngine.recheckSettlement(channel: drifty, price: 200_000.0, in: [ready]).amountMsat,
            50_000_000
        )
        XCTAssertEqual(
            StabilityEngine.recheckSettlement(channel: drifty, price: 200_000.0, in: []).missingReadyChannel,
            true
        )
        let onPar = makeStableChannel(expectedUSD: 100.0, backingSats: 50_000)
        let stableRecheck = StabilityEngine.recheckSettlement(channel: onPar, price: 200_000.0, in: [])
        XCTAssertEqual(stableRecheck.amountMsat, 0)
        XCTAssertFalse(stableRecheck.missingReadyChannel)
    }

    func testAwaitingLspBooksSkipsOnlyWhenPayingAndAvoidsEarlyChannelReads() {
        var channelChecks = 0
        let staleOutcome = StabilityEngine.preflight(
            StabilityPreflightInputs(
                hasDatabase: true,
                hasPendingSendInFlight: false,
                accountingPrice: 0.0,
                isPriceQuarantined: false,
                stableChannel: makeStableChannel(),
                nowSecs: baseNow
            ),
            hasAnyChannel: {
                channelChecks += 1
                return true
            },
            readAwaitsLspBooks: { true }
        )
        XCTAssertEqual(staleOutcome, .skip(.stalePrice))
        XCTAssertEqual(channelChecks, 0)

        XCTAssertEqual(
            evaluate(awaitingLspBooks: true),
            .skip(.awaitingLspBooks)
        )
        let onPar = makeStableChannel(expectedUSD: 100.0, backingSats: 50_000)
        XCTAssertEqual(
            evaluate(stableChannel: onPar, awaitingLspBooks: true),
            .noAction(.withinThreshold)
        )
    }
}
