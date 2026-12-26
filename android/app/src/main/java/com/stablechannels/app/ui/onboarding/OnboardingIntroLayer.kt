package com.stablechannels.app.ui.onboarding

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.EaseInOut
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.clearAndSetSemantics
import com.stablechannels.app.AppState
import com.stablechannels.app.Phase
import com.stablechannels.app.domain.onboarding.OnboardingIntro
import com.stablechannels.app.domain.onboarding.OnboardingIntroExit
import com.stablechannels.app.domain.seed.SeedAccessPolicy
import com.stablechannels.app.services.OnboardingIntroStore
import com.stablechannels.app.services.WalletFiles
import com.stablechannels.app.ui.components.rememberReduceMotion
import com.stablechannels.app.ui.settings.RestoreFlow
import com.stablechannels.app.ui.settings.seed.ObserveSeedLifecyclePhase
import com.stablechannels.app.ui.settings.seed.RestoreSeedSheet
import kotlinx.coroutines.delay

/**
 * First-launch onboarding layer over the startup screens. MainActivity starts the wallet at launch
 * as before, except while the intro waits for the wallet choice: then "Create wallet" starts it,
 * and "Restore wallet" opens the recovery phrase restore, which starts the restored one.
 */
@Composable
internal fun OnboardingIntroLayer(appState: AppState, content: @Composable () -> Unit) {
    val context = LocalContext.current
    val store = remember { OnboardingIntroStore.get(context) }
    val reduceMotion = rememberReduceMotion()
    // Decided once, before anything creates a wallet, so a fresh install still counts as new.
    val hasWalletAtLaunch = remember { WalletFiles.existInAppWallet(context) }
    var showsIntro by remember {
        mutableStateOf(OnboardingIntro.showsAtLaunch(store, hasWalletAtLaunch))
    }
    // MainActivity's resume already started the wallet when the intro was not waiting for it.
    var hasStarted by remember {
        mutableStateOf(OnboardingIntro.startsWalletAtLaunch(store, hasWalletAtLaunch))
    }
    var wantsRestore by remember { mutableStateOf(false) }
    val phase by appState.phase.collectAsState()
    val isSyncing by appState.isSyncing.collectAsState()
    val restore = remember { RestoreFlow() }

    ObserveSeedLifecyclePhase { lifecycle ->
        if (SeedAccessPolicy.shouldCloseSeedScreens(lifecycle)) restore.onBackground()
    }

    LaunchedEffect(Unit) { if (showsIntro) store.markPending() }

    // Latched: the restore itself runs a node flow, and must not close its own screen.
    val restoreCanOpen =
        OnboardingIntro.restoreCanOpen(wantsRestore, showsIntro, isNodeBusy(phase, isSyncing))
    LaunchedEffect(restoreCanOpen) {
        if (!restoreCanOpen) return@LaunchedEffect
        wantsRestore = false
        // Only a relaunch mid-intro after a restore saved its seed has a wallet here.
        restore.open(warnsAboutReplacing = WalletFiles.existInAppWallet(context))
    }

    /** Waits for a running node flow, then starts only if nothing started and no node runs. */
    suspend fun startWallet(): Boolean {
        // Create wallet answers a queued "Restore wallet": the sheet must not open later.
        wantsRestore = false
        while (isNodeBusy(appState.phase.value, appState.isSyncing.value)) delay(200L)
        val isRunning = appState.nodeService.isRunning
        if (!OnboardingIntro.startsWallet(hasStarted, isRunning)) return isRunning
        hasStarted = true
        appState.start().join()
        return appState.nodeService.isRunning
    }

    Box(Modifier.fillMaxSize()) {
        Box(Modifier.fillMaxSize().underIntro(showsIntro)) { content() }
        AnimatedVisibility(
            visible = showsIntro,
            exit =
                fadeOut(
                    tween(if (reduceMotion) 0 else OnboardingMotion.QUICK_MS, easing = EaseInOut)
                ),
        ) {
            OnboardingIntroView(
                createWallet = ::startWallet,
                onFinish = { exit ->
                    wantsRestore = exit == OnboardingIntroExit.RESTORE
                    if (!wantsRestore) showsIntro = false
                },
                store = store,
            )
        }

        RestoreSeedSheet(
            appState = appState,
            restore = restore,
            onSuccess = {
                store.markFinished()
                showsIntro = false
            },
        )
    }
}

/** The app's screens under the intro: out of TalkBack's reach while the intro covers them. */
internal fun Modifier.underIntro(showsIntro: Boolean): Modifier =
    if (showsIntro) clearAndSetSemantics {} else this

/** A start or sync is under way: the full-screen sync, or the cached wallet with its indicator. */
private fun isNodeBusy(phase: Phase, isSyncing: Boolean): Boolean =
    phase == Phase.SYNCING || isSyncing
