import CoreFoundation
import Foundation

// This file belongs to BOTH the app and notification extension targets.

/// JSON for messages signed by either side.
enum SignedJSON {
    /// The exact text both sides sign: sorted keys, slashes not escaped. Nil when a value cannot be
    /// held in JSON, such as NaN.
    static func text(_ object: [String: Any]) -> String? {
        (try? data(object)).flatMap { String(data: $0, encoding: .utf8) }
    }

    static func envelope(payload: String, signature: String) throws -> Data {
        try data(["payload": payload, "signature": signature])
    }

    /// Throws instead of trapping on a value JSON cannot hold.
    private static func data(_ object: [String: Any]) throws -> Data {
        guard JSONSerialization.isValidJSONObject(object) else { throw CocoaError(.coderInvalidValue) }
        return try JSONSerialization.data(withJSONObject: object, options: [.sortedKeys, .withoutEscapingSlashes])
    }

    /// A finite number; JSON true and false are not numbers here.
    static func double(_ value: Any?) -> Double? {
        guard let number = value as? NSNumber,
              CFGetTypeID(number) != CFBooleanGetTypeID(),
              number.doubleValue.isFinite else { return nil }
        return number.doubleValue
    }

    /// A whole number; a value written with a decimal point is refused.
    static func integer(_ value: Any?) -> Int64? {
        guard let number = value as? NSNumber,
              CFGetTypeID(number) != CFBooleanGetTypeID(),
              !CFNumberIsFloatType(number) else { return nil }
        return number.int64Value
    }
}
