import Foundation
@testable import StableChannels
import XCTest

final class ReceiveRoutePolicyTests: XCTestCase {
    func testNoChannelReceivesThroughAJitChannel() {
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .none, amountSats: 5_000, lspSpendableSats: 5_000),
            .jitChannel
        )
    }

    func testReadyChannelReceivesOnIt() {
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .readyUnconfirmed, amountSats: 5_000, lspSpendableSats: 5_000),
            .existingChannel
        )
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .readyConfirmed, amountSats: 5_000, lspSpendableSats: 5_000),
            .existingChannel
        )
    }

    func testOpeningChannelStillUsesJitToday() {
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .opening, amountSats: 5_000, lspSpendableSats: 5_000),
            .jitChannel
        )
    }

    func testReceiveAboveTheLspSideIsRefusedWithTheCap() {
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .readyConfirmed, amountSats: 5_000, lspSpendableSats: 4_999),
            .unavailable(.aboveLspBalance(maxSats: 4_999))
        )
    }

    func testReceiveWithinTheLspSideUsesTheChannel() {
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .readyConfirmed, amountSats: 5_000, lspSpendableSats: 5_000),
            .existingChannel
        )
    }

    func testVariableInvoiceNeedsAFundedLspSide() {
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .readyConfirmed, amountSats: nil, lspSpendableSats: 0),
            .unavailable(.lspSideUnfunded)
        )
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .readyConfirmed, amountSats: nil, lspSpendableSats: 1),
            .existingChannel
        )
    }

    func testJitRoutesIgnoreTheLspSide() {
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .none, amountSats: 5_000, lspSpendableSats: 0),
            .jitChannel
        )
        XCTAssertEqual(
            ReceiveRoutePolicy.route(presence: .opening, amountSats: 5_000, lspSpendableSats: 0),
            .jitChannel
        )
    }

    func testUnavailableMessages() {
        XCTAssertEqual(
            ReceiveRoutePolicy.message(.aboveLspBalance(maxSats: 4_999)),
            "You can receive up to \(UInt64(4_999).satsFormatted) right now."
        )
        XCTAssertEqual(
            ReceiveRoutePolicy.message(.lspSideUnfunded),
            "Receiving over Lightning turns on once Stable Channels adds its side of your account."
        )
    }
}
