package com.stablechannels.app.domain.onboarding

/** Compile-time flag for whether this build includes stability. */
object BuildFeatures {
    const val STABILITY = true
}

/** One page of the first-launch intro, in the order the user swipes through them. */
enum class OnboardingIntroPage {
    WELCOME,
    ADD_FUNDS,
    STABILITY,
    NOTIFICATIONS,
    CONTROL,
    READY,
}

/** What a button at the bottom of an intro page does. */
enum class OnboardingIntroAction {
    NEXT,
    ENABLE_NOTIFICATIONS,
    NOT_NOW,
    CREATE_WALLET,
    RESTORE,
}

/** How the user leaves the intro. */
enum class OnboardingIntroExit {
    CREATE_WALLET,
    RESTORE,
}

data class NotificationsCopy(val title: String, val subtitle: String)

/** Where the app remembers the intro is under way or done. */
interface OnboardingIntroStoring {
    val hasFinished: Boolean
    val isPending: Boolean

    fun markPending()

    /** Finished or skipped: also clears pending. */
    fun markFinished()
}

/** Notification banner wording used in the notifications page illustration. */
data class StabilityNotificationCopy(val stabilityEnabled: Boolean) {
    val receivedTitle: String =
        if (stabilityEnabled) "Stability Payment Received" else "Payment Received"
    val sentTitle: String = if (stabilityEnabled) "Stability Payment Sent" else "Payment Sent"
    private val sentBodySuffix: String =
        if (stabilityEnabled) " to maintain stable position" else ""

    fun sentBody(sats: Long, dollars: Double): String =
        String.format(java.util.Locale.US, "Sent %d sats ($%.2f)", sats, dollars) + sentBodySuffix
}

/** Decides which intro pages a build shows, what each page offers, and whether the intro opens. */
object OnboardingIntro {
    /** How long "Your wallet is ready" stays before the intro fades to the app. */
    const val FINISH_MOMENT_MS = 1200L

    /**
     * The stability page only appears in builds that have stability; the notifications page only
     * while the app has not yet asked for notification permission.
     */
    fun pages(stabilityEnabled: Boolean, asksNotifications: Boolean): List<OnboardingIntroPage> =
        OnboardingIntroPage.entries.filter {
            (it != OnboardingIntroPage.STABILITY || stabilityEnabled) &&
                (it != OnboardingIntroPage.NOTIFICATIONS || asksNotifications)
        }

    /** How far along the beam fills on a page: a share of the pages, full on the last one. */
    fun progress(of: OnboardingIntroPage, inPages: List<OnboardingIntroPage>): Double {
        val index = inPages.indexOf(of)
        if (index < 0) return 0.0
        return (index + 1).toDouble() / inPages.size.toDouble()
    }

    fun primaryAction(on: OnboardingIntroPage): OnboardingIntroAction =
        when (on) {
            OnboardingIntroPage.NOTIFICATIONS -> OnboardingIntroAction.ENABLE_NOTIFICATIONS
            OnboardingIntroPage.READY -> OnboardingIntroAction.CREATE_WALLET
            else -> OnboardingIntroAction.NEXT
        }

    /** Restoring is offered on the last page, next to creating: no wallet exists until chosen. */
    fun secondaryAction(on: OnboardingIntroPage): OnboardingIntroAction? =
        when (on) {
            OnboardingIntroPage.NOTIFICATIONS -> OnboardingIntroAction.NOT_NOW
            OnboardingIntroPage.READY -> OnboardingIntroAction.RESTORE
            else -> null
        }

    /** The agreement to the Privacy Policy sits under the first page only. */
    fun showsConsent(on: OnboardingIntroPage): Boolean = on == OnboardingIntroPage.WELCOME

    /**
     * Continue, Skip and swiping on from Welcome wait for the ticked agreement. It is not stored,
     * so a relaunch mid-intro asks again.
     */
    fun canLeave(page: OnboardingIntroPage, hasAgreed: Boolean): Boolean =
        !showsConsent(page) || hasAgreed

    /** Pages with a question on them must be answered, so Skip is only on explaining pages. */
    fun showsSkip(on: OnboardingIntroPage): Boolean = secondaryAction(on) == null

    /** Skip jumps to the next page with a question, so permission and wallet choice are asked. */
    fun skipTarget(
        from: OnboardingIntroPage,
        inPages: List<OnboardingIntroPage>,
    ): OnboardingIntroPage? {
        val index = inPages.indexOf(from)
        if (index < 0) return null
        return inPages.drop(index + 1).firstOrNull { !showsSkip(it) }
    }

    /** "Your wallet is ready" only when a new wallet was chosen and its seed is on disk. */
    fun showsFinishMoment(after: OnboardingIntroExit, hasWallet: Boolean): Boolean =
        after == OnboardingIntroExit.CREATE_WALLET && hasWallet

    /**
     * Never once finished or skipped. Shows on a fresh install, and again if closed mid-intro
     * (pending), but never for a wallet that existed before the intro, so updaters skip it.
     */
    fun shouldShow(hasFinished: Boolean, isPending: Boolean, hasWallet: Boolean): Boolean =
        !hasFinished && (isPending || !hasWallet)

    /** The launch permission request waits while the intro shows. */
    fun asksNotificationsAtLaunch(store: OnboardingIntroStoring, hasWallet: Boolean): Boolean =
        !showsAtLaunch(store, hasWallet)

    /**
     * The wallet starts at launch unless the intro is waiting for the wallet choice: until the user
     * creates or restores one, nothing is created and no node runs.
     */
    fun startsWalletAtLaunch(store: OnboardingIntroStoring, hasWallet: Boolean): Boolean =
        hasWallet || store.hasFinished

    /** Whether the intro shows at this launch, read from the store without mutating it. */
    fun showsAtLaunch(store: OnboardingIntroStoring, hasWallet: Boolean): Boolean =
        shouldShow(
            hasFinished = store.hasFinished,
            isPending = store.isPending,
            hasWallet = hasWallet,
        )

    /** Notifications page copy: mentions stability only in builds where stability is enabled. */
    fun notificationsCopy(stabilityEnabled: Boolean): NotificationsCopy =
        if (stabilityEnabled) {
            NotificationsCopy(
                title = "Stay connected to stay stable",
                subtitle =
                    "Small, frequent payments keep your dollar balance steady. Turn on notifications to stay updated.",
            )
        } else {
            NotificationsCopy(
                title = "Know when bitcoin arrives",
                subtitle =
                    "Turn on notifications to hear about payments as they come in, even with the app closed.",
            )
        }
}
