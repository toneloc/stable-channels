package com.stablechannels.app.ui.onboarding

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.EaseInOut
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalContext
import androidx.core.content.ContextCompat
import com.stablechannels.app.domain.onboarding.BuildFeatures
import com.stablechannels.app.domain.onboarding.OnboardingIntro
import com.stablechannels.app.domain.onboarding.OnboardingIntroAction
import com.stablechannels.app.domain.onboarding.OnboardingIntroExit
import com.stablechannels.app.domain.onboarding.OnboardingIntroPage
import com.stablechannels.app.domain.onboarding.OnboardingIntroStoring
import com.stablechannels.app.services.OnboardingIntroStore
import com.stablechannels.app.ui.components.rememberReduceMotion
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/** Default runtime check: on API 33+, ask if POST_NOTIFICATIONS is not already granted. */
internal fun shouldAskNotificationsPermission(context: Context): Boolean {
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return false
    return ContextCompat.checkSelfPermission(context, Manifest.permission.POST_NOTIFICATIONS) !=
        PackageManager.PERMISSION_GRANTED
}

/**
 * The first-launch intro: swipeable pages on how to use the app, a notifications question, then the
 * choice between creating a new wallet and restoring an existing one.
 */
@Composable
internal fun OnboardingIntroView(
    /** Creates and starts the wallet; true once its node runs. */
    createWallet: suspend () -> Boolean,
    onFinish: (OnboardingIntroExit) -> Unit,
    modifier: Modifier = Modifier,
    stabilityEnabled: Boolean = BuildFeatures.STABILITY,
    startPage: OnboardingIntroPage? = null,
    store: OnboardingIntroStoring? = null,
    asksNotifications: (() -> Boolean)? = null,
) {
    val context = LocalContext.current
    val resolvedStore = store ?: remember { OnboardingIntroStore.get(context) }
    val resolvedAsksNotifications =
        asksNotifications ?: { shouldAskNotificationsPermission(context) }

    val reduceMotion = rememberReduceMotion()
    val scope = rememberCoroutineScope()
    val pages = remember {
        OnboardingIntro.pages(
            stabilityEnabled = stabilityEnabled,
            asksNotifications = resolvedAsksNotifications(),
        )
    }
    val initialIndex =
        remember(startPage, pages) {
            startPage?.let { pages.indexOf(it).takeIf { idx -> idx >= 0 } } ?: 0
        }
    val pagerState = rememberPagerState(initialPage = initialIndex, pageCount = { pages.size })
    var lastSettledPage by remember { mutableIntStateOf(initialIndex) }
    var isFinishing by remember { mutableStateOf(false) }
    var isWalletReady by remember { mutableStateOf(false) }
    var hasAgreed by remember { mutableStateOf(false) }
    var consentNudges by remember { mutableIntStateOf(0) }

    val currentPage = pages.getOrElse(pagerState.currentPage) { pages.first() }

    LaunchedEffect(pagerState.currentPage, hasAgreed, pages) {
        val previous = pages.getOrNull(lastSettledPage) ?: return@LaunchedEffect
        if (pagerState.currentPage != lastSettledPage) {
            if (!OnboardingIntro.canLeave(previous, hasAgreed)) {
                consentNudges++
                if (reduceMotion) pagerState.scrollToPage(lastSettledPage)
                else pagerState.animateScrollToPage(lastSettledPage)
            } else {
                lastSettledPage = pagerState.currentPage
            }
        }
    }

    fun scrollTo(page: OnboardingIntroPage) {
        val targetIndex = pages.indexOf(page).takeIf { it >= 0 } ?: return
        scope.launch {
            if (reduceMotion) pagerState.scrollToPage(targetIndex)
            else pagerState.animateScrollToPage(targetIndex)
        }
    }

    fun advance() {
        if (!OnboardingIntro.canLeave(currentPage, hasAgreed)) {
            consentNudges++
            return
        }
        val nextPage = pages.getOrNull(pagerState.currentPage + 1) ?: return
        scrollTo(nextPage)
    }

    fun skip() {
        if (!OnboardingIntro.canLeave(currentPage, hasAgreed)) {
            consentNudges++
            return
        }
        OnboardingIntro.skipTarget(currentPage, pages)?.let(::scrollTo)
    }

    fun finish(exit: OnboardingIntroExit) {
        if (exit != OnboardingIntroExit.CREATE_WALLET) {
            onFinish(exit)
            return
        }
        // No wallet without the agreement, however Welcome was left.
        if (!OnboardingIntro.canLeave(OnboardingIntroPage.WELCOME, hasAgreed)) {
            consentNudges++
            scrollTo(OnboardingIntroPage.WELCOME)
            return
        }
        resolvedStore.markFinished()
        isFinishing = true
        // "Creating your wallet" shows until the start ends; a failed or offline start goes
        // straight to the app's own error or offline screen.
        scope.launch {
            if (!OnboardingIntro.showsFinishMoment(exit, isWalletRunning = createWallet())) {
                onFinish(exit)
                return@launch
            }
            isWalletReady = true
            delay(OnboardingIntro.FINISH_MOMENT_MS)
            onFinish(exit)
        }
    }

    // Back steps to the previous page; while the wallet is being created it does nothing.
    BackHandler(enabled = isFinishing || pagerState.currentPage > 0) {
        if (!isFinishing) pages.getOrNull(pagerState.currentPage - 1)?.let(::scrollTo)
    }

    val permissionLauncher =
        rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { _ ->
            advance()
        }

    fun perform(action: OnboardingIntroAction) {
        when (action) {
            OnboardingIntroAction.NEXT,
            OnboardingIntroAction.NOT_NOW -> advance()
            OnboardingIntroAction.ENABLE_NOTIFICATIONS -> {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    permissionLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
                } else {
                    advance()
                }
            }
            OnboardingIntroAction.CREATE_WALLET -> finish(OnboardingIntroExit.CREATE_WALLET)
            OnboardingIntroAction.RESTORE -> finish(OnboardingIntroExit.RESTORE)
        }
    }

    Box(
        modifier
            .fillMaxSize()
            .background(MaterialTheme.colorScheme.background)
            // Opaque to touch too: a tap in a gap stops here, not on the app underneath.
            .pointerInput(Unit) {}
            .safeDrawingPadding()
    ) {
        Column(Modifier.fillMaxSize()) {
            OnboardingSkipHeader(
                shows = OnboardingIntro.showsSkip(currentPage),
                onSkip = ::skip,
            )
            HorizontalPager(
                state = pagerState,
                modifier = Modifier.weight(1f).fillMaxWidth(),
                // A drag outranks the bounce back, so the page that must be answered cannot be
                // swiped off at all. Keyed on the settled page so a drag never ends between pages.
                userScrollEnabled =
                    OnboardingIntro.canLeave(
                        pages.getOrElse(pagerState.settledPage) { pages.first() },
                        hasAgreed,
                    ),
            ) { pageIndex ->
                OnboardingIntroPageView(
                    page = pages[pageIndex],
                    isVisible = pagerState.settledPage == pageIndex,
                    stabilityEnabled = stabilityEnabled,
                    reduceMotion = reduceMotion,
                )
            }
            OnboardingIntroFooter(
                page = currentPage,
                pageIndex = pagerState.currentPage,
                pageCount = pages.size,
                progress = OnboardingIntro.progress(currentPage, pages),
                hasAgreed = hasAgreed,
                onToggleAgreed = { hasAgreed = !hasAgreed },
                consentNudges = consentNudges,
                isFinishing = isFinishing,
                reduceMotion = reduceMotion,
                onAction = ::perform,
            )
        }

        AnimatedVisibility(
            visible = isFinishing,
            enter =
                fadeIn(
                    tween(if (reduceMotion) 0 else OnboardingMotion.QUICK_MS, easing = EaseInOut)
                ),
            exit =
                fadeOut(
                    tween(if (reduceMotion) 0 else OnboardingMotion.QUICK_MS, easing = EaseInOut)
                ),
        ) {
            if (isWalletReady) OnboardingFinishMoment(reduceMotion = reduceMotion)
            else OnboardingCreatingWallet()
        }
    }
}
