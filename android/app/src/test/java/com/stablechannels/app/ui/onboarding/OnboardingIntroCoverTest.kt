package com.stablechannels.app.ui.onboarding

import androidx.activity.ComponentActivity
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.test.assertCountEquals
import androidx.compose.ui.test.click
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.compose.ui.test.onAllNodesWithContentDescription
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.onRoot
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performTouchInput
import androidx.compose.ui.text.TextLayoutResult
import com.stablechannels.app.domain.onboarding.FakeOnboardingIntroStore
import kotlinx.coroutines.awaitCancellation
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config

private const val CONSENT = "I agree to the privacy policy and terms of service"

/** The intro covers the app: nothing under it, or hidden in it, takes a touch or TalkBack focus. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class OnboardingIntroCoverTest {

    @get:Rule val compose = createAndroidComposeRule<ComponentActivity>()

    @Composable
    private fun Intro(createWallet: suspend () -> Boolean = { false }) {
        OnboardingIntroView(
            stabilityEnabled = true,
            asksNotifications = { false },
            store = FakeOnboardingIntroStore(),
            createWallet = createWallet,
            onFinish = {},
        )
    }

    @Test
    fun `while creating the wallet a tap in a gap never reaches the screen underneath`() {
        var underTaps = 0
        compose.setContent {
            Box(Modifier.fillMaxSize()) {
                Box(Modifier.fillMaxSize().underIntro(true).clickable { underTaps++ }) {
                    Text("Home underneath")
                }
                Intro(createWallet = { awaitCancellation() })
            }
        }
        compose.onNodeWithText("Home underneath").assertDoesNotExist()
        compose.onNodeWithContentDescription(CONSENT).performClick()
        compose.onNodeWithText("Skip").performClick()
        compose.onNodeWithText("Create wallet").performClick()
        compose.onNodeWithText("Creating your wallet").assertExists()

        compose.onRoot().performTouchInput {
            click(Offset(2f, 2f))
            click(bottomLeft + Offset(2f, -2f))
            click(topRight + Offset(-2f, 2f))
        }
        compose.waitForIdle()
        assertEquals(0, underTaps)
    }

    @Test
    fun `the agreement past welcome is not tappable and not in the semantics tree`() {
        compose.setContent { Intro() }
        val link = linkCenter()
        compose.onRoot().performTouchInput { click(link) }
        compose.waitForIdle()
        assertNotNull(shadowOf(compose.activity).nextStartedActivity)

        compose.onNodeWithContentDescription(CONSENT).performClick()
        compose.onNodeWithText("Continue").performClick()
        compose.onNodeWithText("Add bitcoin").assertExists()

        compose.onRoot().performTouchInput { click(link) }
        compose.waitForIdle()
        assertNull(shadowOf(compose.activity).nextStartedActivity)
        compose.onAllNodesWithContentDescription(CONSENT).assertCountEquals(0)
        // The merged tree is what TalkBack reads: cleared semantics drop out of it.
        compose.onAllNodes(hasText("privacy policy", substring = true)).assertCountEquals(0)
    }

    /** Where the privacy policy link sits on Welcome, in root coordinates. */
    private fun linkCenter(): Offset {
        val node =
            compose
                .onNode(hasText("privacy policy", substring = true), useUnmergedTree = true)
                .fetchSemanticsNode()
        val layouts = mutableListOf<TextLayoutResult>()
        node.config[SemanticsActions.GetTextLayoutResult].action?.invoke(layouts)
        val layout = layouts.first()
        val start = layout.layoutInput.text.indexOf("privacy policy")
        return node.positionInRoot + layout.getBoundingBox(start + 2).center
    }
}
