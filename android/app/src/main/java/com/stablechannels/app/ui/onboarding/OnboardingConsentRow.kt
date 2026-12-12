package com.stablechannels.app.ui.onboarding

import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.core.EaseInOut
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.PathMeasure
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.LinkAnnotation
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextLinkStyles
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.text.withLink
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.stablechannels.app.R
import com.stablechannels.app.ui.theme.AppColors
import com.stablechannels.app.ui.theme.AppSizes
import com.stablechannels.app.util.Constants
import com.stablechannels.app.util.emailSupport
import com.stablechannels.app.util.openInAppBrowser
import kotlinx.coroutines.delay

/**
 * Welcome page consent row: the whole row is tappable (>= 48 dp touch target) to toggle
 * [hasAgreed], while tapping the privacy policy link opens it in an in-app browser without ticking
 * the box.
 */
@Composable
internal fun OnboardingConsentRow(
    hasAgreed: Boolean,
    onToggle: () -> Unit,
    nudges: Int,
    enabled: Boolean,
    reduceMotion: Boolean,
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    val hint = stringResource(R.string.onboarding_consent_hint)
    val boxDescription = stringResource(R.string.onboarding_consent_box)
    val prefix = stringResource(R.string.onboarding_consent_prefix)
    val linkText = stringResource(R.string.onboarding_consent_link)
    val period = stringResource(R.string.onboarding_consent_period)

    var shakeTarget by remember { mutableFloatStateOf(0f) }
    LaunchedEffect(nudges) {
        if (nudges == 0 || reduceMotion) return@LaunchedEffect
        for (shift in listOf(6f, -6f, 0f)) {
            shakeTarget = shift
            delay(80L)
        }
    }
    val shakeOffset by
        animateFloatAsState(
            targetValue = shakeTarget,
            animationSpec = tween(durationMillis = if (reduceMotion) 0 else 80, easing = EaseInOut),
            label = "consentShake",
        )

    val linkColor = MaterialTheme.colorScheme.onBackground
    val consentText =
        remember(prefix, linkText, period, linkColor, enabled) {
            buildAnnotatedString {
                append(prefix)
                // A hidden row is kept for layout only: its link must not take a tap.
                if (!enabled) append(linkText)
                else
                    withLink(
                        LinkAnnotation.Clickable(
                            tag = "privacy_policy",
                            styles =
                                TextLinkStyles(
                                    style =
                                        SpanStyle(
                                            color = linkColor,
                                            textDecoration = TextDecoration.Underline,
                                        )
                                ),
                        ) {
                            context.openInAppBrowser(Constants.PRIVACY_POLICY_URL)
                        }
                    ) {
                        append(linkText)
                    }
                append(period)
            }
        }

    Column(modifier = modifier.fillMaxWidth(), horizontalAlignment = Alignment.CenterHorizontally) {
        Row(
            modifier =
                Modifier.fillMaxWidth()
                    .heightIn(min = AppSizes.MinTouchTarget)
                    .toggleable(
                        value = hasAgreed,
                        enabled = enabled,
                        role = Role.Checkbox,
                        onValueChange = { onToggle() },
                    )
                    .semantics { contentDescription = boxDescription }
                    .padding(horizontal = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(12.dp, Alignment.CenterHorizontally),
        ) {
            ConsentCheckbox(
                checked = hasAgreed,
                reduceMotion = reduceMotion,
                modifier = Modifier.offset(x = shakeOffset.dp),
            )
            Text(
                text = consentText,
                fontSize = 13.sp,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        val showHint = nudges > 0 && !hasAgreed
        Text(
            text = hint,
            fontSize = 13.sp,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier =
                Modifier.alpha(if (showHint) 1f else 0f)
                    .then(
                        if (showHint) Modifier.semantics { liveRegion = LiveRegionMode.Polite }
                        else Modifier.clearAndSetSemantics {}
                    ),
        )
    }
}

/** The last page's help line in the agreement's slot, styled like it: the address opens email. */
@Composable
internal fun OnboardingHelpLine(modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val email = Constants.SUPPORT_EMAIL
    val full = stringResource(R.string.onboarding_ready_help, email)
    val linkColor = MaterialTheme.colorScheme.onBackground
    val text =
        remember(full, linkColor) {
            val start = full.indexOf(email)
            buildAnnotatedString {
                append(full)
                if (start >= 0) {
                    addLink(
                        LinkAnnotation.Clickable(
                            tag = "support_email",
                            styles = TextLinkStyles(SpanStyle(color = linkColor)),
                        ) {
                            context.emailSupport()
                        },
                        start,
                        start + email.length,
                    )
                }
            }
        }
    Box(modifier.heightIn(min = AppSizes.MinTouchTarget), contentAlignment = Alignment.Center) {
        Text(
            text = text,
            fontSize = 13.sp,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            textAlign = TextAlign.Center,
        )
    }
}

@Composable
private fun ConsentCheckbox(
    checked: Boolean,
    reduceMotion: Boolean,
    modifier: Modifier = Modifier,
) {
    val animMs = if (reduceMotion) 0 else OnboardingMotion.QUICK_MS
    val fillColor by
        animateColorAsState(
            targetValue = if (checked) AppColors.BrandOrange else Color.Transparent,
            animationSpec = tween(animMs, easing = EaseInOut),
            label = "checkFill",
        )
    val borderColor by
        animateColorAsState(
            targetValue =
                if (checked) AppColors.BrandOrange else MaterialTheme.colorScheme.onSurfaceVariant,
            animationSpec = tween(animMs, easing = EaseInOut),
            label = "checkBorder",
        )
    val trim by
        animateFloatAsState(
            targetValue = if (checked) 1f else 0f,
            animationSpec = tween(animMs, easing = EaseInOut),
            label = "checkTrim",
        )

    val shape = RoundedCornerShape(6.dp)
    Box(
        modifier =
            modifier
                .size(22.dp)
                .clip(shape)
                .background(fillColor)
                .border(1.5.dp, borderColor, shape),
        contentAlignment = Alignment.Center,
    ) {
        Canvas(Modifier.size(10.dp)) {
            if (trim <= 0f) return@Canvas
            val fullPath =
                Path().apply {
                    moveTo(0f, size.height * 0.5f)
                    lineTo(size.width * 0.38f, size.height)
                    lineTo(size.width, 0f)
                }
            val partial = Path()
            val measure = PathMeasure().apply { setPath(fullPath, false) }
            measure.getSegment(0f, measure.length * trim, partial, true)
            drawPath(
                path = partial,
                color = Color.White,
                style =
                    Stroke(
                        width = 2.dp.toPx(),
                        cap = StrokeCap.Round,
                        join = StrokeJoin.Round,
                    ),
            )
        }
    }
}
