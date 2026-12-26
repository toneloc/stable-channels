import CryptoKit
import XCTest
@testable import StableChannels

final class ExtensionsFormattingTests: XCTestCase {
    func testSatsFormatted() {
        let cases: [UInt64] = [0, 1, 999, 1_000, 1_234_567, 100_000_000, 2_100_000_000_000_000]
        for val in cases {
            let expectedNumber = NumberFormatter.localizedString(from: NSNumber(value: val), number: .decimal)
            XCTAssertEqual(val.satsFormatted, "\(expectedNumber) sats")
        }
    }

    func testSatsFormattedExplicitLocale() {
        let usLocale = Locale(identifier: "en_US")
        let usCases: [(UInt64, String)] = [
            (0, "0 sats"),
            (1, "1 sats"),
            (999, "999 sats"),
            (1_000, "1,000 sats"),
            (1_234_567, "1,234,567 sats"),
            (100_000_000, "100,000,000 sats"),
            (2_100_000_000_000_000, "2,100,000,000,000,000 sats")
        ]
        for (val, expected) in usCases {
            XCTAssertEqual(val.satsFormatted(locale: usLocale), expected)
        }

        let inLocale = Locale(identifier: "en_IN")
        XCTAssertEqual((1_234_567 as UInt64).satsFormatted(locale: inLocale), "12,34,567 sats")
        XCTAssertEqual((100_000_000 as UInt64).satsFormatted(locale: inLocale), "10,00,00,000 sats")
        XCTAssertEqual(
            (2_100_000_000_000_000 as UInt64).satsFormatted(locale: inLocale),
            "2,10,00,00,00,00,00,000 sats"
        )
    }

    func testBitcoinFormattedUsesSpacedBTC() {
        XCTAssertEqual(Bitcoin(sats: 123_456_789).formatted, "1.23\u{2009}456\u{2009}789 BTC")
        XCTAssertEqual(Bitcoin(sats: 0).formatted, "0.00\u{2009}000\u{2009}000 BTC")
        XCTAssertEqual(Bitcoin.fromBTC(0.00190079).formatted, "0.00\u{2009}190\u{2009}079 BTC")
    }

    func testLNURLAmountErrorsUseBTC() {
        let bounds = LNURLError.amountOutOfBounds(minSats: 1_000, maxSats: 123_456_789)
        XCTAssertEqual(
            bounds.errorDescription,
            "Amount must be between 0.00\u{2009}001\u{2009}000 and 1.23\u{2009}456\u{2009}789 BTC."
        )
    }

    func testUSDFormatted() {
        let cases: [Double] = [0.0, 0.05, 10.5, 1234.56, 1_000_000.0]
        let currencyFormatter = NumberFormatter()
        currencyFormatter.locale = .autoupdatingCurrent
        currencyFormatter.numberStyle = .currency
        currencyFormatter.currencyCode = "USD"
        currencyFormatter.maximumFractionDigits = 2

        for val in cases {
            let expected = currencyFormatter.string(from: NSNumber(value: val)) ?? "$0.00"
            XCTAssertEqual(val.usdFormatted, expected)
        }
    }

    func testUSDFormattedExplicitLocale() {
        let usLocale = Locale(identifier: "en_US")
        let usCases: [(Double, String)] = [
            (0.0, "$0.00"),
            (0.05, "$0.05"),
            (10.5, "$10.50"),
            (1234.56, "$1,234.56"),
            (1_000_000.0, "$1,000,000.00")
        ]
        for (val, expected) in usCases {
            XCTAssertEqual(val.usdFormatted(locale: usLocale), expected)
        }

        let inLocale = Locale(identifier: "en_IN")
        let inFormatter = NumberFormatter()
        inFormatter.locale = inLocale
        inFormatter.numberStyle = .currency
        inFormatter.currencyCode = "USD"
        inFormatter.maximumFractionDigits = 2
        let expectedIN = inFormatter.string(from: NSNumber(value: 1_000_000.0)) ?? "$10,00,000.00"
        XCTAssertEqual(1_000_000.0.usdFormatted(locale: inLocale), expectedIN)
        XCTAssertTrue(1_000_000.0.usdFormatted(locale: inLocale).contains("10,00,000.00"))
    }

    func testPercentFormattedExplicitLocale() {
        let usLocale = Locale(identifier: "en_US")
        XCTAssertEqual(0.0.percentFormatted(locale: usLocale), "+0.00%")
        XCTAssertEqual(12.34.percentFormatted(locale: usLocale), "+12.34%")
        XCTAssertEqual((-2.5).percentFormatted(locale: usLocale), "-2.50%")
        XCTAssertEqual(1234.56.percentFormatted(locale: usLocale), "+1,234.56%")

        let inLocale = Locale(identifier: "en_IN")
        XCTAssertEqual(1234567.89.percentFormatted(locale: inLocale), "+12,34,567.89%")
    }

    func testBtcSpacedFormatted() {
        let sats: UInt64 = 19_0079
        XCTAssertEqual(sats.btcSpacedFormatted, "0.00\u{2009}190\u{2009}079")
        XCTAssertEqual((0 as UInt64).btcSpacedFormatted, "0.00\u{2009}000\u{2009}000")
        XCTAssertEqual((1 as UInt64).btcSpacedFormatted, "0.00\u{2009}000\u{2009}001")
        XCTAssertEqual((10 as UInt64).btcSpacedFormatted, "0.00\u{2009}000\u{2009}010")
        XCTAssertEqual((100 as UInt64).btcSpacedFormatted, "0.00\u{2009}000\u{2009}100")
        XCTAssertEqual((1_000 as UInt64).btcSpacedFormatted, "0.00\u{2009}001\u{2009}000")
        XCTAssertEqual((100_000_000 as UInt64).btcSpacedFormatted, "1.00\u{2009}000\u{2009}000")
        XCTAssertEqual((123_456_789 as UInt64).btcSpacedFormatted, "1.23\u{2009}456\u{2009}789")
        XCTAssertEqual((2_100_000_000_000_000 as UInt64).btcSpacedFormatted, "21000000.00\u{2009}000\u{2009}000")
    }

    func testBtcSpacedFormattedIsExactBeyondDoublePrecision() {
        XCTAssertEqual((99_999_999 as UInt64).btcSpacedFormatted, "0.99\u{2009}999\u{2009}999")
        XCTAssertEqual(UInt64.max.btcSpacedFormatted, "184467440737.09\u{2009}551\u{2009}615")
        XCTAssertEqual((UInt64.max - 1).btcSpacedFormatted, "184467440737.09\u{2009}551\u{2009}614")
    }

    func testBtcSpacedFormattedMatchesLegacyDoubleFormatter() {
        // Under 2^25 BTC a Double holds sats / 1e8 within half a satoshi, so the legacy output is exact there.
        let values: [UInt64] = [0, 1, 99_999_999, 100_000_000, 2_100_000_000_000_000, 3_355_443_199_999_999]
            + (0..<50_000).map { _ in UInt64.random(in: 0...3_355_443_199_999_999) }
            + (0..<50_000).map { _ in UInt64.random(in: 0...1_000_000_000) }
        var legacy: [String] = []
        var current: [String] = []
        let legacyTime = ContinuousClock().measure { legacy = values.map(legacyBtcSpaced) }
        let currentTime = ContinuousClock().measure { current = values.map(\.btcSpacedFormatted) }
        print("BENCH btcSpacedFormatted \(values.count) calls: legacy \(legacyTime), integer \(currentTime)")
        XCTAssertNil(zip(values, zip(current, legacy)).first { $1.0 != $1.1 })
    }

    /// The Double-based formatter `btcSpacedFormatted` replaced, kept only as the oracle.
    private func legacyBtcSpaced(_ sats: UInt64) -> String {
        let raw = String(format: "%.8f", Double(sats) / BitcoinUnits.satsPerBTC)
        guard let dotIndex = raw.firstIndex(of: ".") else { return raw }
        let whole = raw[raw.startIndex..<dotIndex]
        let decimals = raw[raw.index(after: dotIndex)...]
        let d0 = decimals.startIndex
        let d2 = decimals.index(d0, offsetBy: 2)
        let d5 = decimals.index(d0, offsetBy: 5)
        return "\(whole).\(decimals[d0..<d2])\u{2009}\(decimals[d2..<d5])\u{2009}\(decimals[d5...])"
    }

    func testHexStringMatchesFormatPerByte() {
        let allBytes = Data(0...255)
        let digest = SHA256.hash(data: allBytes)
        XCTAssertEqual(Data().hexString, "")
        XCTAssertEqual(allBytes.hexString, allBytes.map { String(format: "%02x", $0) }.joined())
        XCTAssertEqual(digest.hexString, digest.map { String(format: "%02x", $0) }.joined())
        XCTAssertEqual(allBytes.reversed().hexString, allBytes.reversed().map { String(format: "%02x", $0) }.joined())

        let digests = (0..<10_000).map { SHA256.hash(data: withUnsafeBytes(of: $0) { Data($0) }) }
        var formatted: [String] = []
        var current: [String] = []
        let formatTime = ContinuousClock().measure {
            formatted = digests.map { $0.map { String(format: "%02x", $0) }.joined() }
        }
        let currentTime = ContinuousClock().measure { current = digests.map(\.hexString) }
        print("BENCH hex 10000 SHA-256 digests: String(format:) \(formatTime), hexString \(currentTime)")
        XCTAssertEqual(current, formatted)
    }

    func testDateFormatting() {
        let now = Date()
        XCTAssertFalse(now.relativeString.isEmpty)
        XCTAssertFalse(now.shortString.isEmpty)
    }

    func testAppFormattersDirect() {
        let usLocale = Locale(identifier: "en_US")
        XCTAssertEqual(AppFormatters.formatSats(50_000, locale: usLocale), "50,000")
        XCTAssertEqual(AppFormatters.formatUSD(50.5, locale: usLocale), "$50.50")
        let expectedSats = NumberFormatter.localizedString(from: 50_000, number: .decimal)
        XCTAssertEqual(AppFormatters.formatSats(50_000), expectedSats)
        XCTAssertFalse(AppFormatters.formatShortDate(Date()).isEmpty)
    }

    func testLocaleFormattersMatchFreshFormatters() {
        let locales = ["en_US", "en_IN", "de_DE", "fr_CH", "ar_EG", "ja_JP"].map(Locale.init(identifier:))
        let values = [0, 0.004, 1.5, 1234.567, 9_876_543.21]
        var cached: [String] = []
        var fresh: [String] = []
        let cachedTime = ContinuousClock().measure {
            for _ in 0..<500 {
                cached = locales.flatMap { locale in values.map { AppFormatters.formatUSD($0, locale: locale) } }
            }
        }
        let freshTime = ContinuousClock().measure {
            for _ in 0..<500 {
                fresh = locales.flatMap { locale in values.map { freshUSD($0, locale: locale) } }
            }
        }
        print("BENCH formatUSD(locale:) 15000 calls: fresh formatter \(freshTime), cached \(cachedTime)")
        XCTAssertEqual(cached, fresh)
        for locale in locales {
            XCTAssertEqual(AppFormatters.formatSats(1_234_567, locale: locale), freshSats(1_234_567, locale: locale))
            XCTAssertEqual(
                AppFormatters.formatPercent(-1234.5, locale: locale),
                "-\(freshPercent(1234.5, locale: locale))%"
            )
        }
    }

    func testLocaleFormattersAreSafeAcrossThreads() {
        let locales = ["en_US", "en_IN", "de_DE"].map(Locale.init(identifier:))
        DispatchQueue.concurrentPerform(iterations: 3_000) { index in
            let locale = locales[index % locales.count]
            XCTAssertEqual(
                AppFormatters.formatSats(UInt64(index), locale: locale),
                freshSats(UInt64(index), locale: locale)
            )
        }
    }

    private func freshSats(_ value: UInt64, locale: Locale) -> String {
        let formatter = NumberFormatter()
        formatter.locale = locale
        formatter.numberStyle = .decimal
        return formatter.string(from: NSNumber(value: value)) ?? ""
    }

    private func freshUSD(_ value: Double, locale: Locale) -> String {
        let formatter = NumberFormatter()
        formatter.locale = locale
        formatter.numberStyle = .currency
        formatter.currencyCode = "USD"
        formatter.maximumFractionDigits = 2
        return formatter.string(from: NSNumber(value: value)) ?? ""
    }

    private func freshPercent(_ value: Double, locale: Locale) -> String {
        let formatter = NumberFormatter()
        formatter.locale = locale
        formatter.numberStyle = .decimal
        formatter.minimumFractionDigits = 2
        formatter.maximumFractionDigits = 2
        return formatter.string(from: NSNumber(value: value)) ?? ""
    }

    func testCachedDateFormattersRefreshTimezone() throws {
        let originalDefault = NSTimeZone.default
        defer { NSTimeZone.default = originalDefault }

        // Initialize cached formatters in UTC
        let utc = try XCTUnwrap(TimeZone(identifier: "UTC"))
        NSTimeZone.default = utc
        let epochZero = Date(timeIntervalSince1970: 0)
        let utcShort = epochZero.shortString

        // Switch default timezone to America/Los_Angeles (UTC-8)
        let la = try XCTUnwrap(TimeZone(identifier: "America/Los_Angeles"))
        NSTimeZone.default = la
        let laShort = epochZero.shortString

        XCTAssertNotEqual(utcShort, laShort)
    }

    /// The shared coders round-trip a value the same way fresh default coders do.
    func testSharedJSONCodersMatchFreshDefaultCoders() throws {
        struct Sample: Codable, Equatable { let name: String; let sats: UInt64; let at: Date; let note: String? }
        let value = Sample(name: "a", sats: 21, at: Date(timeIntervalSince1970: 1_700_000_000), note: nil)
        let data = try JSONCoding.encode(value)
        // Key order in JSON output is not fixed, so compare what each side decodes to, not the bytes.
        XCTAssertEqual(try JSONDecoder().decode(Sample.self, from: data), value)
        XCTAssertEqual(try JSONCoding.decode(Sample.self, from: JSONEncoder().encode(value)), value)
        XCTAssertEqual(try JSONCoding.decode(Sample.self, from: data), value)
    }

    func testAbbreviatedIDKeepsFirstAndLastEightOfLongIDs() {
        XCTAssertEqual("0123456789abcdef0123".abbreviatedID, "01234567\u{2026}cdef0123")
        // 16 characters or fewer already fit, so they stay whole.
        XCTAssertEqual("0123456789abcdef".abbreviatedID, "0123456789abcdef")
        XCTAssertEqual("".abbreviatedID, "")
    }
}
