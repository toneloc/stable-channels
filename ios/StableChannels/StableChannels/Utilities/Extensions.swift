import Foundation
import UIKit

// MARK: - Thread-Safe Formatter Cache

enum AppFormatters {
    private static let relativeDate: RelativeDateTimeFormatter = {
        let formatter = RelativeDateTimeFormatter()
        formatter.unitsStyle = .abbreviated
        return formatter
    }()

    private static let shortDate: DateFormatter = {
        let formatter = DateFormatter()
        formatter.dateStyle = .short
        formatter.timeStyle = .short
        return formatter
    }()

    private static let sats = makeSats(.autoupdatingCurrent)
    private static let usd = makeUSD(.autoupdatingCurrent)
    private static let percent = makePercent(.autoupdatingCurrent)
    private static let localeSats = LocaleFormatterCache(make: makeSats)
    private static let localeUSD = LocaleFormatterCache(make: makeUSD)
    private static let localePercent = LocaleFormatterCache(make: makePercent)

    private static func makeSats(_ locale: Locale) -> NumberFormatter {
        let formatter = NumberFormatter()
        formatter.locale = locale
        formatter.numberStyle = .decimal
        return formatter
    }

    private static func makeUSD(_ locale: Locale) -> NumberFormatter {
        let formatter = NumberFormatter()
        formatter.locale = locale
        formatter.numberStyle = .currency
        formatter.currencyCode = "USD"
        formatter.maximumFractionDigits = 2
        return formatter
    }

    private static func makePercent(_ locale: Locale) -> NumberFormatter {
        let formatter = NumberFormatter()
        formatter.locale = locale
        formatter.numberStyle = .decimal
        formatter.minimumFractionDigits = 2
        formatter.maximumFractionDigits = 2
        return formatter
    }

    static func formatRelativeDate(_ date: Date, relativeTo: Date = Date()) -> String {
        relativeDate.localizedString(for: date, relativeTo: relativeTo)
    }

    static func formatShortDate(_ date: Date) -> String {
        shortDate.string(from: date)
    }

    static func formatSats(_ satsValue: UInt64, locale: Locale? = nil) -> String {
        guard let locale else {
            return sats.string(from: NSNumber(value: satsValue)) ?? "0"
        }
        return localeSats.formatter(for: locale).string(from: NSNumber(value: satsValue)) ?? "\(satsValue)"
    }

    static func formatUSD(_ amount: Double, locale: Locale? = nil) -> String {
        let formatter = locale.map(localeUSD.formatter) ?? usd
        return formatter.string(from: NSNumber(value: amount)) ?? "$0.00"
    }

    static func formatPercent(_ value: Double, locale: Locale? = nil) -> String {
        let sign = value >= 0 ? "+" : "-"
        let absVal = abs(value)
        let formatter = locale.map(localePercent.formatter) ?? percent
        let formatted = formatter.string(from: NSNumber(value: absVal)) ?? String(format: "%.2f", absVal)
        return "\(sign)\(formatted)%"
    }
}

/// One formatter per locale, built on first use. Keyed by the whole `Locale`, not its identifier, so
/// locales that differ only in user overrides never share a formatter. NumberFormatter formats
/// thread-safely; the lock guards the map.
private final class LocaleFormatterCache: @unchecked Sendable {
    private let make: (Locale) -> NumberFormatter
    private let lock = NSLock()
    private var formatters: [Locale: NumberFormatter] = [:]

    init(make: @escaping (Locale) -> NumberFormatter) {
        self.make = make
    }

    func formatter(for locale: Locale) -> NumberFormatter {
        lock.withLock {
            if let cached = formatters[locale] { return cached }
            let formatter = make(locale)
            formatters[locale] = formatter
            return formatter
        }
    }
}

// MARK: - Date Formatting

extension Date {
    var relativeString: String {
        AppFormatters.formatRelativeDate(self)
    }

    var shortString: String {
        AppFormatters.formatShortDate(self)
    }
}

// MARK: - Number Formatting

extension UInt64 {
    func satsFormatted(locale: Locale? = nil) -> String {
        let formatted = AppFormatters.formatSats(self, locale: locale)
        return "\(formatted) sats"
    }

    var satsFormatted: String {
        satsFormatted(locale: nil)
    }

    var btcFormatted: String {
        let btc = Double(self) / BitcoinUnits.satsPerBTC
        return String(format: "%.8f BTC", btc)
    }

    /// Format as BTC with spaced digit groups: "0.00 190 079"
    /// Two decimal digits, then groups of three separated by thin spaces.
    /// Integer math, written right to left into one buffer: exact for every value.
    var btcSpacedFormatted: String {
        var whole = self / Constants.satsInBTC
        var fraction = self % Constants.satsInBTC
        var wholeDigits = 1
        var rest = whole
        while rest >= 10 {
            rest /= 10
            wholeDigits += 1
        }
        let length = wholeDigits + 15 // "." + 8 digits + two 3-byte thin spaces
        return String(unsafeUninitializedCapacity: length) { buffer in
            var index = length
            func put(_ byte: UInt8) {
                index -= 1
                buffer[index] = byte
            }
            for position in 0..<8 {
                if position == 3 || position == 6 { put(0x89); put(0x80); put(0xE2) } // U+2009, reversed
                put(UInt8(ascii: "0") + UInt8(fraction % 10))
                fraction /= 10
            }
            put(UInt8(ascii: "."))
            repeat {
                put(UInt8(ascii: "0") + UInt8(whole % 10))
                whole /= 10
            } while index > 0
            return length
        }
    }
}

extension Double {
    func usdFormatted(locale: Locale? = nil) -> String {
        AppFormatters.formatUSD(self, locale: locale)
    }

    var usdFormatted: String {
        usdFormatted(locale: nil)
    }

    /// Format a signed percentage with thousands separators, e.g. "+1,234.56%" or "-2.34%".
    func percentFormatted(locale: Locale? = nil) -> String {
        AppFormatters.formatPercent(self, locale: locale)
    }

    var percentFormatted: String {
        percentFormatted(locale: nil)
    }
}

// MARK: - Hex Encoding

extension Sequence<UInt8> {
    /// Lowercase hex, two digits per byte.
    var hexString: String {
        func digit(_ nibble: UInt8) -> UInt8 {
            nibble < 10 ? UInt8(ascii: "0") + nibble : UInt8(ascii: "a") + nibble - 10
        }
        var utf8: [UInt8] = []
        utf8.reserveCapacity(underestimatedCount * 2)
        for byte in self {
            utf8.append(digit(byte >> 4))
            utf8.append(digit(byte & 0x0F))
        }
        return String(decoding: utf8, as: UTF8.self)
    }
}

extension UIFont {
    static func rounded(ofSize size: CGFloat, weight: UIFont.Weight) -> UIFont {
        let base = UIFont.systemFont(ofSize: size, weight: weight)
        if let descriptor = base.fontDescriptor.withDesign(.rounded) {
            return UIFont(descriptor: descriptor, size: size)
        }
        return base
    }
}

/// The app's JSON coders, configured once. Every encode and decode uses the default settings, so one pair
/// serves them all; they are private, so no caller can change a strategy under another.
enum JSONCoding {
    private static let encoder = JSONEncoder()
    private static let decoder = JSONDecoder()

    static func encode(_ value: some Encodable) throws -> Data {
        try encoder.encode(value)
    }

    static func decode<T: Decodable>(_ type: T.Type, from data: Data) throws -> T {
        try decoder.decode(type, from: data)
    }
}

extension String {
    /// A long id (txid, node id) shortened to its first and last 8 characters, so it fits one row.
    var abbreviatedID: String {
        count > 16 ? prefix(8) + "\u{2026}" + suffix(8) : self
    }
}
