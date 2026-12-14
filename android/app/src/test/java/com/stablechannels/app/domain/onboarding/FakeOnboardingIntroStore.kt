package com.stablechannels.app.domain.onboarding

/** In-memory intro store for tests. */
internal class FakeOnboardingIntroStore(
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
