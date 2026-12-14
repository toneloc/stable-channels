package com.stablechannels.app.ui.onboarding

import android.database.ContentObserver
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import androidx.compose.animation.core.EaseInOut
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxScope
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.shadow
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.stablechannels.app.R
import com.stablechannels.app.ui.home.RollingDigitText
import com.stablechannels.app.ui.settings.seed.RevealColors
import com.stablechannels.app.ui.theme.AppColors
import com.stablechannels.app.util.usdFormatted

/** Consistent motion durations across the intro: quick for steps, calm for settling. */
internal object OnboardingMotion {
    const val QUICK_MS = 300
    const val CALM_MS = 800
}

/** Reads and observes the system "Remove animations" setting (`ANIMATOR_DURATION_SCALE == 0`). */
@Composable
internal fun rememberReduceMotion(): Boolean {
    val context = LocalContext.current
    fun readScale(): Boolean = runCatching {
        Settings.Global.getFloat(
            context.contentResolver,
            Settings.Global.ANIMATOR_DURATION_SCALE,
            1f,
        ) == 0f
    }
        .getOrDefault(false)

    var reduceMotion by remember(context) { mutableStateOf(readScale()) }
    DisposableEffect(context) {
        val observer =
            object : ContentObserver(Handler(Looper.getMainLooper())) {
                override fun onChange(selfChange: Boolean) {
                    reduceMotion = readScale()
                }
            }
        runCatching {
            context.contentResolver.registerContentObserver(
                Settings.Global.getUriFor(Settings.Global.ANIMATOR_DURATION_SCALE),
                false,
                observer,
            )
        }
        onDispose { runCatching { context.contentResolver.unregisterContentObserver(observer) } }
    }
    return reduceMotion
}

/** Decorative illustration stage: fills its slot and stays invisible to touch and TalkBack. */
@Composable
internal fun OnboardingIllustrationStage(
    modifier: Modifier = Modifier,
    content: @Composable BoxScope.() -> Unit,
) {
    Box(
        modifier = modifier.fillMaxWidth().fillMaxHeight().clearAndSetSemantics {},
        contentAlignment = Alignment.Center,
        content = content,
    )
}

@Composable
internal fun Modifier.onboardingHairlineCard(
    fill: Color = RevealColors.secondaryGroupedBackground,
    cornerRadius: Dp = 20.dp,
): Modifier {
    val shape = RoundedCornerShape(cornerRadius)
    return clip(shape).background(fill).border(1.dp, RevealColors.hairline, shape)
}

@Composable
internal fun Modifier.onboardingScreenCard(cornerRadius: Dp = 20.dp): Modifier {
    val shape = RoundedCornerShape(cornerRadius)
    return shadow(
            elevation = 8.dp,
            shape = shape,
            ambientColor = Color.Black.copy(alpha = 0.08f),
            spotColor = Color.Black.copy(alpha = 0.08f),
        )
        .onboardingHairlineCard(cornerRadius = cornerRadius)
}

internal fun Modifier.solidShadow(shape: Shape): Modifier =
    shadow(
        elevation = 3.dp,
        shape = shape,
        ambientColor = Color.Black.copy(alpha = 0.14f),
        spotColor = Color.Black.copy(alpha = 0.14f),
    )

/** Miniature Total Balance heading from Home, keeping final width stable while digits roll. */
@Composable
internal fun OnboardingMiniBalance(
    usd: Double,
    modifier: Modifier = Modifier,
    finalUSD: Double? = null,
) {
    val valueStyle =
        TextStyle(
            fontSize = 28.sp,
            fontWeight = FontWeight.SemiBold,
            fontFeatureSettings = "tnum",
            color = MaterialTheme.colorScheme.onSurface,
        )
    Column(
        modifier = modifier,
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        Text(
            stringResource(R.string.label_total_balance),
            fontSize = 11.sp,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Row(
            verticalAlignment = Alignment.Bottom,
            horizontalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            Box(contentAlignment = Alignment.CenterEnd) {
                Text(
                    (finalUSD ?: usd).usdFormatted(),
                    style = valueStyle,
                    modifier = Modifier.alpha(0f),
                )
                RollingDigitText(text = usd.usdFormatted(), style = valueStyle)
            }
            Text(
                stringResource(R.string.label_usd),
                fontSize = 13.sp,
                fontWeight = FontWeight.SemiBold,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.padding(bottom = 3.dp),
            )
        }
    }
}

/** Progress beam replacing page dots: fills smoothly in brand orange as pages advance. */
@Composable
internal fun OnboardingProgressBeam(
    progress: Double,
    reduceMotion: Boolean,
    modifier: Modifier = Modifier,
) {
    val animatedProgress by
        animateFloatAsState(
            targetValue = progress.toFloat().coerceIn(0f, 1f),
            animationSpec =
                tween(
                    durationMillis = if (reduceMotion) 0 else OnboardingMotion.QUICK_MS,
                    easing = EaseInOut,
                ),
            label = "onboardingProgress",
        )
    Box(
        modifier =
            modifier
                .width(120.dp)
                .height(4.dp)
                .clip(CircleShape)
                .background(MaterialTheme.colorScheme.onBackground.copy(alpha = 0.12f)),
        contentAlignment = Alignment.CenterStart,
    ) {
        Box(
            Modifier.fillMaxWidth(animatedProgress)
                .fillMaxHeight()
                .clip(CircleShape)
                .background(AppColors.BrandOrange)
        )
    }
}
