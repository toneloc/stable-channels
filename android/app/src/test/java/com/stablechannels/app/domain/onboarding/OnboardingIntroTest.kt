package com.stablechannels.app.domain.onboarding

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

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
    fun `only the last page offers help`() {
        assertTrue(OnboardingIntro.showsHelp(OnboardingIntroPage.READY))
        OnboardingIntroPage.entries
            .filter { it != OnboardingIntroPage.READY }
            .forEach { assertFalse(OnboardingIntro.showsHelp(it)) }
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
}
