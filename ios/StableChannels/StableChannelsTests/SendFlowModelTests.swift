import LDKNode
import UIKit
import XCTest
@testable import StableChannels

@MainActor
final class SendFlowModelTests: XCTestCase {
    override func setUp() {
        super.setUp()
        if let ud = UserDefaults(suiteName: Constants.appGroupIdentifier) {
            ud.removePersistentDomain(forName: Constants.appGroupIdentifier)
        }
    }

    override func tearDown() {
        if let ud = UserDefaults(suiteName: Constants.appGroupIdentifier) {
            ud.removePersistentDomain(forName: Constants.appGroupIdentifier)
        }
        super.tearDown()
    }

    func testComputeEffectiveSatsAcrossUnits() {
        let model = SendFlowModel()
        let btcPrice: Double = 65_000

        // USD mode
        model.amountUnit = .usd
        model.amountInputText = "65.00"
        XCTAssertEqual(model.computeEffectiveSats(btcPrice: btcPrice), 100_000)

        // Sats mode
        model.amountUnit = .sats
        model.amountInputText = "50000"
        XCTAssertEqual(model.computeEffectiveSats(btcPrice: btcPrice), 50_000)

        // BTC mode
        model.amountUnit = .btc
        model.amountInputText = "0.001"
        XCTAssertEqual(model.computeEffectiveSats(btcPrice: btcPrice), 100_000)
    }

    func testSwitchUnitPreservesValue() {
        let model = SendFlowModel()
        let btcPrice: Double = 65_000

        model.amountUnit = .usd
        model.amountInputText = "65.00"

        model.switchUnit(to: .sats, btcPrice: btcPrice)
        XCTAssertEqual(model.amountUnit, .sats)
        XCTAssertEqual(model.amountInputText, "100000")

        model.switchUnit(to: .btc, btcPrice: btcPrice)
        XCTAssertEqual(model.amountUnit, .btc)
        XCTAssertEqual(model.amountInputText, "0.00100000")

        model.switchUnit(to: .usd, btcPrice: btcPrice)
        XCTAssertEqual(model.amountUnit, .usd)
        XCTAssertEqual(model.amountInputText, "65.00")
    }

    func testApplyPercentageAcrossUnits() {
        let model = SendFlowModel()
        let btcPrice: Double = 65_000
        let totalSats: UInt64 = 200_000

        model.amountUnit = .sats
        model.applyPercentage(50, totalBalanceSats: totalSats, btcPrice: btcPrice)
        XCTAssertEqual(model.amountInputText, "100000")

        model.amountUnit = .usd
        model.applyPercentage(50, totalBalanceSats: totalSats, btcPrice: btcPrice)
        XCTAssertEqual(model.amountInputText, "65.00")

        model.amountUnit = .btc
        model.applyPercentage(50, totalBalanceSats: totalSats, btcPrice: btcPrice)
        XCTAssertEqual(model.amountInputText, "0.00100000")
    }

    func testNormalizeAmountInput() {
        let model = SendFlowModel()

        // USD normalization
        model.amountUnit = .usd
        model.amountInputText = "12"
        model.normalizeAmountInput()
        XCTAssertEqual(model.amountInputText, "12.00")

        model.amountInputText = "12.5"
        model.normalizeAmountInput()
        XCTAssertEqual(model.amountInputText, "12.50")

        model.amountInputText = "12."
        model.normalizeAmountInput()
        XCTAssertEqual(model.amountInputText, "12.00")

        model.amountInputText = ".5"
        model.normalizeAmountInput()
        XCTAssertEqual(model.amountInputText, "0.50")

        // Sats normalization
        model.amountUnit = .sats
        model.amountInputText = "0050"
        model.normalizeAmountInput()
        XCTAssertEqual(model.amountInputText, "50")

        // BTC normalization
        model.amountUnit = .btc
        model.amountInputText = ".001"
        model.normalizeAmountInput()
        XCTAssertEqual(model.amountInputText, "0.001")
    }

    func testComputeEffectiveSatsWithZeroOrNegativePrice() {
        let model = SendFlowModel()
        model.amountUnit = .usd
        model.amountInputText = "100.00"

        // Zero price
        XCTAssertEqual(model.computeEffectiveSats(btcPrice: 0), 0)
        // Negative price
        XCTAssertEqual(model.computeEffectiveSats(btcPrice: -50_000), 0)
    }

    func testComputeEffectiveSatsWithMassiveAmount() {
        let model = SendFlowModel()
        model.amountUnit = .sats
        model.amountInputText = "99999999999999999999999999"
        XCTAssertEqual(model.computeEffectiveSats(btcPrice: 65_000), 0)
    }

    func testApplyPercentageWithZeroBalanceOrPrice() {
        let model = SendFlowModel()
        model.amountUnit = .usd
        model.applyPercentage(50, totalBalanceSats: 0, btcPrice: 65_000)
        XCTAssertEqual(model.amountInputText, "")

        model.applyPercentage(50, totalBalanceSats: 100_000, btcPrice: 0)
        XCTAssertEqual(model.amountInputText, "")
    }

    func testProceedFromAmountWithLNURLBounds() throws {
        let model = SendFlowModel()
        let appState = AppState()
        appState.lightningBalanceSats = 100_000
        model.destination = .lnurlPay(url: try XCTUnwrap(URL(string: "https://ln.tips/user")))
        model.lnurlParams = LNURLPayParams(
            tag: "payRequest",
            callback: "https://ln.tips/cb",
            minSendable: 1_000_000, // 1,000 sats
            maxSendable: 50_000_000, // 50,000 sats
            metadata: "[]",
            commentAllowed: nil
        )

        model.step = .amount
        model.amountUnit = .sats

        // Below minimum
        model.amountInputText = "500"
        model.proceedFromAmount(appState: appState)
        XCTAssertEqual(model.step, .amount)
        XCTAssertEqual(model.errorMessage, "Amount must be between 1000 and 50000 sats.")

        // Above maximum
        model.amountInputText = "60000"
        model.proceedFromAmount(appState: appState)
        XCTAssertEqual(model.step, .amount)
        XCTAssertEqual(model.errorMessage, "Amount must be between 1000 and 50000 sats.")

        // Exact minimum
        model.amountInputText = "1000"
        model.proceedFromAmount(appState: appState)
        XCTAssertEqual(model.step, .confirm)
        XCTAssertNil(model.errorMessage)
    }

    private func lnurlModel(balanceSats: UInt64, maxSendableSats: UInt64) throws -> (SendFlowModel, AppState) {
        let model = SendFlowModel()
        let appState = AppState()
        appState.lightningBalanceSats = balanceSats
        model.destination = .lnurlPay(url: try XCTUnwrap(URL(string: "https://ln.tips/user")))
        model.lnurlParams = LNURLPayParams(
            tag: "payRequest",
            callback: "https://ln.tips/cb",
            minSendable: 1_000_000,
            maxSendable: maxSendableSats * 1_000,
            metadata: "[]",
            commentAllowed: nil
        )
        model.step = .amount
        model.amountUnit = .sats
        return (model, appState)
    }

    func testLNURL_balanceAboveMax_amountEqualToMaxProceeds() throws {
        let (model, appState) = try lnurlModel(balanceSats: 100_000, maxSendableSats: 50_000)
        // The payee max bounds the principal only; the 550 sat routing fee is debited on top.
        XCTAssertEqual(model.availableSpendableSats(appState: appState), 100_000)
        model.amountInputText = "50000"
        model.proceedFromAmount(appState: appState)
        XCTAssertNil(model.errorMessage)
        XCTAssertEqual(model.step, .confirm)
    }

    func testLNURL_balanceAboveMax_maxIsPayeeMax() throws {
        let (model, appState) = try lnurlModel(balanceSats: 100_000, maxSendableSats: 50_000)
        XCTAssertEqual(model.calculateMaxSendableSats(appState: appState), 50_000)
    }

    func testLNURL_percentageOfBalanceIsBoundedByPayeeMax() throws {
        let (model, _) = try lnurlModel(balanceSats: 100_000, maxSendableSats: 50_000)

        model.applyPercentage(50, totalBalanceSats: 100_000, btcPrice: 100_000)

        XCTAssertEqual(model.amountInputText, "25000")
        XCTAssertFalse(model.isMaxAmount)
    }

    func testLNURL_balanceBelowMax_maxIsFeeInclusiveAndOverBalanceRejected() throws {
        let (model, appState) = try lnurlModel(balanceSats: 30_000, maxSendableSats: 50_000)
        // 29,653 + ceil(1% + 50 = 346.53) = 29,653 + 347 = 30,000.
        XCTAssertEqual(model.calculateMaxSendableSats(appState: appState), 29_653)
        XCTAssertEqual(model.estimatedFeeSatsForAmount(sats: 29_653, appState: appState), 347)

        // 29,700 + 347 = 30,047 > 30,000.
        model.amountInputText = "29700"
        model.proceedFromAmount(appState: appState)
        XCTAssertEqual(model.step, .amount)
        XCTAssertTrue(
            model.errorMessage?.hasPrefix("Amount plus estimated fee exceeds your balance.") == true,
            model.errorMessage ?? "nil"
        )
    }

    func testProceedFromAmount_blocksWhenBalanceIsZero() throws {
        let model = SendFlowModel()
        let appState = AppState()
        appState.lightningBalanceSats = 0
        model.destination = .lightningAddress(
            handle: "alice",
            domain: "tips.net",
            url: try XCTUnwrap(URL(string: "https://tips.net"))
        )
        model.step = .amount
        model.amountUnit = .usd
        model.amountInputText = "15.00"

        model.proceedFromAmount(appState: appState)

        XCTAssertEqual(model.step, .amount)
        XCTAssertEqual(model.errorMessage, "Insufficient balance. Your available balance is 0 sats.")
    }

    func testProceedFromAmount_blocksWhenAmountExceedsAvailableBalance() throws {
        let model = SendFlowModel()
        let appState = AppState()
        appState.lightningBalanceSats = 5_000
        model.destination = .lightningAddress(
            handle: "alice",
            domain: "tips.net",
            url: try XCTUnwrap(URL(string: "https://tips.net"))
        )
        model.step = .amount
        model.amountUnit = .sats
        model.amountInputText = "10000"

        model.proceedFromAmount(appState: appState)

        XCTAssertEqual(model.step, .amount)
        XCTAssertNotNil(model.errorMessage)
        XCTAssertTrue(model.errorMessage?.contains("Amount exceeds your balance") == true)
    }

    func testProceedFromAmount_allowsWhenAmountWithinBalance() throws {
        let model = SendFlowModel()
        let appState = AppState()
        appState.lightningBalanceSats = 50_000
        model.destination = .lightningAddress(
            handle: "alice",
            domain: "tips.net",
            url: try XCTUnwrap(URL(string: "https://tips.net"))
        )
        model.step = .amount
        model.amountUnit = .sats
        model.amountInputText = "10000"

        model.proceedFromAmount(appState: appState)

        XCTAssertEqual(model.step, .confirm)
        XCTAssertNil(model.errorMessage)
    }

    func testEstimatedFeeSats_calculatesExpectedFees() {
        let appState = AppState()
        let model = SendFlowModel()

        // Onchain target
        model.inputText = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        model.onInputChanged()
        model.amountUnit = .sats
        model.amountInputText = "50000"
        model.feeRateSatVb = 10
        model.selectedFeeTier = .standard

        let onchainFee = model.estimatedFeeSats(appState: appState)
        // Standard onchain send: 140 vB * 10 sat/vB = 1400 sats
        XCTAssertEqual(onchainFee, 1_400)

        // Priority tier: 13 sat/vB -> 140 * 13 = 1820 sats
        model.selectedFeeTier = .priority
        XCTAssertEqual(model.estimatedFeeSats(appState: appState), 1_820)
    }

    func testIsInsufficientBalance_considersTotalDebitWithFee() {
        let appState = AppState()
        appState.hasReadyChannel = false
        appState.spendableOnchainSats = 0
        let model = SendFlowModel()

        model.inputText = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        model.onInputChanged()
        model.amountUnit = .sats

        // When spendable balance is 0, any send is insufficient
        model.amountInputText = "100"
        XCTAssertTrue(model.isInsufficientBalance(appState: appState))
    }

    func testEffectiveFeeRate_tierScaling() {
        let model = SendFlowModel()
        model.feeRateSatVb = 20

        model.selectedFeeTier = .economy
        XCTAssertEqual(model.effectiveFeeRateSatVb, 16)

        model.selectedFeeTier = .standard
        XCTAssertEqual(model.effectiveFeeRateSatVb, 20)

        model.selectedFeeTier = .priority
        XCTAssertEqual(model.effectiveFeeRateSatVb, 26)
    }

    func testCalculateMaxSendableSats_onchainDeductsFee() {
        let appState = AppState()
        appState.hasReadyChannel = false
        appState.spendableOnchainSats = 10_000
        let model = SendFlowModel()
        model.inputText = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        model.onInputChanged()
        model.feeRateSatVb = 10
        model.selectedFeeTier = .standard

        let maxSats = model.calculateMaxSendableSats(appState: appState)
        let fee = model.estimatedFeeSatsForAmount(sats: maxSats, appState: appState)
        XCTAssertEqual(maxSats + fee, 10_000)
    }

    func testCalculateMaxSendableSats_spliceOutDeductsSpliceFee() {
        let appState = AppState()
        appState.hasReadyChannel = true
        appState.concreteNodeService.channelsOverride = [readyChannel(outboundSats: 50_000)]
        appState.lightningBalanceSats = 50_000
        let model = SendFlowModel()
        model.inputText = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        model.onInputChanged()
        model.feeRateSatVb = 10
        model.selectedFeeTier = .standard

        let maxSats = model.calculateMaxSendableSats(appState: appState)
        let fee = model.estimatedFeeSatsForAmount(sats: maxSats, appState: appState)
        XCTAssertGreaterThan(fee, 0)
        XCTAssertEqual(fee, 10 * Constants.estimatedSpliceOutVBytes)
        XCTAssertEqual(maxSats + fee, 50_000)
    }

    func testCalculateMaxSendableSats_lightningDeductsRoutingFee() throws {
        let appState = AppState()
        appState.lightningBalanceSats = 50_000
        let model = SendFlowModel()
        model.destination = .lightningAddress(
            handle: "alice",
            domain: "tips.net",
            url: try XCTUnwrap(URL(string: "https://tips.net"))
        )

        let maxSats = model.calculateMaxSendableSats(appState: appState)
        let fee = model.estimatedFeeSatsForAmount(sats: maxSats, appState: appState)
        // Reserves the routing-fee ceiling: 49,455 + (1% + 50 = 545) = 50,000.
        XCTAssertEqual(maxSats, 49_455)
        XCTAssertEqual(fee, 545)
    }

    func testResetFlowRestoresInitialState() {
        let model = SendFlowModel()
        model.step = .confirm
        model.inputText = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        model.onInputChanged()
        model.amountInputText = "5000"
        model.amountUnit = .sats
        model.errorMessage = "Some error"

        model.resetFlow()

        XCTAssertEqual(model.step, .recipient)
        XCTAssertEqual(model.inputText, "")
        XCTAssertNil(model.destination)
        XCTAssertEqual(model.amountInputText, "")
        XCTAssertEqual(model.amountUnit, .usd)
        XCTAssertNil(model.errorMessage)
    }

    func testResetTokenIncrementsOnEarlyReturn() async {
        let appState = AppState()
        let model = SendFlowModel()
        model.step = .confirm
        let initialToken = model.resetToken

        await model.executeSend(appState: appState)
        XCTAssertEqual(model.resetToken, initialToken + 1)
    }

    func testProceedFromAmount_preservesBIP21OnchainAmount() async {
        let appState = AppState()
        appState.spendableOnchainSats = 50_000
        let model = SendFlowModel()

        // URI specifying 1,000 sats (0.00001000 BTC)
        model.inputText = "bitcoin:bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq?amount=0.00001000"
        model.onInputChanged()

        guard case .onchain(let addr, let amountSats) = model.destination else {
            XCTFail("Expected .onchain destination")
            return
        }
        XCTAssertEqual(addr, "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq")
        XCTAssertEqual(amountSats, 1_000)
        XCTAssertEqual(model.amountInputText, "1000")
        XCTAssertEqual(model.amountUnit, .sats)

        // Effective sats computed correctly from the model
        let btcPrice: Double = 50_000
        XCTAssertEqual(model.computeEffectiveSats(btcPrice: btcPrice), 1_000)

        // Switch to USD unit preserves effective value ($0.50 at $50k/BTC)
        model.switchUnit(to: .usd, btcPrice: btcPrice)
        XCTAssertEqual(model.amountUnit, .usd)
        XCTAssertEqual(model.amountInputText, "0.50")
        XCTAssertEqual(model.computeEffectiveSats(btcPrice: btcPrice), 1_000)

        // Switch back to sats preserves 1000 sats
        model.switchUnit(to: .sats, btcPrice: btcPrice)
        XCTAssertEqual(model.amountUnit, .sats)
        XCTAssertEqual(model.amountInputText, "1000")

        // Advancing from recipient step moves to amount step
        await model.proceedFromRecipient(appState: appState)
        XCTAssertEqual(model.step, .amount)

        // Advancing from amount proceeds to confirm step
        model.proceedFromAmount(appState: appState)
        XCTAssertEqual(model.step, .confirm)
        XCTAssertNil(model.errorMessage)
    }

    func testProceedFromRecipient_failsClosedWhenNetworkUnknownForLNURL() async throws {
        let appState = AppState()
        let model = SendFlowModel() // expectedNetwork is nil by default
        model.destination = .lnurlPay(url: try XCTUnwrap(URL(string: "https://ln.tips/user")))

        await model.proceedFromRecipient(appState: appState)

        XCTAssertEqual(model.step, .recipient)
        XCTAssertEqual(model.errorMessage, "Wallet network is not initialized. Please wait until connected.")
    }

    func testExecuteSend_failsClosedWhenNetworkUnknownForLNURL() async throws {
        let appState = AppState()
        let model = SendFlowModel() // expectedNetwork is nil by default
        model.destination = .lightningAddress(
            handle: "alice",
            domain: "tips.net",
            url: try XCTUnwrap(URL(string: "https://tips.net"))
        )
        model.step = .confirm
        model.amountInputText = "1000"
        model.amountUnit = .sats

        await model.executeSend(appState: appState)

        XCTAssertEqual(model.errorMessage, "Wallet network is not initialized. Please wait until connected.")
        XCTAssertEqual(model.resetToken, 1)
    }

    // MARK: - Fixtures

    /// A ready channel with the given outbound balance. Mirrors the
    /// fixture in StabilityServiceTests; only the fields the send flow reads are meaningful.
    private func readyChannel(outboundSats: UInt64, id: String = "send-flow-test-chan") -> ChannelDetails {
        ChannelDetails(
            channelId: "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20",
            counterpartyNodeId: "020202020202020202020202020202020202020202020202020202020202020202",
            fundingTxo: nil,
            fundingRedeemScript: nil,
            shortChannelId: nil,
            outboundScidAlias: nil,
            inboundScidAlias: nil,
            channelValueSats: outboundSats + 100_000,
            unspendablePunishmentReserve: 1_000,
            userChannelId: id,
            feerateSatPer1000Weight: 253,
            outboundCapacityMsat: outboundSats * 1_000,
            inboundCapacityMsat: 100_000_000,
            confirmationsRequired: 1,
            confirmations: 6,
            isOutbound: false,
            isChannelReady: true,
            isUsable: true,
            isAnnounced: false,
            cltvExpiryDelta: 144,
            counterpartyUnspendablePunishmentReserve: 1_000,
            counterpartyOutboundHtlcMinimumMsat: 1_000,
            counterpartyOutboundHtlcMaximumMsat: 200_000_000,
            counterpartyForwardingInfoFeeBaseMsat: 1_000,
            counterpartyForwardingInfoFeeProportionalMillionths: 0,
            counterpartyForwardingInfoCltvExpiryDelta: 144,
            nextOutboundHtlcLimitMsat: outboundSats * 1_000,
            nextOutboundHtlcMinimumMsat: 1_000,
            forceCloseSpendDelay: 144,
            inboundHtlcMinimumMsat: 1_000,
            inboundHtlcMaximumMsat: 200_000_000,
            config: ChannelConfig(
                forwardingFeeProportionalMillionths: 100,
                forwardingFeeBaseMsat: 1000,
                cltvExpiryDelta: 144,
                maxDustHtlcExposure: .fixedLimit(limitMsat: 5_000_000),
                forceCloseAvoidanceMaxFeeSatoshis: 10_000,
                acceptUnderpayingHtlcs: false
            ),
            channelShutdownState: nil
        )
    }

    // MARK: - Review fixes

    func testExecuteSend_blocksWhenOffline() async {
        let appState = AppState()
        appState.isOnline = false
        appState.spendableOnchainSats = 100_000
        let model = SendFlowModel()
        model.inputText = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        model.onInputChanged()
        model.amountUnit = .sats
        model.amountInputText = "1000"
        model.feeRateSatVb = 10
        model.step = .confirm
        let initialToken = model.resetToken

        await model.executeSend(appState: appState)

        XCTAssertEqual(model.step, .confirm, "an offline send must not reach the success step")
        XCTAssertNotNil(model.errorMessage)
        XCTAssertTrue(model.errorMessage?.localizedCaseInsensitiveContains("offline") == true)
        XCTAssertEqual(model.resetToken, initialToken + 1, "the slider must snap back")
        XCTAssertFalse(model.isSending)
    }

    func testAvailableSpendableSats_onchainWithReadyChannelIsTheChannelBalance() {
        // A send to an address with a ready channel is a splice-out from that channel, so the
        // on-chain balance must not be counted as spendable for it.
        let appState = AppState()
        appState.concreteNodeService.channelsOverride = [readyChannel(outboundSats: 20_000)]
        appState.lightningBalanceSats = 20_000
        appState.spendableOnchainSats = 30_000
        appState.isSweeping = false
        let model = SendFlowModel()
        model.inputText = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        model.onInputChanged()

        XCTAssertEqual(model.availableSpendableSats(appState: appState), 20_000)
        let spliceFee = model.estimatedFeeSatsForAmount(sats: 20_000, appState: appState)
        XCTAssertEqual(model.calculateMaxSendableSats(appState: appState) + spliceFee, 20_000)

        model.amountUnit = .sats
        model.amountInputText = "25000"
        XCTAssertTrue(model.isInsufficientBalance(appState: appState))

        // With no ready channel the on-chain balance is what is spendable.
        appState.concreteNodeService.channelsOverride = []
        model.feeRateSatVb = 10
        XCTAssertEqual(model.availableSpendableSats(appState: appState), 30_000)
    }

    func testCalculateMaxSendableSats_reservesRoutingFeeCeiling() throws {
        // The ceiling is 1% + 50 sats, rounded up: max is the largest amount with
        // max + cap(max) <= available, and max + 1 + cap(max + 1) > available.
        let appState = AppState()
        appState.concreteNodeService.channelsOverride = [readyChannel(outboundSats: 10_000_000)]
        let model = SendFlowModel()
        model.destination = .lightningAddress(
            handle: "alice",
            domain: "tips.net",
            url: try XCTUnwrap(URL(string: "https://tips.net"))
        )

        let cases: [(available: UInt64, max: UInt64, cap: UInt64)] = [
            (100_000, 98_960, 1_040),
            (50_000, 49_455, 545),
            (1_000, 940, 60),
            (100, 49, 51),
            (52, 1, 51),
            (51, 0, 0),
            (1, 0, 0)
        ]
        for expected in cases {
            appState.lightningBalanceSats = expected.available
            let maxSats = model.calculateMaxSendableSats(appState: appState)
            XCTAssertEqual(maxSats, expected.max, "available \(expected.available)")
            XCTAssertEqual(model.estimatedFeeSatsForAmount(sats: maxSats, appState: appState), expected.cap)
        }

        for available: UInt64 in [50_052, 50_053, 50_054, 12_345, 1_000, 999_999, 1, 2, 3] {
            appState.lightningBalanceSats = available
            let maxSats = model.calculateMaxSendableSats(appState: appState)
            let fee = model.estimatedFeeSatsForAmount(sats: maxSats, appState: appState)
            XCTAssertLessThanOrEqual(maxSats + fee, available, "available \(available): \(maxSats) + \(fee) overshoots")
            if maxSats > 0 {
                let nextFee = model.estimatedFeeSatsForAmount(sats: maxSats + 1, appState: appState)
                XCTAssertGreaterThan(
                    maxSats + 1 + nextFee,
                    available,
                    "available \(available): \(maxSats) is not maximal"
                )
            }
        }
    }

    func testLightningFee_isTheRoutingFeeCeilingRegardlessOfChannelPolicy() throws {
        let appState = AppState()
        appState.concreteNodeService.channelsOverride = [readyChannel(outboundSats: 10_000_000)]
        let model = SendFlowModel()
        model.destination = .lightningAddress(
            handle: "alice",
            domain: "tips.net",
            url: try XCTUnwrap(URL(string: "https://tips.net"))
        )

        XCTAssertEqual(model.estimatedFeeSatsForAmount(sats: 0, appState: appState), 0)
        XCTAssertEqual(model.estimatedFeeSatsForAmount(sats: 1, appState: appState), 51)
        XCTAssertEqual(model.estimatedFeeSatsForAmount(sats: 100_000, appState: appState), 1_050)
    }

    func testInsufficientBalance_flipsExactlyWhereAmountPlusRoutingCeilingExceedsBalance() throws {
        let appState = AppState()
        appState.lightningBalanceSats = 50_000
        let model = SendFlowModel()
        model.destination = .lightningAddress(
            handle: "alice",
            domain: "tips.net",
            url: try XCTUnwrap(URL(string: "https://tips.net"))
        )
        model.amountUnit = .sats

        // 49,455 + 545 = 50,000 fits exactly.
        model.amountInputText = "49455"
        XCTAssertFalse(model.isInsufficientBalance(appState: appState))
        model.step = .amount
        model.proceedFromAmount(appState: appState)
        XCTAssertEqual(model.step, .confirm)

        // 49,456 + 545 = 50,001 does not, although the amount alone fits.
        model.amountInputText = "49456"
        XCTAssertTrue(model.isInsufficientBalance(appState: appState))
        model.step = .amount
        model.proceedFromAmount(appState: appState)
        XCTAssertEqual(model.step, .amount)
        XCTAssertTrue(model.errorMessage?.contains("estimated fee") == true)
    }

    func testSendPaymentResult_exposesOutcomeAccessors() {
        let lightning = SendPaymentResult(sentAmountMsat: 10_000, outcome: .lightning(paymentId: "pid"))
        XCTAssertEqual(lightning.paymentId, "pid")
        XCTAssertNil(lightning.txid)

        let onchain = SendPaymentResult(sentAmountMsat: 10_000, outcome: .onchain(txid: "txid"))
        XCTAssertEqual(onchain.txid, "txid")
        XCTAssertNil(onchain.paymentId)

        let splice = SendPaymentResult(sentAmountMsat: 10_000, outcome: .spliceOut)
        XCTAssertNil(splice.paymentId)
        XCTAssertNil(splice.txid)
    }

    func testProceedFromAmount_blocksWhenAmountPlusFeeExceedsBalance() {
        let appState = AppState()
        appState.hasReadyChannel = false
        appState.spendableOnchainSats = 10_000
        let model = SendFlowModel()
        model.inputText = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        model.onInputChanged()
        model.feeRateSatVb = 10
        model.selectedFeeTier = .standard
        model.step = .amount
        model.amountUnit = .sats
        // 9,000 fits on its own, but 9,000 + 1,400 fee does not.
        model.amountInputText = "9000"

        model.proceedFromAmount(appState: appState)

        XCTAssertEqual(model.step, .amount)
        XCTAssertTrue(model.errorMessage?.contains("estimated fee") == true)
    }

    func testSuccessStatus_reflectsSettlementState() {
        let model = SendFlowModel()

        model.successTxid = "txid"
        model.isPendingSettlement = false
        XCTAssertEqual(model.successStatus, .awaitingConfirmation)

        model.successTxid = nil
        model.successPaymentId = "pid"
        XCTAssertEqual(model.successStatus, .completed)

        model.isPendingSettlement = true
        XCTAssertEqual(model.successStatus, .pending)

        model.successPaymentId = nil
        XCTAssertEqual(model.successStatus, .pending, "A splice-out has no id yet and is pending")
    }

    func testCancelProceedFromRecipient_resetsStateAndIgnoresLateFailure() async throws {
        let service = SuspendingLNURLService(delays: [.milliseconds(100)], shouldThrow: true)
        let model = SendFlowModel(expectedNetwork: .bitcoin, lnurlService: service)
        model.destination = .lnurlPay(url: try XCTUnwrap(URL(string: "https://ln.tips/user")))

        model.startProceedFromRecipient(appState: AppState())
        await waitUntil { model.isFetchingLNURL }
        model.cancelProceedFromRecipient()

        XCTAssertFalse(model.isFetchingLNURL)
        XCTAssertEqual(model.step, .recipient)
        XCTAssertNil(model.errorMessage)

        // The cancelled fetch still throws later; its error must not surface.
        try await Task.sleep(for: .milliseconds(300))
        XCTAssertFalse(model.isFetchingLNURL)
        XCTAssertEqual(model.step, .recipient)
        XCTAssertNil(model.errorMessage)
        XCTAssertNil(model.lnurlParams)
    }

    func testStartProceedFromRecipient_ignoresDuplicateTapsAndStaleCancelledTail() async throws {
        // First fetch finishes before the second, so the cancelled tail runs while the newer fetch is in flight.
        let service = SuspendingLNURLService(delays: [.milliseconds(100), .milliseconds(600)], shouldThrow: false)
        let model = SendFlowModel(expectedNetwork: .bitcoin, lnurlService: service)
        model.destination = .lnurlPay(url: try XCTUnwrap(URL(string: "https://ln.tips/user")))
        let appState = AppState()

        model.startProceedFromRecipient(appState: appState)
        model.startProceedFromRecipient(appState: appState)
        await waitUntil { model.isFetchingLNURL }
        let firstCallCount = await service.callCount
        XCTAssertEqual(firstCallCount, 1, "A duplicate tap must not start a second fetch")

        model.cancelProceedFromRecipient()
        model.startProceedFromRecipient(appState: appState)
        await waitUntil { await service.callCount == 2 }

        // Cancelled first fetch returns params; it must neither advance nor hide the newer spinner.
        try await Task.sleep(for: .milliseconds(300))
        XCTAssertTrue(model.isFetchingLNURL)
        XCTAssertEqual(model.step, .recipient)
        XCTAssertNil(model.lnurlParams)

        await waitUntil { model.step == .amount }
        XCTAssertEqual(model.step, .amount)
        XCTAssertNotNil(model.lnurlParams)
        XCTAssertFalse(model.isFetchingLNURL)
    }

    // MARK: - LNURL invoice quote

    private func lnurlQuote(
        _ binding: LNURLDescriptionBinding = .matchesMetadata,
        amountMsat: UInt64 = 50_000,
        comment: String? = nil,
        expiresAt: Date = .distantFuture
    ) -> LNURLInvoiceQuote {
        LNURLInvoiceQuote(
            invoice: LNURLServiceTests.valid50kInvoice,
            amountMsat: amountMsat,
            comment: comment,
            binding: binding,
            expiresAt: expiresAt
        )
    }

    /// A 50 sat LNURL send on the amount step, ready to enter confirm.
    private func lnurlAmountStepModel(service: MockLNURLService) throws -> (SendFlowModel, AppState) {
        let (appState, _) = try makeAppStateWithDatabase()
        appState.lightningBalanceSats = 100_000
        let model = SendFlowModel(expectedNetwork: .regtest, lnurlService: service)
        model.destination = .lnurlPay(url: try XCTUnwrap(URL(string: "https://ln.tips/user")))
        model.lnurlParams = LNURLPayParams(
            tag: "payRequest",
            callback: "https://ln.tips/cb",
            minSendable: 1000,
            maxSendable: 50_000_000,
            metadata: "[]",
            commentAllowed: nil
        )
        model.step = .amount
        model.amountUnit = .sats
        model.amountInputText = "50"
        return (model, appState)
    }

    func testLNURLInvoiceQuote_noticeOnlyWhenDescriptionIsUnbound() {
        XCTAssertFalse(lnurlQuote(.matchesMetadata).isDescriptionUnbound)
        XCTAssertTrue(lnurlQuote(.mismatchedHash(invoiceHash: "00")).isDescriptionUnbound)
        XCTAssertTrue(lnurlQuote(.direct).isDescriptionUnbound)
    }

    func testLNURLInvoiceQuote_payableOnlyWhileUnexpiredWithSafetyMargin() {
        let now = Date(timeIntervalSince1970: 1_000)
        let margin = LNURLInvoiceQuote.expiryMarginSecs
        let quote = lnurlQuote(comment: "hi", expiresAt: now.addingTimeInterval(60))

        XCTAssertFalse(quote.isExpired(at: now))
        XCTAssertFalse(quote.isExpired(at: now.addingTimeInterval(60 - margin - 1)))
        XCTAssertTrue(quote.isExpired(at: now.addingTimeInterval(60 - margin)), "expired exactly at the margin")
        XCTAssertTrue(quote.isExpired(at: now.addingTimeInterval(60)))
        XCTAssertNil(LNURLInvoiceQuote.normalizedComment("   "))
    }

    func testLNURLQuote_fixesTheAmountShownCheckedAndPaid() throws {
        let (model, appState) = try lnurlModel(balanceSats: 100_000, maxSendableSats: 50_000)
        model.amountInputText = "40000"
        model.step = .confirm
        model.lnurlQuote = lnurlQuote(amountMsat: 25_000_000)

        // Once quoted, the invoice amount (not the live input) drives the confirm step and the balance check.
        XCTAssertEqual(model.sendAmountSats(appState: appState), 25000)
        XCTAssertEqual(model.displayedAmountSats(appState: appState), 25000)
        XCTAssertEqual(model.estimatedFeeSats(appState: appState), 300)
        XCTAssertEqual(model.totalDebitSats(appState: appState), 25300)
    }

    func testApplySettlement_failedLNURLPaymentRefreshesQuoteForRetry() async throws {
        let service = MockLNURLService()
        await service.setStubbedQuotes([lnurlQuote()])
        let (model, appState) = try lnurlAmountStepModel(service: service)
        model.proceedFromAmount(appState: appState)
        model.loadLNURLQuoteIfNeeded(appState: appState)
        await waitUntil { model.lnurlQuote != nil }

        model.applySettlement(
            .failed(reason: "Route not found"),
            sentMsat: 50_000,
            paymentId: "pid",
            appState: appState
        )

        XCTAssertEqual(model.errorMessage, "Route not found")
        await waitUntil { await service.fetchInvoiceCallCount == 2 }
        await waitUntil { model.lnurlQuote != nil }
        XCTAssertNotNil(model.lnurlQuote)
    }

    func testEnteringConfirm_fetchesLNURLQuoteOnceAndGatesSlideUntilLoaded() async throws {
        let service = MockLNURLService()
        await service.setStubbedQuotes([lnurlQuote()])
        await service.setHoldsInvoiceFetches(true)
        let (model, appState) = try lnurlAmountStepModel(service: service)

        model.proceedFromAmount(appState: appState)
        model.loadLNURLQuoteIfNeeded(appState: appState) // the confirm view's task
        await waitUntil { await service.heldInvoiceFetchCount == 1 }

        XCTAssertEqual(model.step, .confirm)
        XCTAssertTrue(model.isFetchingLNURLQuote)
        XCTAssertFalse(model.isLNURLQuoteReady, "the slide waits for the invoice")

        await service.releaseInvoiceFetches()
        await waitUntil { model.lnurlQuote != nil }
        model.loadLNURLQuoteIfNeeded(appState: appState)

        XCTAssertEqual(model.lnurlQuote, lnurlQuote())
        XCTAssertTrue(model.isLNURLQuoteReady)
        XCTAssertFalse(model.isFetchingLNURLQuote)
        let calls = await service.fetchInvoiceCallCount
        XCTAssertEqual(calls, 1)
    }

    func testLNURLQuote_unboundBindingIsKeptForTheNotice() async throws {
        for binding in [LNURLDescriptionBinding.mismatchedHash(invoiceHash: "00"), .direct, .matchesMetadata] {
            let service = MockLNURLService()
            await service.setStubbedQuotes([lnurlQuote(binding)])
            let (model, appState) = try lnurlAmountStepModel(service: service)

            model.proceedFromAmount(appState: appState)
            await waitUntil { model.lnurlQuote != nil }

            XCTAssertEqual(model.lnurlQuote?.binding, binding)
            XCTAssertEqual(model.lnurlQuote?.isDescriptionUnbound, binding != .matchesMetadata)
        }
    }

    func testLNURLQuote_fetchFailureShowsErrorAndRetryLoadsQuote() async throws {
        let service = MockLNURLService()
        await service.setShouldThrowError(LNURLError.invalidResponse)
        let (model, appState) = try lnurlAmountStepModel(service: service)

        model.proceedFromAmount(appState: appState)
        await waitUntil { model.lnurlQuoteError != nil }
        XCTAssertFalse(model.isLNURLQuoteReady)
        XCTAssertFalse(model.isFetchingLNURLQuote)

        await service.setShouldThrowError(nil)
        await service.setStubbedQuotes([lnurlQuote()])
        model.startLNURLQuoteFetch(appState: appState)
        await waitUntil { model.lnurlQuote != nil }
        XCTAssertNil(model.lnurlQuoteError)
        XCTAssertTrue(model.isLNURLQuoteReady)
    }

    func testExecuteSend_LNURLPaysQuotedInvoiceWithoutRefetching() async throws {
        let service = MockLNURLService()
        await service.setStubbedQuotes([lnurlQuote(.direct)])
        let (model, appState) = try lnurlAmountStepModel(service: service)
        var paid: [(Bolt11Invoice, UInt64)] = []
        appState.concreteNodeService.sendPaymentUsingAmountOverride = { invoice, amountMsat in
            paid.append((invoice, amountMsat))
            // Settled before the executor records it, so settlement resolves without waiting.
            try self.seedPayment(XCTUnwrap(appState.databaseService), id: "lnurl-pid", status: "completed")
            return "lnurl-pid"
        }
        model.proceedFromAmount(appState: appState)
        await waitUntil { model.lnurlQuote != nil }

        await model.executeSend(appState: appState)

        XCTAssertEqual(paid.count, 1)
        XCTAssertEqual(paid.first?.0, try Bolt11Invoice.fromStr(invoiceStr: LNURLServiceTests.valid50kInvoice))
        XCTAssertEqual(paid.first?.1, 50_000)
        let calls = await service.fetchInvoiceCallCount
        XCTAssertEqual(calls, 1, "the slide pays the quoted invoice, never a second fetch")
        XCTAssertEqual(model.step, .success)
        XCTAssertNil(model.lnurlQuote, "leaving confirm drops the quote")
    }

    func testExecuteSend_expiredLNURLQuoteRefreshesAndWaitsForAnotherSlide() async throws {
        let service = MockLNURLService()
        await service.setStubbedQuotes([lnurlQuote()])
        let (model, appState) = try lnurlAmountStepModel(service: service)
        var paymentAttempts = 0
        appState.concreteNodeService.sendPaymentUsingAmountOverride = { _, _ in
            paymentAttempts += 1
            throw NodeServiceError.notRunning
        }
        model.step = .confirm
        model.lnurlQuote = lnurlQuote(expiresAt: Date(timeIntervalSinceNow: -1))
        let token = model.resetToken

        await model.executeSend(appState: appState)

        XCTAssertEqual(paymentAttempts, 0, "an expired quote is never paid nor swapped for a new one silently")
        XCTAssertEqual(model.resetToken, token + 1, "the slider snaps back for another slide")
        XCTAssertNotNil(model.errorMessage)
        XCTAssertEqual(model.step, .confirm)
        await waitUntil { model.lnurlQuote != nil }
        XCTAssertEqual(model.lnurlQuote, lnurlQuote(), "the fresh quote is shown for review")
        let calls = await service.fetchInvoiceCallCount
        XCTAssertEqual(calls, 1)
    }

    func testLNURLQuote_staleFetchAfterLeavingConfirmIsIgnored() async throws {
        let service = MockLNURLService()
        let stale = lnurlQuote(.direct)
        let fresh = lnurlQuote()
        await service.setStubbedQuotes([stale, fresh])
        await service.setHoldsInvoiceFetches(true)
        let (model, appState) = try lnurlAmountStepModel(service: service)

        model.proceedFromAmount(appState: appState)
        await waitUntil { await service.heldInvoiceFetchCount == 1 }
        let staleTask = try XCTUnwrap(model.lnurlQuoteTask)

        model.step = .amount // back
        XCTAssertNil(model.lnurlQuoteTask)
        XCTAssertFalse(model.isFetchingLNURLQuote)

        model.proceedFromAmount(appState: appState)
        await waitUntil { await service.heldInvoiceFetchCount == 2 }
        let freshTask = try XCTUnwrap(model.lnurlQuoteTask)

        await service.releaseInvoiceFetches()
        await staleTask.value
        await freshTask.value

        XCTAssertEqual(model.lnurlQuote, fresh, "the stale fetch must not overwrite the newer quote")
        XCTAssertFalse(model.isFetchingLNURLQuote)
        XCTAssertNil(model.lnurlQuoteTask)
    }

    private func waitUntil(timeout: Duration = .seconds(3), _ condition: () async -> Bool) async {
        let deadline = ContinuousClock.now + timeout
        while await !condition(), ContinuousClock.now < deadline {
            try? await Task.sleep(for: .milliseconds(10))
        }
    }

    /// Ignores cancellation and resolves after a per-call delay, so late results of cancelled fetches are exercised.
    private actor SuspendingLNURLService: LNURLServiceProtocol {
        private let delays: [Duration]
        private let shouldThrow: Bool
        private(set) var callCount = 0

        init(delays: [Duration], shouldThrow: Bool) {
            self.delays = delays
            self.shouldThrow = shouldThrow
        }

        func fetchPayParams(from _: URL) async throws -> LNURLPayParams {
            let delay = delays[min(callCount, delays.count - 1)]
            callCount += 1
            try? await Task.sleep(for: delay)
            if shouldThrow { throw LNURLError.invalidResponse }
            return LNURLPayParams(
                tag: "payRequest",
                callback: "https://ln.tips/cb",
                minSendable: 1000,
                maxSendable: 50_000_000,
                metadata: "[]",
                commentAllowed: nil
            )
        }

        func fetchInvoice(params _: LNURLPayParams, amountMsat _: UInt64,
                          comment _: String?) async throws -> LNURLInvoiceQuote {
            throw LNURLError.invalidResponse
        }
    }

    func testApplySettlement_timedOutStaysPendingNotCompleted() {
        let model = SendFlowModel()
        model.applySettlement(.timedOut, sentMsat: 21_000_000, paymentId: "pid", appState: AppState())

        XCTAssertEqual(model.step, .success)
        XCTAssertEqual(model.successStatus, .pending)
        XCTAssertEqual(model.successPaymentId, "pid")
        XCTAssertEqual(model.sentAmountMsat, 21_000_000)
    }

    func testApplySettlement_settledCompletesAndFailedStaysOnStep() {
        let settled = SendFlowModel()
        settled.applySettlement(.settled, sentMsat: 1_000_000, paymentId: "pid", appState: AppState())
        XCTAssertEqual(settled.successStatus, .completed)

        let failed = SendFlowModel()
        failed.step = .confirm
        failed.applySettlement(
            .failed(reason: "Route not found"),
            sentMsat: 1_000_000,
            paymentId: "pid",
            appState: AppState()
        )
        XCTAssertEqual(failed.step, .confirm)
        XCTAssertEqual(failed.errorMessage, "Route not found")
    }

    func testApplyLateSettlement_pendingReceiptFollowsOutcome() {
        let settled = SendFlowModel()
        settled.applySettlement(.timedOut, sentMsat: 1_000_000, paymentId: "pid", appState: AppState())
        settled.applyLateSettlement(.timedOut, appState: AppState())
        XCTAssertEqual(settled.successStatus, .pending)
        settled.applyLateSettlement(.settled, appState: AppState())
        XCTAssertEqual(settled.step, .success)
        XCTAssertEqual(settled.successStatus, .completed)

        let failed = SendFlowModel()
        failed.applySettlement(.timedOut, sentMsat: 1_000_000, paymentId: "pid", appState: AppState())
        failed.applyLateSettlement(.failed(reason: "Route not found"), appState: AppState())
        XCTAssertEqual(failed.step, .confirm)
        XCTAssertEqual(failed.errorMessage, "Route not found")
        XCTAssertFalse(failed.isPendingSettlement)
    }

    func testApplyLateSettlement_ignoredWhenReceiptIsNotPending() {
        let model = SendFlowModel()
        model.applySettlement(.settled, sentMsat: 1_000_000, paymentId: "pid", appState: AppState())
        model.applyLateSettlement(.failed(reason: "Route not found"), appState: AppState())
        XCTAssertEqual(model.step, .success)
        XCTAssertEqual(model.successStatus, .completed)
        XCTAssertNil(model.errorMessage)
    }

    func testPaymentRecordStatus_pendingIsNeitherSettledNorFailed() {
        func record(_ status: String) -> PaymentRecord {
            PaymentRecord(
                id: 1,
                paymentId: "pid",
                paymentType: "lightning",
                direction: "sent",
                amountMsat: 1000,
                amountUSD: nil,
                btcPrice: nil,
                counterparty: nil,
                status: status,
                createdAt: 0,
                feeMsat: 0,
                txid: nil,
                address: nil,
                confirmations: 0,
                txBlockHeight: nil
            )
        }
        XCTAssertFalse(record("pending").isSettled)
        XCTAssertFalse(record("pending").isFailed)
        XCTAssertTrue(record("completed").isSettled)
        XCTAssertTrue(record("failed").isFailed)
        XCTAssertFalse(record("failed").isSettled)
    }

    func testSendOnchain_refusesWhileSweeping() async {
        let appState = AppState()
        appState.isSweeping = true
        do {
            _ = try await SendPaymentExecutor.sendOnchain(
                address: "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq",
                effectiveSats: 10000,
                price: 0,
                feeRateSatVb: 5,
                appState: appState
            )
            XCTFail("An on-chain send must not dispatch while a sweep holds the wallet's UTXOs")
        } catch {
            XCTAssertEqual(error.localizedDescription, "A splice is already in progress")
        }
    }

    func testSendOnchain_spliceOutPicksTheChannelThatCoversAmountPlusFee() async throws {
        let (appState, _) = try makeAppStateWithDatabase()
        let amount: UInt64 = 40000
        let fee = PaymentFeeEstimator.estimateSpliceOutFee(feeRateSatVb: 5)
        // The smaller channel covers the amount but is one sat short of amount + fee.
        appState.concreteNodeService.channelsOverride = [
            readyChannel(outboundSats: amount + fee - 1, id: "short"),
            readyChannel(outboundSats: amount + fee + 10000, id: "large")
        ]
        var splicedChannels: [String] = []
        appState.concreteNodeService.spliceOutOverride = { userChannelId, _, _, _ in
            splicedChannels.append(userChannelId)
        }

        let result = try await SendPaymentExecutor.sendOnchain(
            address: "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq",
            effectiveSats: amount,
            price: 0,
            feeRateSatVb: 5,
            appState: appState
        )

        XCTAssertEqual(splicedChannels, ["large"], "The executor must reserve the splice fee when picking a channel")
        XCTAssertEqual(result.outcome, .spliceOut)
    }

    func testApplyRecommendedFees_setsBaseRateAndRefreshesMaxText() {
        let appState = AppState()
        appState.spendableOnchainSats = 100_000
        let model = SendFlowModel()
        model.inputText = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        model.onInputChanged()
        model.amountUnit = .sats
        model.applyPercentage(100, totalBalanceSats: 100_000, btcPrice: 0, appState: appState)
        let placeholderText = model.amountInputText
        let fees = RecommendedFees(fastestFee: 3, halfHourFee: 2, hourFee: 1, minimumFee: 1)

        model.applyRecommendedFees(fees, appState: appState)

        XCTAssertEqual(model.recommendedFees, fees)
        XCTAssertEqual(model.feeRateSatVb, 2)
        XCTAssertNotEqual(model.amountInputText, placeholderText, "Max must be re-derived at the real rate")
        XCTAssertEqual(
            model.amountInputText,
            SendAmountCalculator.formatSatsForUnit(
                model.calculateMaxSendableSats(appState: appState),
                unit: .sats,
                btcPrice: 0
            )
        )
    }

    func testLnurlParams_cachesDownsampledPayeeAvatar() throws {
        let side: CGFloat = 1000
        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        let png = UIGraphicsImageRenderer(size: CGSize(width: side, height: side), format: format)
            .pngData { context in
                UIColor.orange.setFill()
                context.fill(CGRect(x: 0, y: 0, width: side, height: side))
            }
        let metadata = "[[\"text/plain\",\"Tip\"],[\"image/png;base64\",\"\(png.base64EncodedString())\"]]"
        let model = SendFlowModel()

        model.lnurlParams = LNURLPayParams(
            tag: "payRequest",
            callback: "https://service.com/callback",
            minSendable: 1000,
            maxSendable: 1_000_000,
            metadata: metadata,
            commentAllowed: nil
        )

        let avatar = try XCTUnwrap(model.payeeAvatar)
        XCTAssertLessThanOrEqual(max(avatar.width, avatar.height), LNURLAvatar.maxPixelSize)
        model.lnurlParams = nil
        XCTAssertNil(model.payeeAvatar)
    }

    // Regtest invoice that expired one second after creation.
    private static let expiredRegtestInvoice =
        "lnbcrt500n1p4tkum6hp5uwcvgs5clswpfxhm7nyfjmaeysn6us0yvjdexn9yjkv3k7zjhp2snp4qf7cucxts7m2m34lwa78u7mv7x5kdpclmamjugwgm3jpevvwtge0jpp583gggyx4gapnxcynr0xyufahkyxthd6a9h235s904n5pmjwvxvpqsp5gz0j34zt87chh6dr0etekngg3y7snw6tnsrdtpw03vr2h5nuetdq9qyysgqcqzp2xqppd49a5hs3dpn5ssgqryd6m7utpcf6ysz4t9yhx6hl2cl4j94283m5dchu6xduq8ca4946qggzw7n28wgutuud4qga56l4lww8pkjmu9qpdkkksu"

    func testInput_rejectsInvoiceForAnotherNetwork() {
        let model = SendFlowModel(expectedNetwork: .bitcoin)
        model.inputText = Self.expiredRegtestInvoice

        XCTAssertNil(model.destination)
        guard case .invalid = model.classification else {
            return XCTFail("A regtest invoice must be rejected on a mainnet wallet")
        }
    }

    func testInput_reclassifiesWhenNetworkBecomesKnown() {
        let model = SendFlowModel()
        model.inputText = Self.expiredRegtestInvoice
        XCTAssertNotNil(model.destination)

        model.expectedNetwork = .bitcoin

        XCTAssertNil(model.destination)
        guard case .invalid = model.classification else {
            return XCTFail("Learning the network must re-check text typed before it was known")
        }
    }

    func testProceedFromRecipient_rejectsExpiredInvoice() async {
        let model = SendFlowModel()
        model.inputText = Self.expiredRegtestInvoice

        await model.proceedFromRecipient(appState: AppState())

        XCTAssertEqual(model.step, .recipient)
        XCTAssertTrue(model.errorMessage?.contains("expired") == true)
    }

    func testIsFeeRateReady_onchainWaitsForARealRate() {
        let model = SendFlowModel()
        model.inputText = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        model.selectedFeeTier = .standard
        XCTAssertFalse(model.isFeeRateReady, "The review must not offer a placeholder rate as the fee")

        model.feeRateSatVb = 4
        XCTAssertTrue(model.isFeeRateReady)
    }

    // MARK: - Max amount

    func testMaxAmount_onchainFollowsSelectedFeeTierAndEmptiesWallet() {
        let appState = AppState()
        appState.hasReadyChannel = false
        appState.spendableOnchainSats = 100_000
        let model = SendFlowModel()
        model.inputText = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        model.feeRateSatVb = 10
        model.applyPercentage(100, totalBalanceSats: 100_000, btcPrice: 65000, appState: appState)

        XCTAssertTrue(model.isMaxAmount)
        XCTAssertTrue(model.sendsEntireOnchainBalance(appState: appState))

        // Send-all transaction (250 vB): every tier is selectable and amount + fee is the whole balance.
        let expected: [(NetworkFeeSpeedTier, UInt64)] = [(.economy, 98000), (.standard, 97500), (.priority, 96750)]
        for (tier, amount) in expected {
            model.selectedFeeTier = tier
            XCTAssertEqual(model.sendAmountSats(appState: appState), amount, "\(tier)")
            XCTAssertEqual(
                model.sendAmountSats(appState: appState) + model.estimatedFeeSats(appState: appState),
                100_000
            )
            XCTAssertFalse(model.isInsufficientBalance(appState: appState), "\(tier)")
        }
    }

    func testMaxAmount_spliceOutFollowsSelectedFeeTier() {
        let appState = AppState()
        appState.hasReadyChannel = true
        appState.concreteNodeService.channelsOverride = [readyChannel(outboundSats: 50000)]
        appState.lightningBalanceSats = 50000
        let model = SendFlowModel()
        model.inputText = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        model.feeRateSatVb = 10
        model.applyPercentage(100, totalBalanceSats: 50000, btcPrice: 65000, appState: appState)

        XCTAssertFalse(model.sendsEntireOnchainBalance(appState: appState), "A splice-out is not a send-all")
        // Splice-out (180 vB) drawn from the single channel.
        model.selectedFeeTier = .standard
        XCTAssertEqual(model.sendAmountSats(appState: appState), 48200)
        model.selectedFeeTier = .priority
        XCTAssertEqual(model.sendAmountSats(appState: appState), 47660)
        XCTAssertFalse(model.isInsufficientBalance(appState: appState))
    }

    func testMaxAmount_turnedOffByOtherPercentageOrNewDestination() {
        let appState = AppState()
        appState.hasReadyChannel = false
        appState.spendableOnchainSats = 100_000
        let model = SendFlowModel()
        model.inputText = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        model.feeRateSatVb = 10

        model.applyPercentage(100, totalBalanceSats: 100_000, btcPrice: 65000, appState: appState)
        model.applyPercentage(50, totalBalanceSats: 100_000, btcPrice: 65000, appState: appState)
        XCTAssertFalse(model.isMaxAmount)

        model.applyPercentage(100, totalBalanceSats: 100_000, btcPrice: 65000, appState: appState)
        model.inputText = "bc1q9vza2e8x573nczrlzms0wvx3gsqjx7vavgkx0l"
        XCTAssertFalse(model.isMaxAmount)
    }

    func testSendAllOnchain_refusesWhileSweeping() async {
        let appState = AppState()
        appState.isSweeping = true
        do {
            _ = try await SendPaymentExecutor.sendAllOnchain(
                address: "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq",
                price: 0,
                feeRateSatVb: 5,
                appState: appState
            )
            XCTFail("Send-all spends every UTXO a sweep has committed")
        } catch {
            XCTAssertEqual(error.localizedDescription, "A splice is already in progress")
        }
    }

    func testAmountEdited_keepsMaxOnlyWhileTextIsTheMaxAmount() {
        let appState = AppState()
        appState.hasReadyChannel = false
        appState.spendableOnchainSats = 100_000
        let model = SendFlowModel()
        model.inputText = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        model.feeRateSatVb = 10
        model.amountUnit = .sats
        model.applyPercentage(100, totalBalanceSats: 100_000, btcPrice: 65000, appState: appState)

        model.amountEdited(appState: appState)
        XCTAssertTrue(model.isMaxAmount, "Max text unchanged keeps Max")

        model.amountInputText = "5000"
        model.amountEdited(appState: appState)
        XCTAssertFalse(model.isMaxAmount)
        XCTAssertEqual(model.sendAmountSats(appState: appState), 5000)
    }

    // MARK: - On-chain wallet send-all (Settings)

    func testOnchainWalletSendAll_withReadyChannelEmptiesWalletInsteadOfSplicing() {
        let appState = AppState()
        appState.hasReadyChannel = true
        appState.concreteNodeService.channelsOverride = [readyChannel(outboundSats: 50000)]
        appState.lightningBalanceSats = 50000
        appState.spendableOnchainSats = 100_000
        appState.isSweeping = false
        let model = SendFlowModel()
        model.destination = .onchain(address: "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq", amountSats: nil)
        model.feeRateSatVb = 10
        XCTAssertTrue(model.isSpliceOut(appState: appState), "An entered amount with a ready channel splices out")

        model.sendsAllFromOnchainWallet = true

        XCTAssertFalse(model.isMaxAmount, "The on-chain wallet send-all is not the main-flow Max")
        XCTAssertFalse(model.isSpliceOut(appState: appState))
        let fee = PaymentFeeEstimator.estimateOnchainFee(feeRateSatVb: 10, isSendAll: true)
        XCTAssertEqual(model.estimatedFeeSats(appState: appState), fee)
        XCTAssertEqual(model.availableSpendableSats(appState: appState), 100_000)
        XCTAssertEqual(model.totalDebitSats(appState: appState), 100_000)
        XCTAssertEqual(model.sendAmountSats(appState: appState), 100_000 - fee)
        XCTAssertFalse(model.isInsufficientBalance(appState: appState))

        model.resetFlow()
        XCTAssertFalse(model.sendsAllFromOnchainWallet)
    }

    func testIsSpliceOut_falseWhileSweepingEvenWithReadyChannel() {
        let appState = AppState()
        appState.hasReadyChannel = true
        appState.concreteNodeService.channelsOverride = [readyChannel(outboundSats: 50000)]
        appState.isSweeping = true
        let model = SendFlowModel()

        XCTAssertFalse(model.isSpliceOut(appState: appState))

        appState.isSweeping = false
        XCTAssertTrue(model.isSpliceOut(appState: appState))
    }

    func testTotalDebitAndBaseFeeRate_withoutOnchainWalletSendAll() {
        let appState = AppState()
        appState.hasReadyChannel = false
        appState.spendableOnchainSats = 100_000
        let model = SendFlowModel()
        model.inputText = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        XCTAssertEqual(model.baseFeeRateSatVb, 10, "Placeholder until a rate loads")
        model.feeRateSatVb = 4
        XCTAssertEqual(model.baseFeeRateSatVb, 4)
        model.amountUnit = .sats
        model.amountInputText = "5000"

        let fee = PaymentFeeEstimator.estimateOnchainFee(feeRateSatVb: 4, isSendAll: false)
        XCTAssertEqual(model.estimatedFeeSats(appState: appState), fee)
        XCTAssertEqual(model.totalDebitSats(appState: appState), 5000 + fee)
    }

    func testOnchainWalletSendAll_balanceBelowFeeSendsNothingButDebitsBalance() {
        let appState = AppState()
        appState.hasReadyChannel = false
        appState.spendableOnchainSats = 100
        let model = SendFlowModel()
        model.destination = .onchain(address: "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq", amountSats: nil)
        model.feeRateSatVb = 10
        model.sendsAllFromOnchainWallet = true

        XCTAssertGreaterThan(model.estimatedFeeSats(appState: appState), 100)
        XCTAssertEqual(model.sendAmountSats(appState: appState), 0)
        XCTAssertEqual(model.totalDebitSats(appState: appState), 100)
        XCTAssertFalse(model.isInsufficientBalance(appState: appState))
    }

    func testOnchainAmountReviewRules_amountMode() {
        let appState = AppState()
        appState.hasReadyChannel = false
        appState.spendableOnchainSats = 100_000
        let model = SendFlowModel()
        model.destination = .onchain(address: "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq", amountSats: nil)
        model.feeRateSatVb = 10
        model.amountUnit = .sats

        model.amountInputText = ""
        XCTAssertEqual(model.displayedAmountSats(appState: appState), 0)
        XCTAssertFalse(model.exceedsAvailableAmount(appState: appState))
        XCTAssertFalse(model.canReviewOnchainAmount(appState: appState), "A zero amount cannot be reviewed")

        model.amountInputText = "5000"
        XCTAssertEqual(model.displayedAmountSats(appState: appState), 5000)
        XCTAssertFalse(model.exceedsAvailableAmount(appState: appState))
        XCTAssertTrue(model.canReviewOnchainAmount(appState: appState))

        model.amountInputText = "200000"
        XCTAssertEqual(model.displayedAmountSats(appState: appState), 200_000)
        XCTAssertTrue(model.exceedsAvailableAmount(appState: appState))
        XCTAssertFalse(model.canReviewOnchainAmount(appState: appState))
    }

    func testOnchainAmountReviewRules_sendAllMode() {
        let appState = AppState()
        appState.hasReadyChannel = false
        appState.spendableOnchainSats = 100_000
        let model = SendFlowModel()
        model.destination = .onchain(address: "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq", amountSats: nil)
        model.feeRateSatVb = 10
        model.amountUnit = .sats
        model.amountInputText = "200000"
        model.sendsAllFromOnchainWallet = true

        XCTAssertEqual(model.displayedAmountSats(appState: appState), 100_000, "Send-all shows the whole balance")
        XCTAssertFalse(model.exceedsAvailableAmount(appState: appState), "A typed amount is ignored for send-all")
        XCTAssertTrue(model.canReviewOnchainAmount(appState: appState))

        appState.spendableOnchainSats = 100
        XCTAssertEqual(model.displayedAmountSats(appState: appState), 100)
        XCTAssertTrue(model.canReviewOnchainAmount(appState: appState), "Send-all is reviewable even below the fee")
    }

    // MARK: - Settlement observer (database fast path)

    private func makeAppStateWithDatabase() throws -> (AppState, DatabaseService) {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let db = try DatabaseService(dataDir: dir)
        addTeardownBlock { try? FileManager.default.removeItem(at: dir) }
        let appState = AppState()
        appState.databaseService = db
        return (appState, db)
    }

    private func seedPayment(_ db: DatabaseService, id: String, status: String, amountMsat: UInt64 = 1_000_000) throws {
        _ = try db.paymentRepo.recordPayment(
            paymentId: id, paymentType: "lightning", direction: "sent", amountMsat: amountMsat,
            amountUSD: nil, btcPrice: nil, counterparty: nil, status: "pending"
        )
        if status != "pending" {
            try db.paymentRepo.updatePaymentStatus(paymentId: id, status: status)
        }
    }

    func testAwaitSettlement_returnsSettledImmediatelyWhenDatabaseRecordIsCompleted() async throws {
        let (appState, db) = try makeAppStateWithDatabase()
        try seedPayment(db, id: "pid-completed", status: "completed")

        let start = ContinuousClock.now
        let outcome = await PaymentSettlementObserver.awaitSettlement(
            paymentId: "pid-completed", timeoutSeconds: 1, appState: appState
        )
        let elapsed = start.duration(to: .now)

        guard case .settled = outcome else { return XCTFail("expected .settled, got \(outcome)") }
        XCTAssertLessThan(elapsed, .milliseconds(500), "a settled record must resolve without waiting for the timeout")
    }

    func testAwaitSettlement_returnsFailedImmediatelyWhenDatabaseRecordIsFailed() async throws {
        let (appState, db) = try makeAppStateWithDatabase()
        try seedPayment(db, id: "pid-failed", status: "failed")

        let start = ContinuousClock.now
        let outcome = await PaymentSettlementObserver.awaitSettlement(
            paymentId: "pid-failed", timeoutSeconds: 1, appState: appState
        )
        let elapsed = start.duration(to: .now)

        guard case .failed = outcome else { return XCTFail("expected .failed, got \(outcome)") }
        XCTAssertLessThan(elapsed, .milliseconds(500), "a failed record must resolve without waiting for the timeout")
    }

    func testAwaitSettlement_timesOutWhenDatabaseRecordIsStillPending() async throws {
        let (appState, db) = try makeAppStateWithDatabase()
        try seedPayment(db, id: "pid-pending", status: "pending")

        let outcome = await PaymentSettlementObserver.awaitSettlement(
            paymentId: "pid-pending", timeoutSeconds: 0.2, appState: appState
        )

        guard case .timedOut = outcome else { return XCTFail("expected .timedOut, got \(outcome)") }
    }

    // MARK: - Pre-dispatch balance guard and exact-msat pricing

    func testExecuteSend_blocksOnchainAmountAboveBalanceWithoutDispatching() async throws {
        let (appState, db) = try makeAppStateWithDatabase()
        appState.spendableOnchainSats = 10_000
        let model = SendFlowModel()
        model.inputText = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        model.onInputChanged()
        model.amountUnit = .sats
        model.amountInputText = "50000"
        model.feeRateSatVb = 10
        model.step = .confirm

        await model.executeSend(appState: appState)

        XCTAssertEqual(
            model.errorMessage,
            "Amount exceeds your balance. Available: \(UInt64(10_000).btcSpacedFormatted) BTC"
        )
        XCTAssertEqual(model.step, .confirm, "a blocked send must stay on the confirm step")
        XCTAssertFalse(model.isSending)
        let rows = try db.rawSQL.query("SELECT COUNT(*) FROM payments").first?.int64(0)
        XCTAssertEqual(rows, 0, "nothing may be recorded before the balance guard passes")
    }

    func testExecuteSend_fixedSubSatInvoicePaysOriginalInvoice() async throws {
        let (appState, db) = try makeAppStateWithDatabase()
        appState.lightningBalanceSats = 51 // 500 msat + 50,005 msat fee ceiling, rounded up once.
        let model = SendFlowModel(expectedNetwork: .regtest)
        // Signed regtest invoice for 500 msat with a 100-year expiry.
        model.inputText = "lnbcrt5n1pj48ugqdq02djkuepqw3jhxaqpp579kstmrt9yjg6trp4kc7jf3l0rj00wkwrw24q99z69u89nlyqexssp5qyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqs9qrsgqxq8zals8sqcqpj9jxr2ud9q646z0n5g5e4avra5jfc8hqsk84za22fc9tvxlemujy8jg8cklxm83s0nl3hsmpl8078c83c0wcsduxke48sqlkt8zrhxxqp4350mu"
        let invoice = try Bolt11Invoice.fromStr(invoiceStr: model.inputText)
        XCTAssertEqual(invoice.amountMilliSatoshis(), 500)
        var paid: [Bolt11Invoice] = []
        appState.concreteNodeService.sendPaymentOverride = { invoice in
            paid.append(invoice)
            try self.seedPayment(db, id: "sub-sat", status: "completed", amountMsat: 500)
            return "sub-sat"
        }

        await model.proceedFromRecipient(appState: appState)
        XCTAssertEqual(model.step, .confirm)
        XCTAssertEqual(model.sendAmountMsat(appState: appState), 500)
        XCTAssertEqual(model.totalDebitSats(appState: appState), 51)
        await model.executeSend(appState: appState)

        XCTAssertNil(model.errorMessage)
        XCTAssertEqual(paid, [invoice])
        XCTAssertEqual(model.step, .success)
        XCTAssertEqual(model.sentAmountMsat, 500)
    }

    func testExecuteSend_rechecksFractionalInvoiceAndFeeAgainstLatestBalance() async {
        let appState = AppState()
        appState.lightningBalanceSats = 52
        let model = SendFlowModel(expectedNetwork: .regtest)
        // 999 msat + 50,009 msat fee ceiling exceeds 51 sats.
        model.inputText = "lnbcrt9990p1pj48ugqdq02djkuepqw3jhxaqpp579kstmrt9yjg6trp4kc7jf3l0rj00wkwrw24q99z69u89nlyqexssp5qyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqs9qrsgqxq8zals8sqcqpjfr3vjp39gfk3p5rym0ark6qur4w50kq0yxhxtu3sqn3sep83ungn5xr0f855h3nelx9jsgqnhp8d6v2dtc6rk358jncjknyle78yr4gqlhjjvs"
        await model.proceedFromRecipient(appState: appState)
        XCTAssertEqual(model.step, .confirm)
        XCTAssertEqual(model.totalDebitSats(appState: appState), 52)

        appState.lightningBalanceSats = 51
        XCTAssertTrue(model.isInsufficientBalance(appState: appState))
        await model.performSend(appState: appState, authReason: "send") { _ in
            XCTFail("A drop below the full debit must block dispatch")
        }
        XCTAssertTrue(model.errorMessage?.hasPrefix("Amount exceeds your balance") == true)
    }

    func testAmountlessInvoiceStillRequiresPositiveManualAmount() async {
        let appState = AppState()
        appState.lightningBalanceSats = 100
        let model = SendFlowModel(expectedNetwork: .regtest)
        model.inputText = "lnbcrt1pj48ugqdq02djkuepqw3jhxaqpp579kstmrt9yjg6trp4kc7jf3l0rj00wkwrw24q99z69u89nlyqexssp5qyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqs9qrsgqxq8zals8sqcqpjppym3cu3xk63zqkyadq0uqmtjf9x58lx4m40c9vs0zalrjss3lz9cqla7wdsr00x89g2fprdc0av4gmg5pekyd7yv0ct2j83lsp0hlqqrduzqk"
        await model.proceedFromRecipient(appState: appState)
        XCTAssertEqual(model.step, .amount)
        await model.performSend(appState: appState, authReason: "send") { _ in
            XCTFail("An empty manual amount must block dispatch")
        }
        XCTAssertEqual(model.errorMessage, "Invalid amount.")

        model.amountUnit = .sats
        model.amountInputText = "1"
        XCTAssertEqual(model.sendAmountMsat(appState: appState), 1_000)
    }

    func testEstimatedFeeSats_fixedAmountBolt11UsesExactMsatNotRoundedSats() throws {
        let raw = "lnbc1pn8g249pp5f6ytj32ty90jhvw69enf30hwfgdhyymjewywcmfjevflg6s4z86qdqqcqzzgxqyz5vqrzjqwnvuc0u4txn35cafc7w94gxvq5p3cu9dd95f7hlrh0fvs46wpvhdfjjzh2j9f7ye5qqqqryqqqqthqqpysp5mm832athgcal3m7h35sc29j63lmgzvwc5smfjh2es65elc2ns7dq9qrsgqu2xcje2gsnjp0wn97aknyd3h58an7sjj6nhcrm40846jxphv47958c6th76whmec8ttr2wmg6sxwchvxmsc00kqrzqcga6lvsf9jtqgqy5yexa"
        let invoice = try Bolt11Invoice.fromStr(invoiceStr: raw)
        let model = SendFlowModel()
        model.destination = .bolt11(invoice: invoice, raw: raw, amountMsat: 100_000_999)

        // 100_000_999 / 100 + 50_000 = 1_050_009 msat -> rounds up to 1051 sats.
        XCTAssertEqual(model.estimatedFeeSats(appState: AppState()), 1_051)
        // Pricing the floored 100_000 sats would under-reserve by one sat.
        XCTAssertEqual(model.estimatedFeeSatsForAmount(sats: 100_000, appState: AppState()), 1_050)
    }

    // MARK: - Send preflight

    private func preflightInput(
        isOnline: Bool = true,
        isFeeRateReady: Bool = true,
        amountSats: UInt64 = 1_000,
        totalDebitSats: UInt64 = 2_000,
        availableSats: UInt64 = 10_000,
        sendsAllFromOnchainWallet: Bool = false
    ) -> SendPreflight.Input {
        SendPreflight.Input(
            isOnline: isOnline,
            isFeeRateReady: isFeeRateReady,
            amountMsat: amountSats * 1_000,
            totalDebitSats: totalDebitSats,
            availableSats: availableSats,
            sendsAllFromOnchainWallet: sendsAllFromOnchainWallet
        )
    }

    func testSendPreflight_offlineBlocksBeforeAnyOtherRule() {
        let input = preflightInput(isOnline: false, isFeeRateReady: false, amountSats: 0)
        XCTAssertEqual(SendPreflight.evaluate(input), .offline)
    }

    func testSendPreflight_feeRateNotReadyBlocks() {
        XCTAssertEqual(SendPreflight.evaluate(preflightInput(isFeeRateReady: false)), .feeRateNotReady)
    }

    func testSendPreflight_zeroAmountIsInvalid() {
        XCTAssertEqual(SendPreflight.evaluate(preflightInput(amountSats: 0, totalDebitSats: 0)), .invalidAmount)
    }

    func testSendPreflight_debitAboveBalanceOrEmptyBalanceBlocks() {
        XCTAssertEqual(
            SendPreflight.evaluate(preflightInput(totalDebitSats: 10_001)),
            .exceedsBalance(availableSats: 10_000)
        )
        XCTAssertEqual(
            SendPreflight.evaluate(preflightInput(totalDebitSats: 0, availableSats: 0)),
            .exceedsBalance(availableSats: 0)
        )
    }

    func testSendPreflight_debitEqualToBalanceProceeds() {
        XCTAssertEqual(SendPreflight.evaluate(preflightInput(totalDebitSats: 10_000)), .proceed)
    }

    func testSendPreflight_onchainWalletSendAllSkipsAmountAndBalanceButNotConnectivity() {
        let empty = preflightInput(amountSats: 0, totalDebitSats: 0, availableSats: 0, sendsAllFromOnchainWallet: true)
        XCTAssertEqual(SendPreflight.evaluate(empty), .proceed)
        let offline = preflightInput(isOnline: false, sendsAllFromOnchainWallet: true)
        XCTAssertEqual(SendPreflight.evaluate(offline), .offline)
        let noFee = preflightInput(isFeeRateReady: false, sendsAllFromOnchainWallet: true)
        XCTAssertEqual(SendPreflight.evaluate(noFee), .feeRateNotReady)
    }

    // MARK: - In-flight guard and the shared send gate

    private func enableTransactionAuth() {
        UserDefaults.standard.set(true, forKey: Constants.transactionAuthEnabledKey)
        addTeardownBlock { UserDefaults.standard.removeObject(forKey: Constants.transactionAuthEnabledKey) }
    }

    /// A 1000 sat on-chain send on the confirm step with a loaded fee rate.
    private func makeOnchainSendModel() -> SendFlowModel {
        let model = SendFlowModel()
        model.inputText = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        model.onInputChanged()
        model.amountUnit = .sats
        model.amountInputText = "1000"
        model.feeRateSatVb = 10
        model.step = .confirm
        return model
    }

    func testExecuteSend_marksSendInFlightBeforeAwaitingAuthentication() async {
        enableTransactionAuth()
        let appState = AppState()
        appState.spendableOnchainSats = 100_000
        let model = makeOnchainSendModel()
        let probe = AuthProbe()
        probe.model = model
        appState.biometricAuth = probe
        let initialToken = model.resetToken

        await model.executeSend(appState: appState)

        XCTAssertEqual(probe.calls, 1)
        XCTAssertEqual(probe.wasSendingDuringAuth, true, "the send must be in flight while authentication is awaited")
        XCTAssertFalse(model.isSending)
        XCTAssertEqual(model.errorMessage, SendFlowModel.authenticationRequiredMessage)
        XCTAssertEqual(model.resetToken, initialToken + 1)
    }

    func testExecuteSend_secondSlideDuringAuthenticationIsIgnored() async {
        enableTransactionAuth()
        let appState = AppState()
        appState.spendableOnchainSats = 100_000
        let model = makeOnchainSendModel()
        let probe = AuthProbe()
        // The second slide arrives while the first send is still waiting on authentication.
        probe.duringAuth = { await model.executeSend(appState: appState) }
        appState.biometricAuth = probe
        let initialToken = model.resetToken

        await model.executeSend(appState: appState)

        XCTAssertEqual(probe.calls, 1, "the second slide must not reach authentication")
        XCTAssertEqual(model.resetToken, initialToken + 1, "only the first send resets the slider")
        XCTAssertFalse(model.isSending)
    }

    func testPerformSend_concurrentSendDispatchesOnce() async {
        enableTransactionAuth()
        let appState = AppState()
        appState.spendableOnchainSats = 100_000
        let model = makeOnchainSendModel()
        let probe = AuthProbe()
        probe.allows = true
        appState.biometricAuth = probe
        var dispatched: [UInt64] = []
        probe.duringAuth = {
            await model.performSend(appState: appState, authReason: "second") { dispatched.append($0) }
        }

        await model.performSend(appState: appState, authReason: "first") { dispatched.append($0) }

        XCTAssertEqual(dispatched, [1_000_000])
        XCTAssertEqual(probe.calls, 1)
        XCTAssertNil(model.errorMessage)
        XCTAssertFalse(model.isSending)
    }

    func testPerformSend_onchainWalletSendAllRefusesOffline() async {
        let appState = AppState()
        appState.isOnline = false
        appState.spendableOnchainSats = 100_000
        let model = SendFlowModel()
        model.destination = .onchain(address: "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq", amountSats: nil)
        model.sendsAllFromOnchainWallet = true
        model.feeRateSatVb = 10
        let initialToken = model.resetToken
        var dispatched = false

        await model.performSend(appState: appState, authReason: "Confirm onchain withdrawal") { _ in dispatched = true }

        XCTAssertFalse(dispatched, "an offline send-all must not reach the node")
        XCTAssertTrue(model.errorMessage?.localizedCaseInsensitiveContains("offline") == true)
        XCTAssertEqual(model.resetToken, initialToken + 1, "the slider resets exactly once")
        XCTAssertFalse(model.isSending)
    }

    func testPerformSend_mapsDispatchErrorsThroughWalletMessages() async {
        let appState = AppState()
        appState.spendableOnchainSats = 100_000
        let model = makeOnchainSendModel()
        let error = NSError(domain: "Send", code: 9, userInfo: [NSLocalizedDescriptionKey: "boom"])

        await model.performSend(appState: appState, authReason: "send") { _ in throw error }

        XCTAssertEqual(model.errorMessage, WalletErrorMessages.operation(error, fallback: "boom"))
        XCTAssertFalse(model.isSending)
    }
}

/// Stands in for biometrics: counts prompts, records whether the send was in flight, runs an
/// optional hook while the prompt is open, then answers with `allows`.
@MainActor
private final class AuthProbe: BiometricAuthenticating {
    var allows = false
    var model: SendFlowModel?
    var duringAuth: (() async -> Void)?
    private(set) var calls = 0
    private(set) var wasSendingDuringAuth: Bool?

    func authenticate(reason _: String, allowPasscodeFallback _: Bool) async throws -> Bool {
        calls += 1
        wasSendingDuringAuth = model?.isSending
        await duringAuth?()
        return allows
    }
}
