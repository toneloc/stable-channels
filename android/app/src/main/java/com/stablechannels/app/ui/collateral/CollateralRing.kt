package com.stablechannels.app.ui.collateral

import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.EaseOut
import androidx.compose.animation.core.tween
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.size
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.drawscope.clipPath
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.rememberTextMeasurer
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import com.stablechannels.app.R
import com.stablechannels.app.domain.collateral.CollateralRingContent
import com.stablechannels.app.domain.collateral.LspCollateralHealth
import com.stablechannels.app.domain.collateral.LspCollateralStatus
import com.stablechannels.app.ui.components.rememberReduceMotion
import com.stablechannels.app.ui.theme.LocalDarkTheme
import com.stablechannels.app.ui.theme.SystemColors

@Composable
private fun healthColor(health: LspCollateralHealth): Color =
    when (health) {
        LspCollateralHealth.HEALTHY -> SystemColors.green
        LspCollateralHealth.CAUTION -> SystemColors.yellow
        LspCollateralHealth.LOW -> SystemColors.red
    }

/** Eight petal radial collateral gauge. */
@Composable
fun CollateralRing(
    status: LspCollateralStatus?,
    modifier: Modifier = Modifier,
    size: Dp = 112.dp,
    showsPercent: Boolean = true,
    animatesIn: Boolean = false,
) {
    val content = CollateralRingContent(status, showsPercent, animatesIn)
    val reduceMotion = rememberReduceMotion()
    var hasAppeared by remember { mutableStateOf(false) }
    val progress = remember { Animatable(content.fillProgress(hasAppeared = false).toFloat()) }
    val target = content.fillProgress(hasAppeared = true).toFloat()
    LaunchedEffect(target, reduceMotion) {
        val millis = if (animatesIn && !hasAppeared) 800 else 250
        hasAppeared = true
        if (reduceMotion) progress.snapTo(target)
        else progress.animateTo(target, tween(millis, easing = EaseOut))
    }

    val track =
        if (LocalDarkTheme.current) Color.White.copy(alpha = 0.11f)
        else Color.Black.copy(alpha = 0.08f)
    val fill = status?.let { healthColor(it.health) }
    val label = stringResource(R.string.a11y_collateral_ring_label)
    val value =
        if (status == null) stringResource(R.string.a11y_collateral_ring_inactive)
        else
            stringResource(
                R.string.a11y_collateral_ring_value,
                status.collateralPercent,
                stringResource(status.health.labelRes),
            )

    Box(
        modifier =
            modifier.size(size).clearAndSetSemantics {
                contentDescription = label
                stateDescription = value
            },
        contentAlignment = Alignment.Center,
    ) {
        Canvas(Modifier.size(size)) {
            val petals = radialPetalsPath(this.size, content.innerFraction)
            drawPath(petals, track)
            if (fill != null) {
                clipPath(clockwiseSectorPath(this.size, progress.value)) { drawPath(petals, fill) }
            }
        }
        // The i tells people the gauge opens the collateral details.
        if (!showsPercent) CenterText("i", size * 0.3f, FontWeight.Bold, size)
        else
            CenterText(
                content.centerText,
                size * 0.19f,
                FontWeight.Medium,
                size * 0.52f,
                dimmed = status == null,
            )
    }
}

/** A glyph sized by the ring, not the font scale, that shrinks to 75% to stay on one line. */
@Composable
private fun CenterText(
    text: String,
    fontSize: Dp,
    weight: FontWeight,
    maxWidth: Dp,
    dimmed: Boolean = false,
) {
    val color =
        if (dimmed) MaterialTheme.colorScheme.onSurfaceVariant
        else MaterialTheme.colorScheme.onSurface
    val density = LocalDensity.current
    val style =
        TextStyle(
            color = color,
            fontSize = with(density) { fontSize.toSp() },
            fontWeight = weight,
            fontFeatureSettings = "tnum",
        )
    val width = rememberTextMeasurer().measure(text, style, maxLines = 1).size.width
    val scale = with(density) { (maxWidth.toPx() / width).coerceIn(0.75f, 1f) }
    Text(text, style = style.copy(fontSize = style.fontSize * scale), maxLines = 1)
}
