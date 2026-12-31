package com.stablechannels.app.util

import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue

object InputSanitizer {
    private val groupedDotDecimal = Regex("""[1-9][0-9]{0,2}(?:,[0-9]{3})+\.[0-9]+""")
    private val groupedCommaDecimal = Regex("""[1-9][0-9]{0,2}(?:\.[0-9]{3})+,[0-9]+""")
    private val ambiguousThousands = Regex("""[1-9][0-9]{0,2},[0-9]{3}""")

    // Accept a comma as soon as it is typed. For mixed separators require complete groups of
    // three. Reject ambiguous USD pastes like "1,234" instead of guessing the amount.
    private fun decimalSeparator(raw: String, maxDecimals: Int): Char? {
        if (',' !in raw) return '.'
        val number = raw.filter { it.isDigit() || it == ',' || it == '.' }
        if ('.' in number) {
            return when {
                // Ignore a single trailing comma after the decimal point.
                number.indexOf(',') == number.lastIndex -> '.'
                groupedDotDecimal.matches(number) -> '.'
                groupedCommaDecimal.matches(number) -> ','
                else -> null
            }
        }
        if (maxDecimals < 3 && ambiguousThousands.matches(number)) return null
        return if (number.indexOf(',') == number.lastIndexOf(',')) ',' else null
    }

    /**
     * What an amount field shows for [text]: [last] while it still holds that text, so the cursor
     * and selection stay where the user put them, otherwise [text] with the cursor at the end (the
     * text was set from outside, such as Send Max or a clear).
     */
    fun fieldValue(text: String, last: TextFieldValue): TextFieldValue =
        if (last.text == text) last else TextFieldValue(text, TextRange(text.length))

    /**
     * An edit of a decimal amount field, sanitized by [decimal]. When that changes the text, the
     * cursor goes after the sanitized text before it: "." becomes "0.", and a string-valued field
     * would keep the cursor at its old index, so the next digit would land before the dot.
     */
    fun decimalEdit(edit: TextFieldValue, maxDecimals: Int = 2): TextFieldValue {
        val separator = decimalSeparator(edit.text, maxDecimals) ?: return TextFieldValue("")
        val text = decimal(edit.text, maxDecimals, separator)
        if (text == edit.text) return edit
        // A prefix like "1,234" can be ambiguous without the rest of the paste.
        val end = decimal(edit.text.take(edit.selection.end), maxDecimals, separator).length
        return TextFieldValue(text, TextRange(end.coerceIn(0, text.length)))
    }

    /**
     * Normalizes the decimal separator to a dot, trims excess decimals, strips leading zeros,
     * prepends zero to leading dot. "00012.3a." with maxDecimals: 2 -> "12.3", "." -> "0.", ".5" ->
     * "0.5", "" -> "".
     */
    fun decimal(raw: String, maxDecimals: Int = 2): String {
        val separator = decimalSeparator(raw, maxDecimals) ?: return ""
        return decimal(raw, maxDecimals, separator)
    }

    private fun decimal(raw: String, maxDecimals: Int, separator: Char): String {
        var start = 0
        while (start < raw.length && raw[start] == '0' && (raw.length - start) > 1) {
            if (raw[start + 1] == separator) {
                break
            }
            start++
        }

        val sb = StringBuilder(raw.length - start + 2)
        var seenDot = false
        var decimals = 0

        for (i in start until raw.length) {
            val ch = raw[i]
            if (ch.isDigit()) {
                if (seenDot) {
                    decimals++
                    if (decimals > maxDecimals) {
                        continue
                    }
                }
                sb.append(ch)
            } else if (ch == separator && !seenDot) {
                seenDot = true
                if (maxDecimals > 0) {
                    sb.append('.')
                }
            }
        }

        if (sb.isEmpty()) {
            return ""
        }
        if (sb.startsWith(".")) {
            return "0$sb"
        }
        return sb.toString()
    }
}
