package com.stablechannels.app.util

import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue
import org.junit.Assert.assertEquals
import org.junit.Test

class InputSanitizerTest {

    @Test
    fun `decimal sanitization cases`() {
        assertEquals("", InputSanitizer.decimal(""))
        assertEquals("0.", InputSanitizer.decimal("."))
        assertEquals("0.5", InputSanitizer.decimal(".5"))
        assertEquals("0", InputSanitizer.decimal("0"))
        assertEquals("0", InputSanitizer.decimal("00"))
        assertEquals("0", InputSanitizer.decimal("0000"))
        assertEquals("12.34", InputSanitizer.decimal("00012.34"))
        assertEquals("0.05", InputSanitizer.decimal("0.05"))
        assertEquals("0.05", InputSanitizer.decimal("00.05"))
        assertEquals("0.000", InputSanitizer.decimal("0.000", maxDecimals = 3))
        assertEquals("100.", InputSanitizer.decimal("100."))
        assertEquals("12.34", InputSanitizer.decimal("12.3.4.5"))
        assertEquals("12.34", InputSanitizer.decimal("12abc.34xyz"))
        assertEquals("1234.56", InputSanitizer.decimal("$1,234.56"))
        assertEquals("42.50", InputSanitizer.decimal("-42.50"))
        assertEquals("50.25", InputSanitizer.decimal("  50.25  "))
        assertEquals("", InputSanitizer.decimal("abc!@#"))
        assertEquals("12.34", InputSanitizer.decimal("12.3456", maxDecimals = 2))
        assertEquals("12.345", InputSanitizer.decimal("12.3456", maxDecimals = 3))
        assertEquals("12", InputSanitizer.decimal("12.3456", maxDecimals = 0))
        assertEquals("0.12345678", InputSanitizer.decimal("0.123456789", maxDecimals = 8))
    }

    @Test
    fun `pasted decimal commas respect the unit precision`() {
        assertEquals("12.50", InputSanitizer.decimal("12,50"))
        assertEquals("1.50", InputSanitizer.decimal("1,50"))
        assertEquals("0.05", InputSanitizer.decimal("000,05"))
        assertEquals("0.5", InputSanitizer.decimal(",5"))
        assertEquals("0.12345678", InputSanitizer.decimal("0,123456789", maxDecimals = 8))
        assertEquals("12", InputSanitizer.decimal("12,50", maxDecimals = 0))
    }

    @Test
    fun `grouped amounts need an unambiguous separator`() {
        assertEquals("1234.56", InputSanitizer.decimal("1.234,56"))
        assertEquals("1234567.89", InputSanitizer.decimal("1,234,567.89"))
        assertEquals("", InputSanitizer.decimal("1,234"))
        assertEquals("", InputSanitizer.decimal("12,50.00"))
        assertEquals("", InputSanitizer.decimal("1,2,3"))
        assertEquals("1.234", InputSanitizer.decimal("1,234", maxDecimals = 8))
    }

    /** Types [ch] at the cursor of [field], as the keyboard does. */
    private fun type(field: TextFieldValue, ch: String): TextFieldValue {
        val at = field.selection.end
        val text = field.text.substring(0, at) + ch + field.text.substring(at)
        return InputSanitizer.decimalEdit(TextFieldValue(text, TextRange(at + ch.length)))
    }

    @Test
    fun `typing a comma keeps the cursor after the decimal point`() {
        val comma = type(TextFieldValue("12", TextRange(2)), ",")
        assertEquals("12.", comma.text)
        assertEquals(TextRange(3), comma.selection)
        assertEquals("12.50", type(type(comma, "5"), "0").text)
        val leading = type(TextFieldValue(""), ",")
        assertEquals(TextRange(2), leading.selection)
        assertEquals("0.5", type(leading, "5").text)
        val grouped = InputSanitizer.decimalEdit(TextFieldValue("1,234.56", TextRange(5)))
        assertEquals("1234.56", grouped.text)
        assertEquals(TextRange(4), grouped.selection)
        val stray = type(TextFieldValue("12.5", TextRange(4)), ",")
        assertEquals("12.5", stray.text)
        assertEquals(TextRange(4), stray.selection)
        assertEquals("12.", type(comma, ",").text)
    }

    @Test
    fun `typing dot then five gives 0 point 5`() {
        val afterDot = type(TextFieldValue(""), ".")
        assertEquals("0.", afterDot.text)
        assertEquals(TextRange(2), afterDot.selection)
        assertEquals("0.5", type(afterDot, "5").text)
    }

    @Test
    fun `an edit the sanitizer keeps leaves the cursor and selection alone`() {
        val edit = TextFieldValue("12.5", TextRange(0, 4))
        assertEquals(edit, InputSanitizer.decimalEdit(edit))
        val midCursor = TextFieldValue("125", TextRange(1))
        assertEquals("1.25", type(midCursor, ".").text)
        assertEquals(TextRange(2), type(midCursor, ".").selection)
    }

    @Test
    fun `a shortened edit keeps the cursor inside the text`() {
        val third = type(TextFieldValue("1.23", TextRange(4)), "4")
        assertEquals("1.23", third.text)
        assertEquals(TextRange(4), third.selection)
        assertEquals("5", type(TextFieldValue("0", TextRange(1)), "5").text)
    }

    @Test
    fun `a digit typed before the last decimal keeps the cursor after it`() {
        // "1.2|3" + "9" is "1.293", trimmed to "1.29": the dropped digit was after the cursor.
        val typed = type(TextFieldValue("1.23", TextRange(3)), "9")
        assertEquals("1.29", typed.text)
        assertEquals(TextRange(4), typed.selection)
    }

    @Test
    fun `field value keeps the last field while it holds the text`() {
        val last = TextFieldValue("6.45", TextRange(1))
        assertEquals(last, InputSanitizer.fieldValue("6.45", last))
        // Set from outside (Send Max, a clear): cursor at the end.
        assertEquals(TextRange(4), InputSanitizer.fieldValue("7.00", last).selection)
        assertEquals(TextFieldValue(""), InputSanitizer.fieldValue("", last))
    }
}
