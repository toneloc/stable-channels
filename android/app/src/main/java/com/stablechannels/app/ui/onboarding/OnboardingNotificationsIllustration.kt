package com.stablechannels.app.ui.onboarding

import androidx.compose.animation.core.EaseInOut
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.TransformOrigin
import androidx.compose.ui.graphics.drawscope.rotate
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.stablechannels.app.R
import com.stablechannels.app.domain.onboarding.StabilityNotificationCopy
import com.stablechannels.app.ui.components.BalanceScaleKinematics
import com.stablechannels.app.ui.components.UnifiedBalanceLaunchView
import com.stablechannels.app.ui.settings.seed.RevealColors
import com.stablechannels.app.ui.theme.AppColors
import kotlinx.coroutines.delay

/**
 * Brand-orange bell that swings while each notification banner drops in below it; badge counts
 * delivered banners. Starts only when [isVisible] is true and resets on leave.
 */
@Composable
internal fun OnboardingNotificationsIllustration(
    isVisible: Boolean,
    reduceMotion: Boolean,
    stabilityEnabled: Boolean,
    modifier: Modifier = Modifier,
) {
    var swingTarget by remember { mutableFloatStateOf(0f) }
    var arrived by remember { mutableIntStateOf(0) }
    val copy = remember(stabilityEnabled) { StabilityNotificationCopy(stabilityEnabled) }
    val banners =
        remember(copy) {
            listOf(
                copy.receivedTitle to "$1.35 received",
                copy.sentTitle to copy.sentBody(sats = 685L, dollars = 0.53),
            )
        }

    LaunchedEffect(isVisible, reduceMotion) {
        if (!isVisible) {
            swingTarget = 0f
            arrived = 0
            return@LaunchedEffect
        }
        if (reduceMotion) {
            swingTarget = 0f
            arrived = banners.size
            return@LaunchedEffect
        }
        swingTarget = 0f
        arrived = 0
        for (index in banners.indices) {
            delay(OnboardingMotion.QUICK_MS.toLong())
            for (angle in listOf(14f, -12f, 9f, -6f, 3f, 0f)) {
                swingTarget = angle
                delay(120L)
            }
            arrived = index + 1
            delay(1000L)
        }
    }

    val shownCount = if (reduceMotion) banners.size else arrived
    val swing =
        animateFloatAsState(
            targetValue = swingTarget,
            animationSpec =
                tween(durationMillis = if (reduceMotion) 0 else 120, easing = EaseInOut),
            label = "bellSwing",
        )

    OnboardingIllustrationStage(modifier) {
        BoxWithConstraints(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
            val bellSize = if (maxHeight < 290.dp) 72.dp else 110.dp
            Column(
                modifier = Modifier.fillMaxWidth().padding(horizontal = 20.dp),
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                BellWithBadge(
                    bellSize = bellSize,
                    swing = { swing.value },
                    shownCount = shownCount,
                    reduceMotion = reduceMotion,
                )
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    banners.forEachIndexed { index, (title, body) ->
                        val shown = index < shownCount
                        val animMs = if (reduceMotion) 0 else OnboardingMotion.CALM_MS
                        val alpha =
                            animateFloatAsState(
                                if (shown) 1f else 0f,
                                tween(animMs, easing = EaseInOut),
                                label = "ba$index",
                            )
                        val offsetY =
                            animateFloatAsState(
                                if (shown) 0f else -12f,
                                tween(animMs, easing = EaseInOut),
                                label = "by$index",
                            )
                        NotificationBanner(
                            title = title,
                            message = body,
                            modifier =
                                Modifier.graphicsLayer {
                                    this.alpha = alpha.value
                                    translationY = offsetY.value.dp.toPx()
                                },
                        )
                    }
                }
            }
        }
    }
}

@Composable
private fun BellWithBadge(
    bellSize: Dp,
    swing: () -> Float,
    shownCount: Int,
    reduceMotion: Boolean,
) {
    val badgeScale =
        animateFloatAsState(
            targetValue = if (shownCount > 0) 1f else 0.01f,
            animationSpec =
                tween(durationMillis = if (reduceMotion) 0 else OnboardingMotion.QUICK_MS),
            label = "badgeScale",
        )
    Box(Modifier.size(bellSize), contentAlignment = Alignment.Center) {
        OnboardingBell(
            modifier =
                Modifier.fillMaxSize().graphicsLayer {
                    rotationZ = swing()
                    transformOrigin = TransformOrigin(0.5f, 0f)
                }
        )
        Box(
            modifier =
                Modifier.align(Alignment.TopEnd)
                    .offset(x = 4.dp, y = 6.dp)
                    .size(bellSize * 0.28f)
                    .graphicsLayer {
                        scaleX = badgeScale.value
                        scaleY = badgeScale.value
                    }
                    .solidShadow(CircleShape)
                    .clip(CircleShape)
                    .background(RevealColors.red),
            contentAlignment = Alignment.Center,
        ) {
            Text(
                "${maxOf(shownCount, 1)}",
                color = Color.White,
                fontSize = 13.sp,
                fontWeight = FontWeight.Bold,
            )
        }
    }
}

@Composable
private fun OnboardingBell(modifier: Modifier = Modifier) {
    Canvas(modifier) {
        val s = minOf(size.width, size.height)
        drawCircle(
            AppColors.BrandOrange.copy(alpha = 0.85f),
            s * 0.08f,
            Offset(s * 0.5f, s * 0.88f),
        )
        drawCircle(AppColors.BrandOrange, s * 0.06f, Offset(s * 0.5f, s * 0.1f))
        val dome =
            Path().apply {
                moveTo(s * 0.1f, s * 0.78f)
                cubicTo(s * 0.24f, s * 0.62f, s * 0.18f, s * 0.14f, s * 0.5f, s * 0.14f)
                cubicTo(s * 0.82f, s * 0.14f, s * 0.76f, s * 0.62f, s * 0.9f, s * 0.78f)
                close()
            }
        drawPath(dome, AppColors.BrandOrange)
        rotate(18f, pivot = Offset(s * 0.34f, s * 0.4f)) {
            drawRoundRect(
                Color.White.copy(alpha = 0.35f),
                Offset(s * 0.305f, s * 0.25f),
                Size(s * 0.07f, s * 0.3f),
                CornerRadius(s * 0.035f),
            )
        }
        val rimRect = Size(s * 0.88f, s * 0.12f)
        val rimTopLeft = Offset(s * 0.06f, s * 0.71f)
        val rimRadius = CornerRadius(s * 0.06f)
        drawRoundRect(AppColors.BrandOrange, rimTopLeft, rimRect, rimRadius)
        drawRoundRect(Color.Black.copy(alpha = 0.12f), rimTopLeft, rimRect, rimRadius)
    }
}

@Composable
private fun NotificationBanner(title: String, message: String, modifier: Modifier = Modifier) {
    Row(
        modifier =
            modifier
                .fillMaxWidth()
                .onboardingHairlineCard(
                    fill = MaterialTheme.colorScheme.surfaceVariant,
                    cornerRadius = 13.dp,
                )
                .padding(12.dp),
        horizontalArrangement = Arrangement.spacedBy(12.dp),
        verticalAlignment = Alignment.Top,
    ) {
        Box(
            modifier =
                Modifier.size(36.dp)
                    .clip(RoundedCornerShape(8.dp))
                    .background(AppColors.AppIconCharcoal),
            contentAlignment = Alignment.Center,
        ) {
            UnifiedBalanceLaunchView(
                isSyncComplete = true,
                size = 24.dp,
                elapsedSeconds = 0f,
                kinematics = BalanceScaleKinematics(settleDuration = 0f),
            )
        }
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                Text(
                    stringResource(R.string.app_name),
                    fontSize = 11.sp,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Spacer(Modifier.weight(1f))
                Text(
                    stringResource(R.string.onboarding_notification_time),
                    fontSize = 11.sp,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            Text(
                title,
                fontSize = 14.sp,
                fontWeight = FontWeight.SemiBold,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            Text(message, fontSize = 13.sp, maxLines = 2, overflow = TextOverflow.Ellipsis)
        }
    }
}
