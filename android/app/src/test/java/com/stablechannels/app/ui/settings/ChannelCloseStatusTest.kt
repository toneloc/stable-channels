package com.stablechannels.app.ui.settings

import android.app.Application
import androidx.compose.material3.MaterialTheme
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.test.SemanticsMatcher
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithText
import com.stablechannels.app.AppState
import com.stablechannels.app.models.StableChannel
import com.stablechannels.app.services.NodeService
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
class ChannelCloseStatusTest {
    @get:Rule val compose = createComposeRule()

    @Test
    fun closingStatusUpdatesInPlaceWithoutAnIndefiniteSpinner() {
        val closing = MutableStateFlow(true)
        val txid = MutableStateFlow<String?>(null)
        val node = mock(NodeService::class.java)
        `when`(node.channels).thenReturn(emptyList())
        val appState = mock(AppState::class.java)
        `when`(appState.nodeService).thenReturn(node)
        `when`(appState.stableChannel).thenReturn(MutableStateFlow(StableChannel.DEFAULT))
        `when`(appState.hasReadyChannel).thenReturn(MutableStateFlow(false))
        `when`(appState.isOnline).thenReturn(MutableStateFlow(true))
        `when`(appState.lightningBalanceSats).thenReturn(MutableStateFlow(0L))
        `when`(appState.isChannelClosingFlow).thenReturn(closing)
        `when`(appState.isSpliceInFlightFlow).thenReturn(MutableStateFlow(false))
        `when`(appState.lastCloseTxid).thenReturn(txid)

        compose.setContent { MaterialTheme { ChannelView(appState) } }
        val spinner = SemanticsMatcher.keyIsDefined(SemanticsProperties.ProgressBarRangeInfo)
        compose.onNodeWithText("Waiting for the closing transaction").assertIsDisplayed()
        compose.onNodeWithText("Closing transaction found").assertDoesNotExist()
        compose.onNode(spinner).assertDoesNotExist()

        compose.runOnIdle { txid.value = "a".repeat(64) }
        compose.onNodeWithText("Waiting for the closing transaction").assertDoesNotExist()
        compose.onNodeWithText("Closing transaction found").assertIsDisplayed()
        compose.onNodeWithText("Check Home for updates on your onchain funds.").assertIsDisplayed()
        compose.onNode(spinner).assertDoesNotExist()

        compose.runOnIdle { closing.value = false }
        compose.onNodeWithText("Closing transaction found").assertDoesNotExist()
        compose.onNodeWithText("No channel open yet").assertIsDisplayed()
    }
}
