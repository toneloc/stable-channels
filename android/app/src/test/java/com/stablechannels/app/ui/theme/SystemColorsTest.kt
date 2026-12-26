package com.stablechannels.app.ui.theme

import android.app.Application
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.test.junit4.createComposeRule
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class SystemColorsTest {
    @get:Rule val compose = createComposeRule()

    @Test
    fun `each color has its own light and dark shade`() {
        val shades = mutableMapOf<Boolean, List<Color>>()
        compose.setContent {
            for (dark in listOf(false, true)) {
                CompositionLocalProvider(LocalDarkTheme provides dark) {
                    shades[dark] =
                        listOf(
                            SystemColors.green,
                            SystemColors.yellow,
                            SystemColors.orange,
                            SystemColors.red,
                        )
                }
            }
        }
        compose.waitForIdle()

        assertEquals(
            listOf(Color(0xFF34C759), Color(0xFFFFCC00), Color(0xFFFF9500), Color(0xFFFF3B30)),
            shades[false],
        )
        assertEquals(
            listOf(Color(0xFF30D158), Color(0xFFFFD60A), Color(0xFFFF9F0A), Color(0xFFFF453A)),
            shades[true],
        )
    }
}
