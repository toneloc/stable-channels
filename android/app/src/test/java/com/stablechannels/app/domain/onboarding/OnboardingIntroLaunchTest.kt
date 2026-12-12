package com.stablechannels.app.domain.onboarding

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** When the intro shows, how it ends, and when the wallet starts. */
class OnboardingIntroLaunchTest {

    // Finish moment

    /**
     * Only once the new wallet runs: a seed on disk alone can still be followed by a failed start.
     */
    @Test
    fun `wallet ready moment only once the created wallet runs`() {
        val create = OnboardingIntroExit.CREATE_WALLET
        assertTrue(OnboardingIntro.showsFinishMoment(after = create, isWalletRunning = true))
        assertFalse(OnboardingIntro.showsFinishMoment(after = create, isWalletRunning = false))
        assertFalse(
            OnboardingIntro.showsFinishMoment(
                after = OnboardingIntroExit.RESTORE,
                isWalletRunning = true,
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

    // One wallet start per launch

    /** The resume start: as decided at launch, except on a quick return from a share sheet. */
    @Test
    fun `resume starts the wallet only as decided at launch and not on a share return`() {
        val store = FakeOnboardingIntroStore()
        assertTrue(
            OnboardingIntro.startsWalletOnResume(store, true, isQuickReturnFromShare = false)
        )
        assertFalse(
            OnboardingIntro.startsWalletOnResume(store, true, isQuickReturnFromShare = true)
        )
        assertFalse(
            OnboardingIntro.startsWalletOnResume(store, false, isQuickReturnFromShare = false)
        )
    }

    /**
     * One start per launch, and none over a running node, which an interrupted restore can leave.
     */
    @Test
    fun `the wallet starts once per launch and never over a running node`() {
        assertTrue(OnboardingIntro.startsWallet(hasStarted = false, isNodeRunning = false))
        assertFalse(OnboardingIntro.startsWallet(hasStarted = true, isNodeRunning = false))
        assertFalse(OnboardingIntro.startsWallet(hasStarted = false, isNodeRunning = true))
    }

    /**
     * A restore asked for while a launch start runs opens once it ends, never once the intro
     * closed.
     */
    @Test
    fun `a queued restore opens only while the intro shows`() {
        assertFalse(OnboardingIntro.restoreCanOpen(true, showsIntro = true, isNodeBusy = true))
        assertTrue(OnboardingIntro.restoreCanOpen(true, showsIntro = true, isNodeBusy = false))
        assertFalse(OnboardingIntro.restoreCanOpen(true, showsIntro = false, isNodeBusy = false))
        assertFalse(OnboardingIntro.restoreCanOpen(false, showsIntro = true, isNodeBusy = false))
    }
}
