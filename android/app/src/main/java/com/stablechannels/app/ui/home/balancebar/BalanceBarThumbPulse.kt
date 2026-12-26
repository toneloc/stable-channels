package com.stablechannels.app.ui.home.balancebar

import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.EaseInOut
import androidx.compose.animation.core.RepeatMode
import androidx.compose.animation.core.infiniteRepeatable
import androidx.compose.animation.core.tween
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.remember

/** The thumb's idle scale: a slow pulse while the bar can be dragged, 1 otherwise. */
@Composable
internal fun rememberThumbPulse(isActive: Boolean): Float {
    val scale = remember { Animatable(1f) }
    LaunchedEffect(isActive) {
        if (isActive) {
            scale.animateTo(
                targetValue = 1.08f,
                animationSpec =
                    infiniteRepeatable(
                        animation = tween(1500, easing = EaseInOut),
                        repeatMode = RepeatMode.Reverse,
                    ),
            )
        } else {
            scale.snapTo(1f)
        }
    }
    return scale.value
}
