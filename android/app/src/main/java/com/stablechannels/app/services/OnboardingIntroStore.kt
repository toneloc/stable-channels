package com.stablechannels.app.services

import android.content.Context
import android.content.SharedPreferences
import com.stablechannels.app.domain.onboarding.OnboardingIntroStoring

/** Remembers that the first-launch intro is under way, or was finished or skipped. */
class OnboardingIntroStore(private val prefs: SharedPreferences) : OnboardingIntroStoring {

    override val hasFinished: Boolean
        get() = prefs.getBoolean(KEY_FINISHED, false)

    override val isPending: Boolean
        get() = prefs.getBoolean(KEY_PENDING, false)

    override fun markPending() {
        prefs.edit().putBoolean(KEY_PENDING, true).apply()
    }

    override fun markFinished() {
        prefs.edit().putBoolean(KEY_FINISHED, true).remove(KEY_PENDING).apply()
    }

    companion object {
        private const val PREFS_NAME = "onboarding_intro_prefs"
        private const val KEY_FINISHED = "onboardingIntroFinished"
        private const val KEY_PENDING = "onboardingIntroPending"

        @Volatile private var shared: OnboardingIntroStore? = null

        fun get(context: Context): OnboardingIntroStore =
            shared
                ?: synchronized(this) {
                    shared
                        ?: OnboardingIntroStore(
                                context.applicationContext.getSharedPreferences(
                                    PREFS_NAME,
                                    Context.MODE_PRIVATE,
                                )
                            )
                            .also { shared = it }
                }
    }
}
