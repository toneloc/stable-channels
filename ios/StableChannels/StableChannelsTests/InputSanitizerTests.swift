import XCTest
@testable import StableChannels

final class InputSanitizerTests: XCTestCase {
    func testPastedDecimalCommasRespectUnitPrecision() {
        XCTAssertEqual(InputSanitizer.decimal("12,50"), "12.50")
        XCTAssertEqual(InputSanitizer.decimal("1,50"), "1.50")
        XCTAssertEqual(InputSanitizer.decimal("000,05"), "0.05")
        XCTAssertEqual(InputSanitizer.decimal(",5"), "0.5")
        XCTAssertEqual(InputSanitizer.decimal("0,123456789", maxDecimals: 8), "0.12345678")
        XCTAssertEqual(InputSanitizer.decimal("12,50", maxDecimals: 0), "12")
    }

    func testTypingDecimalCommaPreservesFraction() {
        let whole = InputSanitizer.decimal("12,")
        XCTAssertEqual(whole, "12.")
        let tenths = InputSanitizer.decimal(whole + "5")
        XCTAssertEqual(InputSanitizer.decimal(tenths + "0"), "12.50")
        XCTAssertEqual(InputSanitizer.decimal(","), "0.")
    }

    func testGroupedAmountsNeedAnUnambiguousSeparator() {
        XCTAssertEqual(InputSanitizer.decimal("1.234,56"), "1234.56")
        XCTAssertEqual(InputSanitizer.decimal("1,234,567.89"), "1234567.89")
        XCTAssertEqual(InputSanitizer.decimal("1,234"), "")
        XCTAssertEqual(InputSanitizer.decimal("12,50.00"), "")
        XCTAssertEqual(InputSanitizer.decimal("1,2,3"), "")
        XCTAssertEqual(InputSanitizer.decimal("1,234", maxDecimals: 8), "1.234")
        XCTAssertEqual(InputSanitizer.decimal("10,000", maxDecimals: 0), "10000")
        XCTAssertEqual(InputSanitizer.decimal("1,000,000", maxDecimals: 0), "1000000")
        XCTAssertEqual(InputSanitizer.decimal("1,00,000", maxDecimals: 0), "")
    }

    func testCommaAfterTheDotKeepsTheAmount() {
        XCTAssertEqual(InputSanitizer.decimal("12.5,"), "12.5")
        XCTAssertEqual(InputSanitizer.decimal("12.,"), "12.")
    }

    func testDecimalSanitization() {
        XCTAssertEqual(InputSanitizer.decimal(""), "")
        XCTAssertEqual(InputSanitizer.decimal("."), "0.")
        XCTAssertEqual(InputSanitizer.decimal(".5"), "0.5")
        XCTAssertEqual(InputSanitizer.decimal("0"), "0")
        XCTAssertEqual(InputSanitizer.decimal("00"), "0")
        XCTAssertEqual(InputSanitizer.decimal("0000"), "0")
        XCTAssertEqual(InputSanitizer.decimal("00012.34"), "12.34")
        XCTAssertEqual(InputSanitizer.decimal("0.05"), "0.05")
        XCTAssertEqual(InputSanitizer.decimal("00.05"), "0.05")
        XCTAssertEqual(InputSanitizer.decimal("0.000", maxDecimals: 3), "0.000")
        XCTAssertEqual(InputSanitizer.decimal("100."), "100.")
        XCTAssertEqual(InputSanitizer.decimal("12.3.4.5"), "12.34")
        XCTAssertEqual(InputSanitizer.decimal("12abc.34xyz"), "12.34")
        XCTAssertEqual(InputSanitizer.decimal("$1,234.56"), "1234.56")
        XCTAssertEqual(InputSanitizer.decimal("-42.50"), "42.50")
        XCTAssertEqual(InputSanitizer.decimal("  50.25  "), "50.25")
        XCTAssertEqual(InputSanitizer.decimal("abc!@#"), "")
        XCTAssertEqual(InputSanitizer.decimal("12.3456", maxDecimals: 2), "12.34")
        XCTAssertEqual(InputSanitizer.decimal("12.3456", maxDecimals: 3), "12.345")
        XCTAssertEqual(InputSanitizer.decimal("12.3456", maxDecimals: 0), "12")
        XCTAssertEqual(InputSanitizer.decimal("0.123456789", maxDecimals: 8), "0.12345678")
    }
}
