package com.stablechannels.app.ui.theme

import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color

/** The iOS system colors, in their light and dark shades. */
internal object SystemColors {
    val green: Color
        @Composable get() = if (LocalDarkTheme.current) Color(0xFF30D158) else Color(0xFF34C759)

    val yellow: Color
        @Composable get() = if (LocalDarkTheme.current) Color(0xFFFFD60A) else Color(0xFFFFCC00)

    val orange: Color
        @Composable get() = if (LocalDarkTheme.current) Color(0xFFFF9F0A) else Color(0xFFFF9500)

    val red: Color
        @Composable get() = if (LocalDarkTheme.current) Color(0xFFFF453A) else Color(0xFFFF3B30)
}
