package com.stablechannels.app.ui.settings

import android.app.Application
import androidx.compose.material3.MaterialTheme
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithText
import com.stablechannels.app.AppState
import com.stablechannels.app.models.StableChannel
import com.stablechannels.app.models.USD
import com.stablechannels.app.services.PriceService
import com.stablechannels.app.util.btcSpacedFormatted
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
class StablePositionViewTest {
    @get:Rule val compose = createComposeRule()

    @Test
    fun `displayed backing never exceeds the claimable Lightning balance`() {
        val channel = StableChannel(expectedUSD = USD(50.0), backingSats = 50_000L)
        val lightning = MutableStateFlow(40_000L)
        val prices = PriceService().apply { seedPrice(100_000.0) }
        val state = mock(AppState::class.java)
        `when`(state.priceService).thenReturn(prices)
        `when`(state.stableChannel).thenReturn(MutableStateFlow(channel))
        `when`(state.hasAuthoritativeBacking).thenReturn(MutableStateFlow(true))
        `when`(state.lightningBalanceSats).thenReturn(lightning)
        `when`(state.channelSnapshots).thenReturn(MutableStateFlow(emptyList()))

        compose.setContent { MaterialTheme { StablePositionView(state) } }
        compose.onNodeWithText("\u00B7 ${40_000L.btcSpacedFormatted()} BTC").assertExists()
        compose.onNodeWithText("${0L.btcSpacedFormatted()} BTC").assertExists()
        compose.onNodeWithText("\u00B7 ${50_000L.btcSpacedFormatted()} BTC").assertDoesNotExist()

        compose.runOnIdle { lightning.value = 65_000L }
        compose.onNodeWithText("\u00B7 ${50_000L.btcSpacedFormatted()} BTC").assertExists()
        compose.onNodeWithText("${15_000L.btcSpacedFormatted()} BTC").assertExists()
    }
}
