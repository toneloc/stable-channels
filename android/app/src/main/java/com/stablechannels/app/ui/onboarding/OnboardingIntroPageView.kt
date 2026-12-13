package com.stablechannels.app.ui.onboarding

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.stablechannels.app.R
import com.stablechannels.app.domain.onboarding.OnboardingIntroPage

/** One intro page: illustration on top, centered title and concise explanation below. */
@Composable
internal fun OnboardingIntroPageView(
    page: OnboardingIntroPage,
    isVisible: Boolean,
    stabilityEnabled: Boolean,
    reduceMotion: Boolean,
    modifier: Modifier = Modifier,
) {
    val fontScale = LocalDensity.current.fontScale.coerceAtLeast(1f)
    // Room for the tallest page text (two-line title, two lines of text), as on iOS.
    val textRoom = (232f * fontScale).dp

    BoxWithConstraints(modifier.fillMaxSize()) {
        val compact = maxHeight < 360.dp
        val minPanel = if (compact) 100.dp else 200.dp
        val panelHeight = (maxHeight - textRoom).coerceIn(minPanel, 420.dp)
        Column(
            modifier =
                Modifier.fillMaxSize()
                    .verticalScroll(rememberScrollState())
                    .padding(horizontal = 24.dp)
                    .padding(top = 8.dp, bottom = 16.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(if (compact) 12.dp else 24.dp),
        ) {
            PageIllustration(
                page = page,
                isVisible = isVisible,
                stabilityEnabled = stabilityEnabled,
                reduceMotion = reduceMotion,
                panelHeight = panelHeight,
            )
            PageText(page = page, stabilityEnabled = stabilityEnabled)
        }
    }
}

@Composable
private fun PageIllustration(
    page: OnboardingIntroPage,
    isVisible: Boolean,
    stabilityEnabled: Boolean,
    reduceMotion: Boolean,
    panelHeight: Dp,
) {
    val stageMod = Modifier.fillMaxWidth().height(panelHeight)
    when (page) {
        OnboardingIntroPage.WELCOME ->
            OnboardingWelcomeHero(
                isVisible = isVisible,
                reduceMotion = reduceMotion,
                modifier = stageMod,
            )
        OnboardingIntroPage.ADD_FUNDS ->
            OnboardingAccentsBox(
                first = OnboardingAccent.LIGHTNING,
                second = OnboardingAccent.BITCOIN_COIN,
                modifier = stageMod,
            ) {
                OnboardingAddFundsIllustration(
                    isVisible = isVisible,
                    reduceMotion = reduceMotion,
                    modifier = Modifier.fillMaxSize(),
                )
            }
        OnboardingIntroPage.STABILITY ->
            OnboardingAccentsBox(
                first = OnboardingAccent.DOLLAR_COIN,
                second = OnboardingAccent.BITCOIN_COIN,
                modifier = stageMod,
            ) {
                OnboardingStabilityIllustration(
                    isVisible = isVisible,
                    reduceMotion = reduceMotion,
                    modifier = Modifier.fillMaxSize(),
                )
            }
        OnboardingIntroPage.CONTROL ->
            OnboardingAccentsBox(
                first = OnboardingAccent.SHIELD,
                second = OnboardingAccent.SPARKLE,
                modifier = stageMod,
            ) {
                OnboardingControlIllustration(
                    isVisible = isVisible,
                    reduceMotion = reduceMotion,
                    modifier = Modifier.fillMaxSize(),
                )
            }
        OnboardingIntroPage.NOTIFICATIONS ->
            OnboardingAccentsBox(
                first = OnboardingAccent.SPARKLE,
                second = OnboardingAccent.LIGHTNING,
                modifier = stageMod,
            ) {
                OnboardingNotificationsIllustration(
                    isVisible = isVisible,
                    reduceMotion = reduceMotion,
                    stabilityEnabled = stabilityEnabled,
                    modifier = Modifier.fillMaxSize(),
                )
            }
        OnboardingIntroPage.READY ->
            OnboardingAccentsBox(
                first = OnboardingAccent.BITCOIN_COIN,
                second = OnboardingAccent.DOLLAR_COIN,
                modifier = stageMod,
            ) {
                OnboardingIllustrationStage(Modifier.fillMaxSize()) {
                    Box(
                        Modifier.fillMaxWidth()
                            .padding(horizontal = 20.dp)
                            .onboardingScreenCard()
                            .padding(vertical = 20.dp),
                        contentAlignment = Alignment.Center,
                    ) {
                        OnboardingMiniBalance(usd = 0.0)
                    }
                }
            }
    }
}

@Composable
private fun PageText(page: OnboardingIntroPage, stabilityEnabled: Boolean) {
    val (title, subtitle) = pageCopy(page, stabilityEnabled)
    Column(
        modifier = Modifier.fillMaxWidth().semantics(mergeDescendants = true) {},
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text(
            text = title,
            fontSize = 30.sp,
            lineHeight = 36.sp,
            fontWeight = FontWeight.SemiBold,
            textAlign = TextAlign.Center,
            color = MaterialTheme.colorScheme.onBackground,
        )
        Text(
            text = subtitle,
            fontSize = 16.sp,
            lineHeight = 23.sp,
            textAlign = TextAlign.Center,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

@Composable
private fun pageCopy(page: OnboardingIntroPage, stabilityEnabled: Boolean): Pair<String, String> =
    when (page) {
        OnboardingIntroPage.WELCOME ->
            stringResource(R.string.onboarding_welcome_title) to
                stringResource(R.string.onboarding_welcome_subtitle)
        OnboardingIntroPage.ADD_FUNDS ->
            stringResource(R.string.onboarding_add_funds_title) to
                stringResource(R.string.onboarding_add_funds_subtitle)
        OnboardingIntroPage.STABILITY ->
            stringResource(R.string.onboarding_stability_title) to
                stringResource(R.string.onboarding_stability_target)
        OnboardingIntroPage.CONTROL ->
            stringResource(R.string.onboarding_control_title) to
                stringResource(R.string.onboarding_control_subtitle)
        OnboardingIntroPage.NOTIFICATIONS ->
            if (stabilityEnabled) {
                stringResource(R.string.onboarding_notifications_title) to
                    stringResource(R.string.onboarding_notifications_subtitle)
            } else {
                stringResource(R.string.onboarding_notifications_title_payments) to
                    stringResource(R.string.onboarding_notifications_subtitle_payments)
            }
        OnboardingIntroPage.READY ->
            stringResource(R.string.onboarding_ready_title) to
                stringResource(R.string.onboarding_ready_subtitle)
    }
