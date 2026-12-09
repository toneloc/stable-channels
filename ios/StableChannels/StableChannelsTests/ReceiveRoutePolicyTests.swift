import Foundation
@testable import StableChannels
import XCTest

final class ReceiveRoutePolicyTests: XCTestCase {
    func testNoChannelReceivesThroughAJitChannel() {
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .none, amountSats: 5_000, receivableSats: 5_000),
            .jitChannel
        )
    }

    func testReadyChannelReceivesOnIt() {
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .readyUnconfirmed, amountSats: 5_000, receivableSats: 5_000),
            .existingChannel
        )
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .readyConfirmed, amountSats: 5_000, receivableSats: 5_000),
            .existingChannel
        )
    }

    /// A JIT invoice paid while the account opens would open a second channel.
    func testAnOpeningAccountRefusesLightningReceives() {
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .opening, amountSats: 5_000, receivableSats: 5_000),
            .unavailable(.accountOpening)
        )
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .opening, amountSats: nil, receivableSats: 0),
            .unavailable(.accountOpening)
        )
    }

    /// A closing account is not said to be opening, and offers no invoice either.
    func testAClosingAccountRefusesLightningReceivesAsClosing() {
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .closing, amountSats: 5_000, receivableSats: 5_000),
            .unavailable(.accountClosing)
        )
        XCTAssertEqual(
            ReceiveRoutePolicy.message(.accountClosing, price: 100_000),
            "Your account is being closed. You can't receive over Lightning while it closes."
        )
    }

    func testReceiveAboveTheLspSideIsRefusedWithTheCap() {
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .readyConfirmed, amountSats: 5_000, receivableSats: 4_999),
            .unavailable(.aboveLspBalance(maxSats: 4_999))
        )
    }

    func testReceiveWithinTheLspSideUsesTheChannel() {
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .readyConfirmed, amountSats: 5_000, receivableSats: 5_000),
            .existingChannel
        )
    }

    func testVariableInvoiceNeedsAFundedLspSide() {
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .readyConfirmed, amountSats: nil, receivableSats: 0),
            .unavailable(.lspSideUnfunded)
        )
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .readyConfirmed, amountSats: nil, receivableSats: 1),
            .existingChannel
        )
    }

    func testJitRoutesIgnoreTheLspSide() {
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .none, amountSats: 5_000, receivableSats: 0),
            .jitChannel
        )
    }

    func testTheReceiveLimitIsQuotedInUsdRoundedDown() {
        // 58,987 sats at $100k is $58.987: the quoted amount must be one that fits.
        XCTAssertEqual(
            ReceiveRoutePolicy.message(.aboveLspBalance(maxSats: 58_987), price: 100_000),
            "You can receive up to \(58.98.usdFormatted) over Lightning right now."
        )
    }

    func testUnavailableMessages() {
        XCTAssertEqual(
            ReceiveRoutePolicy.message(.aboveLspBalance(maxSats: 4_999), price: 0),
            "You can receive up to \(UInt64(4_999).satsFormatted) right now."
        )
        XCTAssertEqual(
            ReceiveRoutePolicy.message(.lspSideUnfunded, price: 100_000),
            "Receiving over Lightning turns on once Stable Channels adds its side of your account."
        )
        XCTAssertEqual(
            ReceiveRoutePolicy.message(.accountOpening, price: 100_000),
            "Your account is being opened. Receiving over Lightning turns on once Stable Channels adds its side."
        )
    }
}
