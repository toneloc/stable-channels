package com.stablechannels.app.ui.history

import android.app.Application
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import com.stablechannels.app.AppState
import com.stablechannels.app.services.DatabaseService
import kotlinx.coroutines.flow.MutableStateFlow
import org.junit.After
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode

/** What a user reads in the list and, after a tap, in the details. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, qualifiers = "w400dp-h1600dp-mdpi")
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class HistoryScreenTest {
    @get:Rule val compose = createComposeRule()

    private val context = RuntimeEnvironment.getApplication()
    private val appState = AppState(context)
    private val database = DatabaseService(context)

    @After fun tearDown() = database.close()

    private fun nodes(text: String, substring: Boolean = false) =
        compose.onAllNodes(hasText(text, substring)).fetchSemanticsNodes().size

    private fun waitFor(text: String, substring: Boolean = false, count: Int = 1) =
        compose.waitUntil(5_000) { nodes(text, substring) >= count }

    private fun set(name: String, value: Any) {
        val field = AppState::class.java.getDeclaredField(name).apply { isAccessible = true }
        @Suppress("UNCHECKED_CAST")
        when (val now = field.get(appState)) {
            is MutableStateFlow<*> -> (now as MutableStateFlow<Any>).value = value
            else -> field.set(appState, value)
        }
    }

    /** The database is set after the first check, so that check ends before any network call. */
    private fun show(tab: String) {
        compose.setContent { HistoryScreen(appState) }
        compose.waitUntil(5_000) { appState.confirmationPollUpdate.value?.sequence == 1L }
        set("databaseService", database)
        set("_confirmationUpdateEpoch", 1)
        compose.onNodeWithText(tab).performClick()
    }

    private fun confirm(rowId: Long, confirmations: Int) =
        database.writableDatabase.execSQL(
            "UPDATE payments SET confirmations = $confirmations WHERE id = $rowId"
        )

    private fun trade(status: String, action: String = "buy") =
        database.recordTrade("channel", action, 1234.5, 0.01, 90_000.0, 0.25, "trade-id", status)

    @Test
    fun `an empty history says so on both tabs`() {
        show("Payments")
        waitFor("No Payments")
        compose.onNodeWithText("Orders").performClick()
        waitFor("No Orders")
    }

    @Test
    fun `a received payment reads the same in the list and its details`() {
        database.recordPayment("p1", "lightning", "received", 50_000_000, 45.0, 90_000.0)
        show("Payments")
        waitFor("+$45.00")
        waitFor("Lightning · ", substring = true)

        compose.onNodeWithText("Received").performClick()

        waitFor("Payment Details")
        waitFor("Completed", count = 2)
        waitFor("Received", count = 2)
        waitFor("Lightning")
        waitFor("$45.00")
    }

    @Test
    fun `a deposit that is confirming shows its count in both places`() {
        confirm(
            database.recordPayment(
                "p1",
                "onchain",
                "received",
                50_000_000,
                45.0,
                status = "pending",
            ),
            1,
        )
        show("Payments")
        waitFor("1 of 3 confirmations")

        compose.onNodeWithText("Received").performClick()

        waitFor("1 of 3 confirmations", count = 2)
        waitFor("1/3")
    }

    @Test
    fun `a payment without any price shows bitcoin`() {
        database.recordPayment("p1", "onchain", "sent", 50_000_000)
        show("Payments")
        waitFor("-0.00\u2009050\u2009000 BTC")
        compose.onNodeWithText("Sent").performClick()
        waitFor("0.00\u2009050\u2009000 BTC")
    }

    @Test
    fun `a stability payment has one name`() {
        database.recordPayment("p1", "stability", "received", 50_000_000, 45.0)
        show("Payments")
        waitFor("Stability · ", substring = true)
        compose.onNodeWithText("Received").performClick()
        waitFor("Stability")
    }

    @Test
    fun `a payment to a Lightning address is a Lightning payment`() {
        database.recordPayment("p1", "lnurl", "sent", 50_000_000, 45.0)
        show("Payments")
        waitFor("Lightning · ", substring = true)
        compose.onNodeWithText("Sent").performClick()
        waitFor("Lightning")
    }

    @Test
    fun `a bolt12 payment has one name`() {
        database.recordPayment("p1", "bolt12", "sent", 50_000_000, 45.0)
        show("Payments")
        waitFor("Bolt12 · ", substring = true)
        compose.onNodeWithText("Sent").performClick()
        waitFor("Bolt12")
    }

    @Test
    fun `a finished conversion reads the same in the list and its details`() {
        trade("completed")
        show("Orders")
        waitFor("Completed")
        compose.onNodeWithText("USD → BTC").performClick()
        waitFor("Order Details")
        waitFor("Completed", count = 2)
        waitFor("USD → BTC", count = 2)
    }

    @Test
    fun `a conversion waiting for its result reads the same in the list and its details`() {
        trade("fee_paid", action = "sell")
        show("Orders")
        waitFor("Awaiting result")
        compose.onNodeWithText("BTC → USD").performClick()
        waitFor("Awaiting result", count = 2)
    }

    @Test
    fun `only an onchain payment links its transaction to the explorer`() {
        val txid = "ab".repeat(32)
        database.recordPayment("p1", "onchain", "received", 50_000_000, 45.0, txid = "$txid:0")
        database.recordPayment("p2", "lightning", "sent", 50_000_000, 45.0, txid = txid)
        show("Payments")
        waitFor("+$45.00")
        compose.onNodeWithText("Sent").performClick()
        waitFor("TXID")
        compose.onNodeWithText("View on explorer").assertDoesNotExist()
        compose.onNodeWithText("Done").performClick()
        compose.onNodeWithText("Received").performClick()
        waitFor("View on explorer")
    }

    @Test
    fun `a failed conversion is never shown as stored`() {
        trade("send_failed")
        show("Orders")
        waitFor("Failed")
        compose.onNodeWithText("USD → BTC").performClick()
        waitFor("Failed", count = 2)
    }
}
