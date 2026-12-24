package com.stablechannels.app.ui.collateral

import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.EaseOut
import androidx.compose.animation.core.tween
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import com.stablechannels.app.R
import com.stablechannels.app.domain.ChannelSides
import com.stablechannels.app.domain.collateral.ChannelLiquidityLayout
import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.ui.components.rememberReduceMotion
import com.stablechannels.app.ui.theme.LocalDarkTheme
import com.stablechannels.app.util.usdFormatted

private val UserFill = Color(0xFF00A3E0)

/** Channel liquidity split between the user side and the provider side. */
@Composable
fun ChannelLiquidityBar(
    sides: ChannelSides,
    userShare: Double,
    price: Double,
    modifier: Modifier = Modifier,
) {
    val providerFill = if (LocalDarkTheme.current) Color(0xFF5E5CE6) else Color(0xFF5856D6)
    val reduceMotion = rememberReduceMotion()
    val reveal = remember { Animatable(0f) }
    LaunchedEffect(Unit) {
        if (reduceMotion) reveal.snapTo(1f)
        else reveal.animateTo(1f, tween(600, delayMillis = 150, easing = EaseOut))
    }
    val shape = RoundedCornerShape(4.dp)

    Column(
        modifier = modifier.fillMaxWidth().semantics(mergeDescendants = true) {},
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        // Each side grows from its own edge and they meet at the split.
        BoxWithConstraints(
            Modifier.fillMaxWidth()
                .height(12.dp)
                .clip(shape)
                .border(0.5.dp, MaterialTheme.colorScheme.onSurface.copy(alpha = 0.08f), shape)
        ) {
            val layout = ChannelLiquidityLayout.of(maxWidth.value, userShare)
            Box(
                Modifier.align(Alignment.CenterStart)
                    .width((layout.userWidth * reveal.value).dp)
                    .fillMaxHeight()
                    .background(UserFill)
            )
            Box(
                Modifier.align(Alignment.CenterEnd)
                    .width((layout.providerWidth * reveal.value).dp)
                    .fillMaxHeight()
                    .background(providerFill)
            )
        }
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
            SideSummary(
                title = stringResource(R.string.label_your_side),
                sats = sides.userSats,
                price = price,
                swatch = UserFill,
                alignment = Alignment.Start,
            )
            SideSummary(
                title = stringResource(R.string.label_provider_side),
                sats = sides.providerSats,
                price = price,
                swatch = providerFill,
                alignment = Alignment.End,
            )
        }
    }
}

@Composable
private fun SideSummary(
    title: String,
    sats: Long,
    price: Double,
    swatch: Color,
    alignment: Alignment.Horizontal,
) {
    val secondary = MaterialTheme.colorScheme.onSurfaceVariant
    val dot: @Composable () -> Unit = {
        Box(Modifier.size(6.dp).background(swatch, RoundedCornerShape(2.dp)))
    }
    Column(horizontalAlignment = alignment, verticalArrangement = Arrangement.spacedBy(2.dp)) {
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            if (alignment == Alignment.Start) dot()
            Text(title, style = MaterialTheme.typography.labelSmall, color = secondary)
            if (alignment == Alignment.End) dot()
        }
        Text(
            Bitcoin(sats).formatted,
            style = MaterialTheme.typography.bodySmall,
            fontWeight = FontWeight.Medium,
        )
        ChannelLiquidityLayout.usdValue(sats, price)?.let {
            Text(it.usdFormatted(), style = MaterialTheme.typography.labelSmall, color = secondary)
        }
    }
}
