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
import com.stablechannels.app.services.ChannelOpenMessages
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
import org.lightningdevkit.ldknode.ChannelShutdownState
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

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class ReceiveScreenTrustedPriceTest {
    @get:Rule val compose = createComposeRule()

    private lateinit var prices: PriceService
    private lateinit var node: NodeService
    private lateinit var state: AppState
    private val online = MutableStateFlow(true)

    @Before
    fun setUp() {
        // The state at launch: a display price loaded from the database, no fresh price yet.
        prices = PriceService().apply { seedPrice(100_000.0) }
        node = mock(NodeService::class.java)
        val channel = mock(ChannelDetails::class.java)
        `when`(channel.isChannelReady).thenReturn(true)
        // 1 BTC on the LSP's side, so the amounts below fit.
        `when`(channel.inboundCapacityMsat).thenReturn(100_000_000_000uL)
        `when`(node.channels).thenReturn(listOf(channel))
        // Stop at the node call; the test only checks what it was asked for.
        doAnswer { throw IllegalStateException("node not running") }
            .`when`(node)
            .receivePayment(anyLong(), anyString())
        state = mock(AppState::class.java)
        `when`(state.nodeService).thenReturn(node)
        `when`(state.priceService).thenReturn(prices)
        `when`(state.isOnline).thenReturn(online)
        `when`(state.isOpeningChannelFlow).thenReturn(MutableStateFlow(false))
    }

    @Suppress("UNCHECKED_CAST")
    private fun <T> priceField(name: String): MutableStateFlow<T> =
        PriceService::class.java.getDeclaredField(name).apply { isAccessible = true }.get(prices)
            as MutableStateFlow<T>

    /** What a successful price refresh sets. */
    private fun priceRefreshed() {
        priceField<Date>("_lastUpdate").value = Date()
        priceField<Double>("_accountingPrice").value = 100_000.0
    }

    private fun askForHundredDollars() {
        compose.setContent { MaterialTheme { ReceiveScreen(state) {} } }
        compose.onNode(hasSetTextAction()).performTextInput("100")
    }

    @Test
    fun withoutAFreshPriceTheButtonIsOffAndANoteSaysWhy() {
        askForHundredDollars()

        compose.onNodeWithText(RECEIVE_WAITING_FOR_PRICE).assertIsDisplayed()
        compose.onNodeWithText("Generate Invoice").assertIsNotEnabled().performClick()
        verify(node, after(500).never()).receivePayment(anyLong(), anyString())
    }

    @Test
    fun offlineNoteAsksToReconnect() {
        online.value = false
        askForHundredDollars()

        compose.onNodeWithText(RECEIVE_OFFLINE_NO_PRICE).assertIsDisplayed()
        compose.onNodeWithText("Generate Invoice").assertIsNotEnabled()
    }

    @Test
    fun freshPricePricesTheInvoice() {
        priceRefreshed()
        askForHundredDollars()

        compose.onNodeWithText(RECEIVE_WAITING_FOR_PRICE).assertDoesNotExist()
        compose.onNodeWithText("Generate Invoice").assertIsEnabled().performClick()
        // $100 at $100,000/BTC is 100,000 sats.
        verify(node, timeout(2_000)).receivePayment(100_000_000L, "Stable Channels")
    }

    @Test
    fun exactDollarAmountReachesTheNodeWithoutLosingASat() {
        priceRefreshed()
        compose.setContent { MaterialTheme { ReceiveScreen(state) {} } }
        compose.onNode(hasSetTextAction()).performTextInput("30.00")

        compose.onNodeWithText("Generate Invoice").assertIsEnabled().performClick()
        verify(node, timeout(2_000)).receivePayment(30_000_000L, "Stable Channels")
    }

    @Test
    fun onlyFractionalSatsAreDropped() {
        assertEquals(60_000L, receiveInvoiceSats("60.00", 100_000.0))
        assertEquals(570L, receiveInvoiceSats("0.57", 100_000.0))
        assertEquals(390_625L, receiveInvoiceSats("234.52", 60_037.12))
        // $1 at $60,000/BTC is 1,666.666… sats.
        assertEquals(1_666L, receiveInvoiceSats("1", 60_000.0))
    }

    @Test
    fun whileAChannelIsOpeningNoFirstPaymentInvoiceIsOffered() {
        // A payment to one would have the LSP open a second channel (#283).
        `when`(node.channels).thenReturn(emptyList())
        `when`(state.isOpeningChannelFlow).thenReturn(MutableStateFlow(true))
        priceRefreshed()
        compose.setContent { MaterialTheme { ReceiveScreen(state) {} } }
        compose.onNode(hasSetTextAction()).performTextInput("50")

        compose.onNodeWithText(ChannelOpenMessages.RECEIVE_WHILE_OPENING).assertIsDisplayed()
        compose.onNodeWithText("Generate Invoice").assertIsNotEnabled()
    }

    @Test
    fun whileTheOnlyChannelIsClosingItSaysSoAndOffersNoInvoice() {
        // Built first: a mock cannot be stubbed inside another mock's stubbing.
        val closing = mock(ChannelDetails::class.java)
        `when`(closing.channelShutdownState).thenReturn(ChannelShutdownState.SHUTDOWN_INITIATED)
        `when`(node.channels).thenReturn(listOf(closing))
        priceRefreshed()
        compose.setContent { MaterialTheme { ReceiveScreen(state) {} } }
        compose.onNode(hasSetTextAction()).performTextInput("50")

        compose.onNodeWithText(RECEIVE_WHILE_CLOSING).assertIsDisplayed()
        compose.onNodeWithText(ChannelOpenMessages.RECEIVE_WHILE_OPENING).assertDoesNotExist()
        compose.onNodeWithText("Generate Invoice").assertIsNotEnabled()
    }

    @Test
    fun firstPaymentInvoiceUsesTheTrustedPriceToo() {
        // No ready channel, so the invoice opens one (JIT).
        `when`(node.channels).thenReturn(emptyList())
        doAnswer { throw IllegalStateException("node not running") }
            .`when`(node)
            .receiveViaJitChannel(anyLong(), anyString())
        priceRefreshed()
        compose.setContent { MaterialTheme { ReceiveScreen(state) {} } }
        compose.onNode(hasSetTextAction()).performTextInput("50")

        // The note names no way in: a first payment or on-chain funds both open an account.
        compose.onNodeWithText(ChannelOpenMessages.ACTIVATE).assertIsDisplayed()

        // A price that went stale before the tap opens nothing.
        priceField<Date>("_lastUpdate").value = Date(0)
        compose.onNodeWithText("Generate Invoice").assertIsEnabled().performClick()
        compose.onNodeWithText(RECEIVE_PRICE_OUT_OF_DATE).assertIsDisplayed()
        verify(node, after(500).never()).receiveViaJitChannel(anyLong(), anyString())

        // With a fresh price it does: $50 at $100,000/BTC is 50,000 sats.
        priceRefreshed()
        compose.onNodeWithText("Generate Invoice").performClick()
        verify(node, timeout(2_000)).receiveViaJitChannel(50_000_000L, "Stable Channels")
    }

    @Test
    fun amountTooLargeForMsatKeepsTheButtonOff() {
        // $18,446,744,073,710 at $100,000/BTC fits in sats, but sats * 1000 wraps to 448,384
        // msat, so the node would be asked for a 448 sat invoice.
        priceRefreshed()
        compose.setContent { MaterialTheme { ReceiveScreen(state) {} } }
        compose.onNode(hasSetTextAction()).performTextInput("18446744073710")

        compose.onNodeWithText("Generate Invoice").assertIsNotEnabled().performClick()
        verify(node, after(500).never()).receivePayment(anyLong(), anyString())
        assertNull(receiveInvoiceSats("18446744073710", 100_000.0))
        assertEquals(100_000L, receiveInvoiceSats("100", 100_000.0))
    }

    @Test
    fun priceThatGoesStaleBeforeTheTapIsNotUsed() {
        priceRefreshed()
        askForHundredDollars()
        compose.onNodeWithText("Generate Invoice").assertIsEnabled()

        // The screen still holds the last trusted price, but it is now too old to use.
        priceField<Date>("_lastUpdate").value = Date(0)
        compose.onNodeWithText("Generate Invoice").performClick()

        compose.onNodeWithText(RECEIVE_PRICE_OUT_OF_DATE).assertIsDisplayed()
        verify(node, after(500).never()).receivePayment(anyLong(), anyString())
        verify(node, never()).receiveViaJitChannel(anyLong(), anyString())

        // The next fresh price clears the message.
        priceRefreshed()
        compose.onNodeWithText(RECEIVE_PRICE_OUT_OF_DATE).assertDoesNotExist()
        compose.onNodeWithText("Generate Invoice").assertIsEnabled()
    }
}
