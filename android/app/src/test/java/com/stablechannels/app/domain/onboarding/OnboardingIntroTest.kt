package com.stablechannels.app.domain.onboarding

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

private class FakeOnboardingIntroStore(
    override var hasFinished: Boolean = false,
    override var isPending: Boolean = false,
) : OnboardingIntroStoring {
    override fun markPending() {
        isPending = true
    }

    override fun markFinished() {
        hasFinished = true
        isPending = false
    }
}

class OnboardingIntroTest {

    // Pages per build

    @Test
    fun `stability build shows all six pages in order`() {
        assertEquals(
            listOf(
                OnboardingIntroPage.WELCOME,
                OnboardingIntroPage.ADD_FUNDS,
                OnboardingIntroPage.STABILITY,
                OnboardingIntroPage.NOTIFICATIONS,
                OnboardingIntroPage.CONTROL,
                OnboardingIntroPage.READY,
            ),
            OnboardingIntro.pages(stabilityEnabled = true, asksNotifications = true),
        )
    }

    @Test
    fun `build without stability leaves out only the stability page`() {
        assertEquals(
            listOf(
                OnboardingIntroPage.WELCOME,
                OnboardingIntroPage.ADD_FUNDS,
                OnboardingIntroPage.NOTIFICATIONS,
                OnboardingIntroPage.CONTROL,
                OnboardingIntroPage.READY,
            ),
            OnboardingIntro.pages(stabilityEnabled = false, asksNotifications = true),
        )
    }

    @Test
    fun `notifications page left out once the permission is answered`() {
        assertEquals(
            listOf(
                OnboardingIntroPage.WELCOME,
                OnboardingIntroPage.ADD_FUNDS,
                OnboardingIntroPage.STABILITY,
                OnboardingIntroPage.CONTROL,
                OnboardingIntroPage.READY,
            ),
            OnboardingIntro.pages(stabilityEnabled = true, asksNotifications = false),
        )
    }

    // Progress beam

    @Test
    fun `beam fills a share of the pages so far`() {
        val pages = OnboardingIntro.pages(stabilityEnabled = false, asksNotifications = false)
        assertEquals(0.25, OnboardingIntro.progress(OnboardingIntroPage.WELCOME, pages), 0.0001)
        assertEquals(0.75, OnboardingIntro.progress(OnboardingIntroPage.CONTROL, pages), 0.0001)
    }

    @Test
    fun `beam is full on the last page`() {
        val pages = OnboardingIntro.pages(stabilityEnabled = true, asksNotifications = true)
        assertEquals(1.0, OnboardingIntro.progress(OnboardingIntroPage.READY, pages), 0.0001)
    }

    @Test
    fun `beam is empty for a page not shown`() {
        val pages = OnboardingIntro.pages(stabilityEnabled = false, asksNotifications = false)
        assertEquals(0.0, OnboardingIntro.progress(OnboardingIntroPage.STABILITY, pages), 0.0001)
    }

    // Buttons per page

    @Test
    fun `explaining pages only continue`() {
        for (page in
            listOf(
                OnboardingIntroPage.WELCOME,
                OnboardingIntroPage.ADD_FUNDS,
                OnboardingIntroPage.STABILITY,
                OnboardingIntroPage.CONTROL,
            )) {
            assertEquals(OnboardingIntroAction.NEXT, OnboardingIntro.primaryAction(page))
            assertNull(OnboardingIntro.secondaryAction(page))
        }
    }

    @Test
    fun `notifications page asks with not now beside`() {
        assertEquals(
            OnboardingIntroAction.ENABLE_NOTIFICATIONS,
            OnboardingIntro.primaryAction(OnboardingIntroPage.NOTIFICATIONS),
        )
        assertEquals(
            OnboardingIntroAction.NOT_NOW,
            OnboardingIntro.secondaryAction(OnboardingIntroPage.NOTIFICATIONS),
        )
    }

    @Test
    fun `last page creates the wallet or opens restore`() {
        assertEquals(
            OnboardingIntroAction.CREATE_WALLET,
            OnboardingIntro.primaryAction(OnboardingIntroPage.READY),
        )
        assertEquals(
            OnboardingIntroAction.RESTORE,
            OnboardingIntro.secondaryAction(OnboardingIntroPage.READY),
        )
    }

    // Consent

    @Test
    fun `consent only on the welcome page`() {
        assertTrue(OnboardingIntro.showsConsent(OnboardingIntroPage.WELCOME))
        for (page in OnboardingIntroPage.entries) {
            if (page != OnboardingIntroPage.WELCOME) {
                assertFalse(OnboardingIntro.showsConsent(page))
            }
        }
    }

    @Test
    fun `welcome waits for the ticked agreement`() {
        assertFalse(OnboardingIntro.canLeave(OnboardingIntroPage.WELCOME, hasAgreed = false))
        assertTrue(OnboardingIntro.canLeave(OnboardingIntroPage.WELCOME, hasAgreed = true))
    }

    @Test
    fun `later pages never wait for the agreement`() {
        for (page in OnboardingIntroPage.entries) {
            if (page != OnboardingIntroPage.WELCOME) {
                assertTrue(OnboardingIntro.canLeave(page, hasAgreed = false))
            }
        }
    }

    // Skip

    @Test
    fun `skip only on explaining pages`() {
        assertTrue(OnboardingIntro.showsSkip(OnboardingIntroPage.WELCOME))
        assertTrue(OnboardingIntro.showsSkip(OnboardingIntroPage.CONTROL))
        assertFalse(OnboardingIntro.showsSkip(OnboardingIntroPage.NOTIFICATIONS))
        assertFalse(OnboardingIntro.showsSkip(OnboardingIntroPage.READY))
    }

    @Test
    fun `skip lands on the notifications question first`() {
        val pages = OnboardingIntro.pages(stabilityEnabled = true, asksNotifications = true)
        assertEquals(
            OnboardingIntroPage.NOTIFICATIONS,
            OnboardingIntro.skipTarget(OnboardingIntroPage.WELCOME, pages),
        )
    }

    @Test
    fun `skip lands on the wallet choice once notifications are answered`() {
        val pages = OnboardingIntro.pages(stabilityEnabled = true, asksNotifications = false)
        assertEquals(
            OnboardingIntroPage.READY,
            OnboardingIntro.skipTarget(OnboardingIntroPage.WELCOME, pages),
        )
    }

    @Test
    fun `skip after the notifications question goes to the wallet choice`() {
        val pages = OnboardingIntro.pages(stabilityEnabled = true, asksNotifications = true)
        assertEquals(
            OnboardingIntroPage.READY,
            OnboardingIntro.skipTarget(OnboardingIntroPage.CONTROL, pages),
        )
    }

    // Finish moment

    @Test
    fun `wallet ready moment after creating a wallet`() {
        assertTrue(
            OnboardingIntro.showsFinishMoment(
                after = OnboardingIntroExit.CREATE_WALLET,
                hasWallet = true,
            )
        )
    }

    @Test
    fun `no wallet ready moment when the wallet is not on disk yet`() {
        assertFalse(
            OnboardingIntro.showsFinishMoment(
                after = OnboardingIntroExit.CREATE_WALLET,
                hasWallet = false,
            )
        )
    }

    @Test
    fun `no wallet ready moment before restoring`() {
        assertFalse(
            OnboardingIntro.showsFinishMoment(
                after = OnboardingIntroExit.RESTORE,
                hasWallet = true,
            )
        )
    }

    @Test
    fun `wallet ready moment lasts about a second`() {
        assertEquals(1200L, OnboardingIntro.FINISH_MOMENT_MS)
    }

    // Wallet start at launch

    @Test
    fun `fresh install showing the intro starts nothing`() {
        val store = FakeOnboardingIntroStore()
        assertFalse(OnboardingIntro.startsWalletAtLaunch(store, hasWallet = false))
        assertTrue(OnboardingIntro.showsAtLaunch(store, hasWallet = false))
        store.markPending()
        assertFalse(OnboardingIntro.startsWalletAtLaunch(store, hasWallet = false))
    }

    @Test
    fun `existing wallet starts at launch as before`() {
        val store = FakeOnboardingIntroStore()
        assertTrue(OnboardingIntro.startsWalletAtLaunch(store, hasWallet = true))
    }

    @Test
    fun `relaunch mid intro with no wallet still starts nothing`() {
        val store = FakeOnboardingIntroStore().apply { markPending() }
        assertFalse(OnboardingIntro.startsWalletAtLaunch(store, hasWallet = false))
    }

    @Test
    fun `relaunch mid intro after a restore saved the seed starts it`() {
        val store = FakeOnboardingIntroStore().apply { markPending() }
        assertTrue(OnboardingIntro.startsWalletAtLaunch(store, hasWallet = true))
    }

    @Test
    fun `create killed before the seed was saved starts on the next launch`() {
        val store = FakeOnboardingIntroStore().apply { markFinished() }
        assertTrue(OnboardingIntro.startsWalletAtLaunch(store, hasWallet = false))
    }

    // Notification permission at launch

    @Test
    fun `fresh install leaves the permission to the intro`() {
        val store = FakeOnboardingIntroStore()
        assertFalse(OnboardingIntro.asksNotificationsAtLaunch(store, hasWallet = false))
    }

    @Test
    fun `existing wallet is asked at launch as before`() {
        val store = FakeOnboardingIntroStore()
        assertTrue(OnboardingIntro.asksNotificationsAtLaunch(store, hasWallet = true))
    }

    @Test
    fun `launches after the intro ask again`() {
        val store = FakeOnboardingIntroStore().apply { markFinished() }
        assertTrue(OnboardingIntro.asksNotificationsAtLaunch(store, hasWallet = true))
    }

    @Test
    fun `relaunch mid intro still leaves the permission to the intro`() {
        val store = FakeOnboardingIntroStore().apply { markPending() }
        assertFalse(OnboardingIntro.asksNotificationsAtLaunch(store, hasWallet = true))
    }

    // When the intro shows

    @Test
    fun `shows on fresh install`() {
        assertTrue(
            OnboardingIntro.shouldShow(hasFinished = false, isPending = false, hasWallet = false)
        )
    }

    @Test
    fun `hidden once finished or skipped`() {
        assertFalse(
            OnboardingIntro.shouldShow(hasFinished = true, isPending = true, hasWallet = true)
        )
    }

    @Test
    fun `hidden for existing wallet after update`() {
        assertFalse(
            OnboardingIntro.shouldShow(hasFinished = false, isPending = false, hasWallet = true)
        )
    }

    @Test
    fun `shows again after kill mid intro`() {
        assertTrue(
            OnboardingIntro.shouldShow(hasFinished = false, isPending = true, hasWallet = true)
        )
    }

    // Launch decision with the store

    @Test
    fun `a pending intro shows again after a kill mid intro`() {
        val store = FakeOnboardingIntroStore()
        assertTrue(OnboardingIntro.showsAtLaunch(store, hasWallet = false))
        store.markPending()
        assertTrue(OnboardingIntro.showsAtLaunch(store, hasWallet = true))
    }

    @Test
    fun `the launch query marks nothing`() {
        val store = FakeOnboardingIntroStore()
        assertTrue(OnboardingIntro.showsAtLaunch(store, hasWallet = false))
        assertFalse(store.isPending)
        assertFalse(OnboardingIntro.showsAtLaunch(store, hasWallet = true))
    }

    @Test
    fun `hidden at launch once finished`() {
        val store =
            FakeOnboardingIntroStore().apply {
                markPending()
                markFinished()
            }
        assertFalse(OnboardingIntro.showsAtLaunch(store, hasWallet = true))
    }

    // Notifications copy

    @Test
    fun `the notifications page mentions stability only in a build with it`() {
        val plain = OnboardingIntro.notificationsCopy(stabilityEnabled = false)
        assertFalse(plain.title.contains("stab", ignoreCase = true))
        assertFalse(plain.subtitle.contains("stab", ignoreCase = true))
        assertFalse(plain.subtitle.contains("dollar", ignoreCase = true))
        val stable = OnboardingIntro.notificationsCopy(stabilityEnabled = true)
        assertEquals("Stay connected to stay stable", stable.title)
    }
}
