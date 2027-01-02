import XCTest
@testable import StableChannels

final class HistoryStatusTests: XCTestCase {
    func testEveryStoredConversionStatusHasItsWord() {
        let expected: [String: HistoryStatus] = [
            "accepted": .completed, "completed": .completed,
            "prepared": .pending, "sent": .pending, "pending": .pending,
            "fee_paid": HistoryStatus(label: "Awaiting result", tone: .waiting),
            "uncertain": HistoryStatus(label: "Result delayed", tone: .waiting),
            "rejected": .failed, "send_failed": .failed, "failed": .failed
        ]
        for (stored, status) in expected {
            XCTAssertEqual(TradeRecord.fixture(status: stored).historyStatus, status, stored)
        }
    }

    func testEveryStoredPaymentStatusReadsAsOneOfThreeWords() {
        XCTAssertEqual(PaymentRecord.fixture(status: "completed").historyStatus, .completed)
        XCTAssertEqual(PaymentRecord.fixture(status: "pending").historyStatus, .pending)
        XCTAssertEqual(PaymentRecord.fixture(status: "failed").historyStatus, .failed)
        XCTAssertEqual(PaymentRecord.fixture(type: "splice_in", status: "expired").historyStatus, .failed)
    }

    func testAnOnchainPaymentCountsItsConfirmations() {
        func status(_ confirmations: UInt32, type: String = "onchain", stored: String = "pending") -> HistoryStatus {
            PaymentRecord.fixture(type: type, status: stored, confirmations: confirmations).historyStatus
        }
        XCTAssertEqual(status(0), HistoryStatus(label: "0/6 confirmed", tone: .waiting))
        XCTAssertEqual(status(2), HistoryStatus(label: "2/6 confirmed", tone: .confirming))
        XCTAssertEqual(status(5), HistoryStatus(label: "5/6 confirmed", tone: .confirming))
        XCTAssertEqual(status(6), HistoryStatus(label: "Confirmed", tone: .done))
        XCTAssertEqual(status(9), HistoryStatus(label: "Confirmed", tone: .done))
        XCTAssertEqual(status(0, type: "splice_in"), HistoryStatus(label: "0/1 confirmed", tone: .waiting))
        XCTAssertEqual(status(1, type: "splice_out"), HistoryStatus(label: "Confirmed", tone: .done))
        XCTAssertEqual(status(0, stored: "failed"), .failed, "A failed payment stops counting")
        XCTAssertEqual(status(3, type: "lightning"), .pending, "Lightning has no confirmations")
    }

    func testProgressCountsUpToWhatTheKindNeeds() {
        func progress(_ type: String, _ stored: String, _ confirmations: UInt32) -> ConfirmationProgress {
            let payment = PaymentRecord.fixture(type: type, status: stored, confirmations: confirmations)
            XCTAssertTrue(payment.shouldShowConfirmationProgress, type)
            return payment.confirmationProgress
        }
        XCTAssertEqual(progress("splice_in", "pending", 0), ConfirmationProgress(raw: 0, display: 0, required: 1))
        XCTAssertEqual(progress("splice_out", "completed", 1), ConfirmationProgress(raw: 1, display: 1, required: 1))
        XCTAssertEqual(progress("onchain", "pending", 3), ConfirmationProgress(raw: 3, display: 3, required: 6))
        XCTAssertEqual(progress("onchain", "completed", 9), ConfirmationProgress(raw: 9, display: 6, required: 6))
        XCTAssertFalse(progress("onchain", "pending", 3).isComplete)
        XCTAssertTrue(progress("splice_out", "completed", 1).isComplete)
    }

    func testAnUnknownStatusShowsAsStored() {
        XCTAssertEqual(PaymentRecord.fixture(status: "new").historyStatus, HistoryStatus(label: "New", tone: .unknown))
        XCTAssertEqual(TradeRecord.fixture(status: "new").historyStatus, HistoryStatus(label: "New", tone: .unknown))
        XCTAssertEqual(PaymentRecord.fixture(status: "").historyStatus, HistoryStatus(label: "", tone: .unknown))
    }

    func testEachToneHasItsOwnColour() {
        XCTAssertEqual(HistoryStatus.completed.tone.color, .green)
        XCTAssertEqual(HistoryStatus.pending.tone.color, .orange)
        XCTAssertEqual(HistoryStatus.Tone.confirming.color, .blue)
        XCTAssertEqual(HistoryStatus.failed.tone.color, .red)
        XCTAssertEqual(HistoryStatus.unknown("new").tone.color, .secondary)
    }

    func testEveryLanguageHasTheStatusWords() throws {
        let keys = [
            "history_status_completed", "history_status_pending", "history_status_failed",
            "history_status_awaiting_result", "history_status_result_delayed",
            "status_confirmed", "status_confirmations_progress"
        ]
        let languages = Bundle.main.localizations.filter { $0 != "Base" }
        XCTAssertEqual(languages.count, 11, "\(languages)")
        for language in languages {
            let path = try XCTUnwrap(Bundle.main.path(forResource: language, ofType: "lproj"), language)
            let bundle = try XCTUnwrap(Bundle(path: path), language)
            for key in keys {
                XCTAssertNotEqual(
                    bundle.localizedString(forKey: key, value: "-", table: nil),
                    "-",
                    "\(language) \(key)"
                )
            }
            let progress = bundle.localizedString(forKey: "status_confirmations_progress", value: "-", table: nil)
            let text = String(format: progress, locale: Locale(identifier: "en"), 2, 6)
            XCTAssertTrue(text.contains("2/6"), "\(language): \(text)")
        }
    }
}
