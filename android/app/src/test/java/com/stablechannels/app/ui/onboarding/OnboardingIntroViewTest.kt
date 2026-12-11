package com.stablechannels.app.ui.onboarding

import android.provider.Settings
import androidx.activity.ComponentActivity
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.size
import androidx.compose.ui.Modifier
import androidx.compose.ui.test.assertHeightIsAtLeast
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performTouchInput
import androidx.compose.ui.test.swipeLeft
import androidx.compose.ui.unit.dp
import com.stablechannels.app.domain.onboarding.FakeOnboardingIntroStore
import com.stablechannels.app.domain.onboarding.OnboardingIntroExit
import com.stablechannels.app.domain.onboarding.OnboardingIntroPage
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class OnboardingIntroViewTest {

    @get:Rule val compose = createAndroidComposeRule<ComponentActivity>()

    @Test
    fun `welcome waits for consent and whole row has 48dp touch target`() {
        compose.setContent {
            OnboardingIntroView(
                stabilityEnabled = true,
                asksNotifications = { true },
                store = FakeOnboardingIntroStore(),
                createWallet = { false },
                onFinish = {},
            )
        }
        compose.onNodeWithText("Stable Money.\nYour Bitcoin.").assertIsDisplayed()
        compose.onNodeWithText("Continue").performClick()
        compose.onNodeWithText("Tick the box to continue").assertIsDisplayed()
        compose.onNodeWithText("Stable Money.\nYour Bitcoin.").assertIsDisplayed()

        compose
            .onNodeWithContentDescription("I agree to the privacy policy and terms of service")
            .assertHeightIsAtLeast(48.dp)
            .performClick()
        compose.onNodeWithText("Continue").performClick()
        compose.onNodeWithText("Add bitcoin").assertIsDisplayed()
    }

    @Test
    fun `an unticked welcome cannot be swiped off`() {
        compose.setContent {
            OnboardingIntroView(
                stabilityEnabled = true,
                asksNotifications = { true },
                store = FakeOnboardingIntroStore(),
                createWallet = { false },
                onFinish = {},
            )
        }
        compose.onNodeWithText("Stable Money.\nYour Bitcoin.").performTouchInput { swipeLeft() }
        compose.waitForIdle()
        compose.onNodeWithText("Stable Money.\nYour Bitcoin.").assertIsDisplayed()
        compose.onNodeWithText("Add bitcoin").assertDoesNotExist()
    }

    @Test
    fun `skip and continue remain visible and clickable on a small screen`() {
        compose.setContent {
            Box(Modifier.size(width = 320.dp, height = 520.dp)) {
                OnboardingIntroView(
                    stabilityEnabled = true,
                    asksNotifications = { true },
                    store = FakeOnboardingIntroStore(),
                    createWallet = { false },
                    onFinish = {},
                )
            }
        }
        compose.onNodeWithText("Skip").assertIsDisplayed()
        compose.onNodeWithText("Continue").assertIsDisplayed()
        compose
            .onNodeWithContentDescription("I agree to the privacy policy and terms of service")
            .performClick()
        compose.onNodeWithText("Skip").performClick()
        compose.onNodeWithText("Stay connected to stay stable").assertIsDisplayed()
    }

    @Test
    fun `notifications page omits stability copy when stability flag is off`() {
        compose.setContent {
            OnboardingIntroView(
                stabilityEnabled = false,
                startPage = OnboardingIntroPage.NOTIFICATIONS,
                asksNotifications = { true },
                store = FakeOnboardingIntroStore(),
                createWallet = { false },
                onFinish = {},
            )
        }
        compose.onNodeWithText("Know when bitcoin arrives").assertIsDisplayed()
        compose.onNodeWithText("Stay connected to stay stable").assertDoesNotExist()
    }

    @Test
    fun `ready page triggers restore exit when I already have a wallet is tapped`() {
        var exit: OnboardingIntroExit? = null
        compose.setContent {
            OnboardingIntroView(
                stabilityEnabled = true,
                startPage = OnboardingIntroPage.READY,
                asksNotifications = { false },
                store = FakeOnboardingIntroStore(),
                createWallet = { false },
                onFinish = { exit = it },
            )
        }
        compose.onNodeWithText("Ready when you are").assertIsDisplayed()
        compose.onNodeWithText("I already have a wallet").performClick()
        assertEquals(OnboardingIntroExit.RESTORE, exit)
    }

    @Test
    fun `only the ready page offers the support email`() {
        compose.setContent {
            OnboardingIntroView(
                stabilityEnabled = true,
                startPage = OnboardingIntroPage.READY,
                asksNotifications = { false },
                store = FakeOnboardingIntroStore(),
                createWallet = { false },
                onFinish = {},
            )
        }
        compose.onNodeWithText("Need help? Email support@stablechannels.com").assertIsDisplayed()
        compose
            .onNodeWithText("Create a new wallet, or restore one you already have.")
            .assertExists()
    }

    @Test
    fun `the welcome page has no support email`() {
        compose.setContent {
            OnboardingIntroView(
                stabilityEnabled = true,
                asksNotifications = { false },
                store = FakeOnboardingIntroStore(),
                createWallet = { false },
                onFinish = {},
            )
        }
        compose.onNodeWithText("Need help? Email support@stablechannels.com").assertDoesNotExist()
    }

    @Test
    fun `honours system remove animations setting and steps through pages`() {
        val resolver = RuntimeEnvironment.getApplication().contentResolver
        val previous =
            Settings.Global.getFloat(resolver, Settings.Global.ANIMATOR_DURATION_SCALE, 1f)
        Settings.Global.putFloat(resolver, Settings.Global.ANIMATOR_DURATION_SCALE, 0f)
        try {
            compose.setContent {
                OnboardingIntroView(
                    stabilityEnabled = true,
                    asksNotifications = { false },
                    store = FakeOnboardingIntroStore(),
                    createWallet = { false },
                    onFinish = {},
                )
            }
            compose
                .onNodeWithContentDescription("I agree to the privacy policy and terms of service")
                .performClick()
            compose.onNodeWithText("Continue").performClick()
            compose.onNodeWithText("Add bitcoin").assertIsDisplayed()
            compose.onNodeWithText("Continue").performClick()
            compose.onNodeWithText("Keep some steady").assertIsDisplayed()
        } finally {
            Settings.Global.putFloat(resolver, Settings.Global.ANIMATOR_DURATION_SCALE, previous)
        }
    }
}
