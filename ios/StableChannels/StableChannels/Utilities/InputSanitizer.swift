enum InputSanitizer {
    /// Accept a comma as soon as it is typed. For mixed separators require complete groups of three.
    /// Reject ambiguous USD pastes like "1,234" instead of guessing between dollars and cents.
    private static func decimalSeparator(_ raw: String, maxDecimals: Int) -> Character? {
        guard raw.contains(",") else { return "." }
        let number = raw.filter { $0.isNumber || $0 == "," || $0 == "." }
        if number.contains(".") {
            // Ignore a single trailing comma after the decimal point.
            if number.firstIndex(of: ",") == number.index(before: number.endIndex) { return "." }
            if number.wholeMatch(of: #/[1-9][0-9]{0,2}(?:,[0-9]{3})+\.[0-9]+/#) != nil { return "." }
            if number.wholeMatch(of: #/[1-9][0-9]{0,2}(?:\.[0-9]{3})+,[0-9]+/#) != nil { return "," }
            return nil
        }
        // Sats have no decimals, so commas between groups of three are thousands separators.
        if maxDecimals == 0 && number.wholeMatch(of: #/[1-9][0-9]{0,2}(?:,[0-9]{3})+/#) != nil { return "." }
        if maxDecimals < 3 && number.wholeMatch(of: #/[1-9][0-9]{0,2},[0-9]{3}/#) != nil { return nil }
        return number.firstIndex(of: ",") == number.lastIndex(of: ",") ? "," : nil
    }

    /// Normalizes the decimal separator to a dot, trims excess decimals and strips leading zeros.
    /// `"00012.3a."` with `maxDecimals: 2` -> `"12.3"`, `"."` -> `"0."`, `".5"` -> `"0.5"`, `""` -> `""`.
    static func decimal(_ raw: String, maxDecimals: Int = 2) -> String {
        guard let separator = decimalSeparator(raw, maxDecimals: maxDecimals) else { return "" }
        var slice = raw[...]
        while slice.first == "0", let next = slice.dropFirst().first, next != separator {
            slice = slice.dropFirst()
        }

        var result = String()
        result.reserveCapacity(slice.count + 2)
        var seenDot = false
        var decimals = 0

        for ch in slice {
            if ch.isNumber {
                if seenDot {
                    decimals += 1
                    if decimals > maxDecimals {
                        continue
                    }
                }
                result.append(ch)
            } else if ch == separator && !seenDot {
                seenDot = true
                if maxDecimals > 0 {
                    result.append(".")
                }
            }
        }

        if result.isEmpty {
            return ""
        }
        if result.hasPrefix(".") {
            return "0" + result
        }
        return result
    }
}
