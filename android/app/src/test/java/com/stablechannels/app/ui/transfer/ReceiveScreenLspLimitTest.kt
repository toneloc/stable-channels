package com.stablechannels.app.ui.transfer

import android.app.Application
import androidx.compose.material3.MaterialTheme
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.assertIsEnabled
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.hasSetTextAction
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performTextInput
import com.stablechannels.app.AppState
import com.stablechannels.app.services.NodeService
import com.stablechannels.app.services.PriceService
import java.util.Date
import kotlinx.coroutines.flow.MutableStateFlow
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.lightningdevkit.ldknode.ChannelDetails
import org.mockito.ArgumentMatchers.anyLong
import org.mockito.ArgumentMatchers.anyString
import org.mockito.Mockito.after
import org.mockito.Mockito.doAnswer
import org.mockito.Mockito.mock
import org.mockito.Mockito.never
import org.mockito.Mockito.timeout
import org.mockito.Mockito.verify
import org.mockito.Mockito.`when`
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/** A Lightning receive is limited to what the LSP holds on its side of the channel (#543). */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class ReceiveScreenLspLimitTest {
    @get:Rule val compose = createComposeRule()

    private lateinit var node: NodeService
    private lateinit var state: AppState

    private fun channel(ready: Boolean, lspSideMsat: ULong): ChannelDetails =
        mock(ChannelDetails::class.java).also {
            `when`(it.isChannelReady).thenReturn(ready)
            `when`(it.inboundCapacityMsat).thenReturn(lspSideMsat)
        }

    @Suppress("UNCHECKED_CAST")
    private fun <T> priceField(prices: PriceService, name: String): MutableStateFlow<T> =
        PriceService::class.java.getDeclaredField(name).apply { isAccessible = true }.get(prices)
            as MutableStateFlow<T>

    @Before
    fun setUp() {
        // A fresh trusted price of $100,000, so $1 is 1,000 sats.
        val prices = PriceService().apply { seedPrice(100_000.0) }
        priceField<Date>(prices, "_lastUpdate").value = Date()
        priceField<Double>(prices, "_accountingPrice").value = 100_000.0
        node = mock(NodeService::class.java)
        // Stop at the node call; the tests only check what it was asked for.
        doAnswer { throw IllegalStateException("node not running") }
            .`when`(node)
            .receivePayment(anyLong(), anyString())
        doAnswer { throw IllegalStateException("node not running") }
            .`when`(node)
            .receiveVariablePayment(anyString())
        state = mock(AppState::class.java)
        `when`(state.nodeService).thenReturn(node)
        `when`(state.priceService).thenReturn(prices)
        `when`(state.isOnline).thenReturn(MutableStateFlow(true))
        `when`(state.isOpeningChannelFlow).thenReturn(MutableStateFlow(false))
    }

    private fun askFor(lspSideMsat: ULong, usd: String) {
        // Built first: a mock cannot be stubbed inside another mock's stubbing.
        val channels = listOf(channel(ready = true, lspSideMsat = lspSideMsat))
        `when`(node.channels).thenReturn(channels)
        compose.setContent { MaterialTheme { ReceiveScreen(state) {} } }
        compose.onNode(hasSetTextAction()).performTextInput(usd)
    }

    @Test
    fun anEmptyLspSideOffersNoInvoiceAndSaysWhy() {
        askFor(lspSideMsat = 0uL, usd = "10")

        compose.onNodeWithText(RECEIVE_WAITING_FOR_LSP_FUNDING).assertIsDisplayed()
        compose.onNodeWithText("Generate Invoice").assertIsNotEnabled().performClick()
        compose.onNodeWithText("Any Amount").assertIsNotEnabled().performClick()
        verify(node, after(500).never()).receivePayment(anyLong(), anyString())
        verify(node, never()).receiveVariablePayment(anyString())
    }

    @Test
    fun anAmountAboveTheLspSideIsRefusedWithTheLimit() {
        // 50,000 sats on the LSP's side is $50.00.
        askFor(lspSideMsat = 50_000_000uL, usd = "50.01")

        compose
            .onNodeWithText("You can receive up to $50.00 over Lightning right now.")
            .assertIsDisplayed()
        compose.onNodeWithText("Generate Invoice").assertIsNotEnabled().performClick()
        verify(node, after(500).never()).receivePayment(anyLong(), anyString())
        compose.onNodeWithText("Any Amount").assertIsEnabled()
    }

    @Test
    fun anAmountTheLspSideCoversMakesAnInvoice() {
        askFor(lspSideMsat = 50_000_000uL, usd = "50")

        compose.onNodeWithText(RECEIVE_WAITING_FOR_LSP_FUNDING).assertDoesNotExist()
        compose.onNodeWithText("Generate Invoice").assertIsEnabled().performClick()
        verify(node, timeout(2_000)).receivePayment(50_000_000L, "Stable Channels")
    }

    @Test
    fun theLimitIsTheLspSideOfTheLargestReadyChannel() {
        assertNull(lightningReceiveLimitSats(emptyList()))
        // A channel that is still opening is not one to receive on.
        assertNull(lightningReceiveLimitSats(listOf(channel(false, 9_000_000uL))))
        assertEquals(0L, lightningReceiveLimitSats(listOf(channel(true, 0uL))))
        // Msat round down.
        assertEquals(1L, lightningReceiveLimitSats(listOf(channel(true, 1_999uL))))
        assertEquals(
            7_000L,
            lightningReceiveLimitSats(listOf(channel(false, 9_000uL), channel(true, 7_000_000uL))),
        )
        // One payment has to fit in one channel, so two channels do not add up.
        assertEquals(
            7_000L,
            lightningReceiveLimitSats(
                listOf(channel(true, 5_000_000uL), channel(true, 7_000_000uL))
            ),
        )
    }

    @Test
    fun theLimitMessageRoundsDownToACent() {
        assertEquals(RECEIVE_WAITING_FOR_LSP_FUNDING, receiveLimitMessage(0, 100_000.0))
        // 50,019 sats at $100,000 is $50.019.
        assertEquals(
            "You can receive up to $50.01 over Lightning right now.",
            receiveLimitMessage(50_019, 100_000.0),
        )
    }
}
