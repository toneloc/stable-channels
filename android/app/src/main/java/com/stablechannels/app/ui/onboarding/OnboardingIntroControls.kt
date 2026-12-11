package com.stablechannels.app.ui.onboarding

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.stablechannels.app.R
import com.stablechannels.app.domain.onboarding.OnboardingIntro
import com.stablechannels.app.domain.onboarding.OnboardingIntroAction
import com.stablechannels.app.domain.onboarding.OnboardingIntroPage
import com.stablechannels.app.ui.components.InkButton
import com.stablechannels.app.ui.components.inkColor
import com.stablechannels.app.ui.components.onInkColor
import com.stablechannels.app.ui.theme.AppSizes

@Composable
internal fun OnboardingSkipHeader(shows: Boolean, onSkip: () -> Unit) {
    Row(
        modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp),
        horizontalArrangement = Arrangement.End,
    ) {
        Spacer(Modifier.weight(1f))
        TextButton(
            onClick = onSkip,
            enabled = shows,
            modifier =
                Modifier.widthIn(min = AppSizes.MinTouchTarget)
                    .heightIn(min = AppSizes.MinTouchTarget)
                    .alpha(if (shows) 1f else 0f)
                    .then(if (shows) Modifier else Modifier.clearAndSetSemantics {}),
        ) {
            Text(
                stringResource(R.string.onboarding_skip),
                fontSize = 15.sp,
                fontWeight = FontWeight.Medium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

@Composable
internal fun OnboardingIntroFooter(
    page: OnboardingIntroPage,
    pageIndex: Int,
    pageCount: Int,
    progress: Double,
    hasAgreed: Boolean,
    onToggleAgreed: () -> Unit,
    consentNudges: Int,
    isFinishing: Boolean,
    reduceMotion: Boolean,
    onAction: (OnboardingIntroAction) -> Unit,
) {
    val pageLabel = stringResource(R.string.onboarding_page_position, pageIndex + 1, pageCount)
    val showsConsent = OnboardingIntro.showsConsent(page)
    val primary = OnboardingIntro.primaryAction(page)
    val secondary = OnboardingIntro.secondaryAction(page)

    Column(
        modifier = Modifier.fillMaxWidth().padding(horizontal = 24.dp).padding(bottom = 12.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        OnboardingProgressBeam(
            progress = progress,
            reduceMotion = reduceMotion,
            modifier = Modifier.semantics { contentDescription = pageLabel },
        )
        // Kept on every page so the buttons never move; the help line shares its slot.
        Box(contentAlignment = Alignment.TopCenter) {
            OnboardingConsentRow(
                hasAgreed = hasAgreed,
                onToggle = onToggleAgreed,
                nudges = consentNudges,
                enabled = showsConsent && !isFinishing,
                reduceMotion = reduceMotion,
                modifier =
                    Modifier.alpha(if (showsConsent) 1f else 0f)
                        .then(if (showsConsent) Modifier else Modifier.clearAndSetSemantics {}),
            )
            if (OnboardingIntro.showsHelp(page)) OnboardingHelpLine()
        }
        Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            InkButton(
                onClick = { onAction(primary) },
                enabled = !isFinishing,
                modifier = Modifier.fillMaxWidth(),
                colors =
                    ButtonDefaults.buttonColors(
                        containerColor = inkColor(),
                        contentColor = onInkColor(),
                    ),
                minHeight = AppSizes.PrimaryButtonMinHeight,
                restingRadius = AppSizes.PrimaryButtonMinHeight / 2,
            ) {
                Text(actionLabel(primary), fontSize = 17.sp, fontWeight = FontWeight.SemiBold)
            }
            TextButton(
                onClick = { secondary?.let(onAction) },
                enabled = secondary != null && !isFinishing,
                modifier =
                    Modifier.fillMaxWidth()
                        .heightIn(min = AppSizes.MinTouchTarget)
                        .alpha(if (secondary != null) 1f else 0f)
                        .then(
                            if (secondary != null) Modifier else Modifier.clearAndSetSemantics {}
                        ),
            ) {
                Text(
                    text = secondary?.let { actionLabel(it) } ?: " ",
                    fontSize = 16.sp,
                    fontWeight = FontWeight.SemiBold,
                    color = MaterialTheme.colorScheme.onBackground,
                )
            }
        }
    }
}

@Composable
private fun actionLabel(action: OnboardingIntroAction): String =
    when (action) {
        OnboardingIntroAction.NEXT -> stringResource(R.string.button_continue)
        OnboardingIntroAction.ENABLE_NOTIFICATIONS ->
            stringResource(R.string.onboarding_enable_notifications)
        OnboardingIntroAction.NOT_NOW -> stringResource(R.string.button_not_now)
        OnboardingIntroAction.CREATE_WALLET -> stringResource(R.string.onboarding_create_wallet)
        OnboardingIntroAction.RESTORE -> stringResource(R.string.onboarding_have_wallet)
    }
