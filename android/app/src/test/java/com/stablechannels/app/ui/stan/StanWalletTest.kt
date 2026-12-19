package com.stablechannels.app.ui.stan

import android.app.Application
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.mutableStateOf
import androidx.compose.ui.test.*
import androidx.compose.ui.test.junit4.createComposeRule
import com.stablechannels.app.AppState
import com.stablechannels.app.services.NodeService
import com.stablechannels.app.services.PriceService
import com.stablechannels.app.services.StanBasis
import com.stablechannels.app.services.StanContact
import com.stablechannels.app.services.StanData
import com.stablechannels.app.services.StanStore
import com.stablechannels.app.ui.transfer.SendScreen
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.yield
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.mockito.Mockito.*
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class StanWalletTest {
    @get:Rule val compose = createComposeRule()
    private val address = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"

    @Test
    fun walletWipeDropsContactsAndBasisAndKeepsOptOut() {
        val context = RuntimeEnvironment.getApplication()
        val store = StanStore(context)
        val data =
            StanData(
                listOf(StanContact("John", address)),
                listOf(StanBasis(2, 24.99, "2024-01-03")),
            )
        store.save(data)
        store.enabled = false
        assertEquals(data, StanStore(context).load())
        NodeService.wipeWalletData(context)
        assertEquals(StanData(), StanStore(context).load())
        assertFalse(StanStore(context).enabled)
    }

    @Test
    fun handoffRequiresOnlineWalletAndAnExplicitTap() {
        val session = mock(StanSession::class.java)
        val reply =
            StanReply(
                text = "Review in Send",
                action = "send",
                amount = "20.00",
                destination = address,
            )
        `when`(session.turns).thenReturn(listOf(StanTurn("Send $20 to John", reply.text)))
        `when`(session.latest).thenReturn(reply)
        val online = mutableStateOf(false)
        var handoff: StanReply? = null
        compose.setContent {
            MaterialTheme {
                StanSheet(
                    session,
                    online.value,
                    canBuy = false,
                    canSell = false,
                    onAction = { handoff = it },
                    onDismiss = {},
                )
            }
        }
        compose.onNodeWithText(address).assertExists()
        compose.onNodeWithText("Review payment").assertIsNotEnabled()
        compose.runOnIdle { online.value = true }
        compose.onNodeWithText("Review payment").assertIsEnabled()
        assertEquals(null, handoff)
        compose.onNodeWithText("Review payment").performClick()
        assertEquals(reply, handoff)
    }

    @Test
    fun offlineGuidanceReplacesThePreviousMonthsHistoryButton() {
        val session = mock(StanSession::class.java)
        val spent = StanReply(text = "You sent $0.00 this month.", action = "history")
        val latest = mutableStateOf(spent)
        val turns = mutableStateOf(listOf(StanTurn("How much have I sent this month?", spent.text)))
        `when`(session.turns).thenAnswer { turns.value }
        `when`(session.latest).thenAnswer { latest.value }
        var handoff: StanReply? = null
        compose.setContent {
            MaterialTheme {
                StanSheet(
                    session,
                    online = false,
                    canBuy = false,
                    canSell = false,
                    onAction = { handoff = it },
                    onDismiss = {},
                )
            }
        }

        compose.onNodeWithText(spent.text).assertExists()
        compose.onNodeWithText("Open History").assertIsEnabled().performClick()
        assertEquals(spent, handoff)
        handoff = null

        for (question in
            listOf("do i have to stay online?", "do i need to stay online all the time?")) {
            compose.onNode(hasSetTextAction()).performTextInput(question)
            compose.onNode(hasSetTextAction()).performImeAction()
            verify(session).ask(question)
            val guidance = StanReply("You can go offline.")
            compose.runOnIdle {
                turns.value = turns.value + StanTurn(question, guidance.text)
                latest.value = guidance
            }
            compose.onNodeWithText(question).assertExists()
            compose.onAllNodesWithText(guidance.text).onLast().assertExists()
            compose.onNodeWithText("Open History").assertDoesNotExist()
            compose.onNodeWithText("Reconnect to continue.").assertDoesNotExist()
            assertEquals(null, handoff)
        }
    }

    @Test
    fun onlyGeneratedAnswersShowTheOnDeviceLabel() {
        val session = mock(StanSession::class.java)
        `when`(session.turns)
            .thenReturn(
                listOf(
                    StanTurn("Explain", "Generated answer", generated = true),
                    StanTurn("My spending?", "Wallet report"),
                )
            )
        compose.setContent {
            MaterialTheme {
                StanSheet(
                    session,
                    online = true,
                    canBuy = false,
                    canSell = false,
                    onAction = {},
                    onDismiss = {},
                )
            }
        }
        compose.onNodeWithText("Generated answer").assertExists()
        compose.onNodeWithText("Wallet report").assertExists()
        compose.onAllNodesWithText("On-device AI").assertCountEquals(1)
    }

    @Test
    fun clearingAQueuedQuestionCancelsItsWorkerAndDropsTheConversation() = runBlocking {
        val store = StanStore(RuntimeEnvironment.getApplication())
        store.enabled = true
        val app = mock(AppState::class.java)
        val session = StanSession(app, store, this)
        session.ask("Explain")
        session.clear()
        yield()
        assertFalse(session.waiting)
        assertEquals(null, session.latest)
        assertEquals(emptyList<StanTurn>(), session.turns)
        verifyNoInteractions(app)
    }

    private fun sendScreen(): AppState {
        val app = mock(AppState::class.java)
        val node = mock(NodeService::class.java)
        val prices = PriceService()
        `when`(app.nodeService).thenReturn(node)
        `when`(app.priceService).thenReturn(prices)
        `when`(app.lightningBalanceSats).thenReturn(MutableStateFlow(0L))
        `when`(app.spendableOnchainSats).thenReturn(MutableStateFlow(0L))
        `when`(app.paymentOutcomes).thenReturn(MutableStateFlow(emptyMap()))
        compose.setContent { MaterialTheme { SendScreen(app, initialAmount = "20.00") {} } }
        return app
    }

    @Test
    fun paymentUriWithOwnAmountDoesNotInheritRequestedDollars() {
        val app = sendScreen()
        compose.onNode(hasSetTextAction()).performTextInput("bitcoin:$address?amount=0.00015")
        compose.onNodeWithText("20.00").assertDoesNotExist()
        compose.onNodeWithText("15000 sats", substring = true).assertExists()
        verify(app, never()).ensureLSPConnected()
    }

    @Test
    fun amountFollowsFirstPastedAddressButClearsOnChange() {
        val app = sendScreen()
        compose.onNode(hasSetTextAction()).performTextInput(address)
        compose.onNodeWithText("20.00").assertExists()
        compose.onNodeWithText(address).performTextReplacement("1BoatSLRHtKNngkdXEeobR76b53LETtpyT")
        compose.onNodeWithText("20.00").assertDoesNotExist()
        verify(app, never()).ensureLSPConnected()
    }
}
