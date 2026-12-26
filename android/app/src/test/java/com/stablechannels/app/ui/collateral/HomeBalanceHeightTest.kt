package com.stablechannels.app.ui.collateral

import android.app.Application
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.test.junit4.createComposeRule
import com.stablechannels.app.ui.home.HomeBalanceSection
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class HomeBalanceHeightTest {
    @get:Rule val compose = createComposeRule()

    @Test
    fun `switching USD and BTC keeps the header height`() {
        var showBTC by mutableStateOf(false)
        var height = 0
        compose.setContent {
            MaterialTheme {
                HomeBalanceSection(
                    totalSats = 215_237,
                    totalUSD = 215.237,
                    btcPrice = 100_000.0,
                    showBTC = showBTC,
                    isFlashing = false,
                    onToggleShowBTC = {},
                    modifier = Modifier.onSizeChanged { height = it.height },
                )
            }
        }
        val usd = compose.runOnIdle { height }
        compose.runOnIdle { showBTC = true }
        val btc = compose.runOnIdle { height }

        assertTrue(usd > 0)
        assertEquals(usd, btc)
    }
}
