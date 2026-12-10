package com.stablechannels.app.ui.onboarding

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.EaseInOut
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import com.stablechannels.app.AppState
import com.stablechannels.app.domain.onboarding.OnboardingIntro
import com.stablechannels.app.domain.onboarding.OnboardingIntroExit
import com.stablechannels.app.domain.seed.SeedAccessPolicy
import com.stablechannels.app.services.OnboardingIntroStore
import com.stablechannels.app.services.WalletFiles
import com.stablechannels.app.ui.settings.RestoreFlow
import com.stablechannels.app.ui.settings.seed.ObserveSeedLifecyclePhase
import com.stablechannels.app.ui.settings.seed.RestoreSeedSheet

/**
 * First-launch onboarding layer over the startup screens, and the launch coordinator for starting
 * the wallet only once the user chooses "Create wallet" or restores an existing phrase.
 */
@Composable
internal fun OnboardingIntroLayer(appState: AppState) {
    val context = LocalContext.current
    val store = remember { OnboardingIntroStore.get(context) }
    val reduceMotion = rememberReduceMotion()
    var showsIntro by remember {
        mutableStateOf(
            OnboardingIntro.showsAtLaunch(
                store = store,
                hasWallet = WalletFiles.existAtLaunch(context),
            )
        )
    }
    var hasStarted by remember { mutableStateOf(false) }
    val restore = remember { RestoreFlow() }

    ObserveSeedLifecyclePhase { phase ->
        if (SeedAccessPolicy.shouldCloseSeedScreens(phase)) restore.onBackground()
    }

    suspend fun startWalletOnce() {
        if (hasStarted) return
        hasStarted = true
        appState.startAndAwait()
    }

    LaunchedEffect(Unit) {
        if (showsIntro) store.markPending()
        if (OnboardingIntro.startsWalletAtLaunch(store, WalletFiles.existAtLaunch(context))) {
            startWalletOnce()
        }
    }

    Box(Modifier.fillMaxSize()) {
        AnimatedVisibility(
            visible = showsIntro,
            exit =
                fadeOut(
                    tween(if (reduceMotion) 0 else OnboardingMotion.QUICK_MS, easing = EaseInOut)
                ),
        ) {
            OnboardingIntroView(
                createWallet = { startWalletOnce() },
                onFinish = { exit ->
                    if (exit == OnboardingIntroExit.RESTORE) {
                        restore.open(warnsAboutReplacing = false)
                    } else {
                        showsIntro = false
                    }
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
