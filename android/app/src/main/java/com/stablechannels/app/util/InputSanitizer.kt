package com.stablechannels.app.util

import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue

object InputSanitizer {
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
        val text = decimal(edit.text, maxDecimals)
        if (text == edit.text) return edit
        val end = decimal(edit.text.take(edit.selection.end), maxDecimals).length
        return TextFieldValue(text, TextRange(end.coerceIn(0, text.length)))
    }

    /**
     * Keeps digits + at most one dot, trims excess decimals, strips leading zeros, prepends zero to
     * leading dot. "00012.3a." with maxDecimals: 2 -> "12.3", "." -> "0.", ".5" -> "0.5", "" -> "".
     */
    fun decimal(raw: String, maxDecimals: Int = 2): String {
        var start = 0
        while (start < raw.length && raw[start] == '0' && (raw.length - start) > 1) {
            if (start + 1 < raw.length && raw[start + 1] == '.') {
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
            } else if (ch == '.' && !seenDot) {
                seenDot = true
                if (maxDecimals > 0) {
                    sb.append(ch)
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
