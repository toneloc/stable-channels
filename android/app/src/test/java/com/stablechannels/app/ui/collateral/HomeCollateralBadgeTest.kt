package com.stablechannels.app.ui.collateral

import android.app.Application
import androidx.compose.material3.MaterialTheme
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.test.assert
import androidx.compose.ui.test.assertContentDescriptionEquals
import androidx.compose.ui.test.click
import androidx.compose.ui.test.hasStateDescription
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performTouchInput
import com.stablechannels.app.AppState
import com.stablechannels.app.domain.ChannelSnapshot
import com.stablechannels.app.models.StableChannel
import com.stablechannels.app.models.USD
import com.stablechannels.app.services.PriceService
import com.stablechannels.app.ui.home.balancebar.BalanceBarLabels
import kotlinx.coroutines.flow.MutableStateFlow
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.mockito.Mockito.mock
import org.mockito.Mockito.`when`
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class HomeCollateralBadgeTest {
    @get:Rule val compose = createComposeRule()

    @Test
    fun `the badge in the margin opens Stable Position`() {
        showLabelsWithBadge()

        compose.onNodeWithContentDescription(BADGE).performTouchInput { click() }

        compose.onNodeWithText("Stable Position").assertExists()
        compose.onNodeWithText("$40.00 provider backing for $50.00 stabilized").assertExists()
    }

    @Test
    fun `the badge is read once with its percent and health`() {
        showLabelsWithBadge()

        compose
            .onNodeWithContentDescription(BADGE)
            .assertContentDescriptionEquals(BADGE)
            .assert(hasStateDescription("80 percent, Healthy"))
    }

    private fun showLabelsWithBadge() {
        val channel = StableChannel(userChannelId = "stable", expectedUSD = USD(50.0))
        val stateFlow = MutableStateFlow(channel)
        val price = MutableStateFlow(100_000.0)
        val prices = mock(PriceService::class.java)
        `when`(prices.currentPrice).thenReturn(price)
        val state = mock(AppState::class.java)
        `when`(state.stableChannel).thenReturn(stateFlow)
        `when`(state.priceService).thenReturn(prices)
        `when`(state.channelSnapshots)
            .thenReturn(
                MutableStateFlow(listOf(ChannelSnapshot("stable", true, 60_000_000, 40_000_000)))
            )
        `when`(state.hasAuthoritativeBacking).thenReturn(MutableStateFlow(false))
        `when`(state.lightningBalanceSats).thenReturn(MutableStateFlow(60_000L))

        compose.setContent {
            MaterialTheme {
                BalanceBarLabels(
                    stableUSD = 50.0,
                    nativeUSD = 10.0,
                    nativeSats = 10_000,
                    btcPrice = 100_000.0,
                    showBtcFormat = false,
                    isEmpty = false,
                    stableColor = Color.Green,
                    nativeColor = Color.Yellow,
                    stableSats = 50_000,
                    leadingBadge = { HomeCollateralBadge(state) },
                )
            }
        }
    }

    private companion object {
        const val BADGE = "Provider collateral"
    }
}
