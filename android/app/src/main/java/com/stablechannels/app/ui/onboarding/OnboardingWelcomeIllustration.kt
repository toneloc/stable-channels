package com.stablechannels.app.ui.onboarding

import androidx.compose.animation.core.EaseInOut
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.size
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.rotate
import androidx.compose.ui.draw.scale
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import com.stablechannels.app.ui.components.BalanceScaleKinematics
import com.stablechannels.app.ui.components.UnifiedBalanceLaunchView

private data class WelcomePiece(
    val accent: OnboardingAccent,
    val size: Dp,
    val offsetX: Dp,
    val offsetY: Dp,
    val rotation: Float,
)

private val WELCOME_PIECES =
    listOf(
        WelcomePiece(OnboardingAccent.BITCOIN_COIN, 64.dp, (-112).dp, (-96).dp, -12f),
        WelcomePiece(OnboardingAccent.LIGHTNING, 52.dp, 116.dp, (-104).dp, 10f),
        WelcomePiece(OnboardingAccent.PRICE_LINE, 40.dp, 8.dp, (-136).dp, -6f),
        WelcomePiece(OnboardingAccent.SHIELD, 52.dp, (-124).dp, 64.dp, -8f),
        WelcomePiece(OnboardingAccent.DOLLAR_COIN, 48.dp, 124.dp, 60.dp, 8f),
        WelcomePiece(OnboardingAccent.LINK, 32.dp, (-20).dp, 124.dp, 14f),
        WelcomePiece(OnboardingAccent.QR_TILE, 40.dp, 76.dp, 128.dp, 12f),
        WelcomePiece(OnboardingAccent.SPARKLE, 16.dp, (-60).dp, (-140).dp, 0f),
        WelcomePiece(OnboardingAccent.SPARKLE, 12.dp, 148.dp, (-24).dp, 0f),
        WelcomePiece(OnboardingAccent.SPARKLE, 16.dp, (-152).dp, (-8).dp, 0f),
    )

/** The official mark, level and unaltered, fading in and rising slightly when shown. */
@Composable
internal fun OnboardingMark(
    isVisible: Boolean,
    reduceMotion: Boolean,
    size: Dp = 120.dp,
    modifier: Modifier = Modifier,
) {
    val shown = isVisible || reduceMotion
    val animMs = if (reduceMotion) 0 else OnboardingMotion.CALM_MS
    val alpha =
        animateFloatAsState(if (shown) 1f else 0f, tween(animMs, easing = EaseInOut), label = "ma")
    val offsetY =
        animateFloatAsState(if (shown) 0f else 8f, tween(animMs, easing = EaseInOut), label = "my")
    UnifiedBalanceLaunchView(
        isSyncComplete = true,
        size = size,
        elapsedSeconds = 0f,
        kinematics = BalanceScaleKinematics(settleDuration = 0f),
        // Read in the draw layer, so the fade does not recompose the mark every frame.
        modifier =
            modifier.graphicsLayer {
                this.alpha = alpha.value
                translationY = offsetY.value.dp.toPx()
            },
    )
}

/** Welcome hero: the official mark at the centre surrounded by app-world accents. */
@Composable
internal fun OnboardingWelcomeHero(
    isVisible: Boolean,
    reduceMotion: Boolean,
    modifier: Modifier = Modifier,
) {
    var hasAppeared by remember { mutableStateOf(false) }
    LaunchedEffect(isVisible) { hasAppeared = isVisible }
    val shown = hasAppeared || reduceMotion

    OnboardingIllustrationStage(modifier) {
        BoxWithConstraints(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
            val canvasDp = 320.dp
            val fit = minOf(1f, minOf(maxWidth, maxHeight) / canvasDp)
            Box(
                modifier = Modifier.size(canvasDp).scale(fit),
                contentAlignment = Alignment.Center,
            ) {
                WELCOME_PIECES.forEachIndexed { index, piece ->
                    val animSpec =
                        tween<Float>(
                            durationMillis = if (reduceMotion) 0 else OnboardingMotion.QUICK_MS,
                            delayMillis = if (reduceMotion || !shown) 0 else index * 60,
                            easing = EaseInOut,
                        )
                    val pieceAlpha =
                        animateFloatAsState(if (shown) 1f else 0f, animSpec, label = "pa$index")
                    val pieceScale =
                        animateFloatAsState(if (shown) 1f else 0.6f, animSpec, label = "ps$index")
                    OnboardingAccentView(
                        accent = piece.accent,
                        size = piece.size,
                        modifier =
                            Modifier.offset(piece.offsetX, piece.offsetY)
                                .rotate(piece.rotation)
                                .graphicsLayer {
                                    scaleX = pieceScale.value
                                    scaleY = pieceScale.value
                                    alpha = pieceAlpha.value
                                },
                    )
                }
                OnboardingMark(isVisible = shown, reduceMotion = reduceMotion)
            }
        }
    }
}
