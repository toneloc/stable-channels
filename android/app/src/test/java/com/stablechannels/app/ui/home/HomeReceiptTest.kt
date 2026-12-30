package com.stablechannels.app.ui.home

import android.app.Application
import androidx.compose.material3.MaterialTheme
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import com.stablechannels.app.AppState
import com.stablechannels.app.services.DatabaseService
import com.stablechannels.app.services.websocket.WebSocketEvent
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class HomeReceiptTest {
    @get:Rule val compose = createComposeRule()

    private lateinit var db: DatabaseService
    private lateinit var state: AppState
    private val message = "Payment received: $100.00"

    @Before
    fun setUp() {
        val context = RuntimeEnvironment.getApplication()
        db = DatabaseService(context)
        state = AppState(context)
        AppState::class
            .java
            .getDeclaredField("databaseService")
            .apply { isAccessible = true }
            .set(state, db)
        state.priceService.seedPrice(100_000.0)
        receiveLightning("first")
        compose.setContent { MaterialTheme { HomeScreen(state) } }
        compose.onNodeWithText(message).assertExists()
    }

    @After
    fun tearDown() {
        db.close()
    }

    private fun receiveLightning(id: String) {
        AppState::class
            .java
            .getDeclaredMethod(
                "handlePaymentReceived",
                String::class.java,
                Long::class.javaPrimitiveType,
                String::class.java,
                List::class.java,
            )
            .apply { isAccessible = true }
            .invoke(state, id, 100_000_000L, id, emptyList<Any>())
    }

    private fun receiveOnchain() {
        // Force distinct SQLite timestamps without sleeping.
        db.writableDatabase.execSQL(
            "UPDATE payments SET created_at = created_at - 2 WHERE payment_id = 'first'"
        )
        AppState::class
            .java
            .getDeclaredMethod(
                "handleWebSocketTransactionDetected",
                WebSocketEvent::class.java,
            )
            .apply { isAccessible = true }
            .invoke(state, WebSocketEvent.Receive("address", "ab".repeat(32), 20_000L))
        assertEquals("onchain", db.getRecentPayments(1).single().paymentType)
    }

    private fun openReceipt() {
        compose.onNodeWithText(message).performScrollTo().performClick()
        compose.waitUntil(5_000) {
            compose.onAllNodesWithText("Payment Details").fetchSemanticsNodes().isNotEmpty()
        }
    }

    @Test
    fun newerOnchainDepositDoesNotRedirectLightningReceipt() {
        receiveOnchain()
        openReceipt()
        compose.onNodeWithText("Lightning").assertExists()
        compose.onNodeWithText("$100.00").assertExists()
        compose.onNodeWithText("first").assertExists()
        compose.onNodeWithText("TXID").assertDoesNotExist()
    }

    @Test
    fun sameAmountUpdatesTargetAndReplayDoesNotReplaceIt() {
        val first = state.homeStatus.value
        receiveLightning("second")
        receiveLightning("first")
        state.dismissStatus(first)
        openReceipt()
        compose.onNodeWithText("second").assertExists()
    }

    @Test
    fun replacingReceiptWithPlainStatusClearsTheTapTarget() {
        state.setStatus("Syncing wallet...")
        compose.onNodeWithText("Syncing wallet...").performScrollTo().performClick()
        compose.onNodeWithText("Syncing wallet...").assertDoesNotExist()
        compose.onNodeWithText("Payment Details").assertDoesNotExist()
    }

    @Test
    fun missingReceiptDismissesMessageWithoutOpeningAnotherPayment() {
        receiveOnchain()
        db.writableDatabase.delete("payments", "payment_id = ?", arrayOf("first"))
        compose.onNodeWithText(message).performScrollTo().performClick()
        compose.waitUntil(5_000) {
            compose.onAllNodesWithText(message).fetchSemanticsNodes().isEmpty()
        }
        compose.onNodeWithText("Payment Details").assertDoesNotExist()
    }
}
