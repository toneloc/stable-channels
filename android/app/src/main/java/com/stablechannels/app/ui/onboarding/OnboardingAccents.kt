package com.stablechannels.app.ui.onboarding

import androidx.compose.animation.core.EaseInOut
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxScope
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.AttachMoney
import androidx.compose.material.icons.filled.AutoAwesome
import androidx.compose.material.icons.filled.Bolt
import androidx.compose.material.icons.filled.Check
import androidx.compose.material.icons.filled.CurrencyBitcoin
import androidx.compose.material.icons.filled.Link
import androidx.compose.material.icons.filled.Shield
import androidx.compose.material.icons.outlined.QrCode2
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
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
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.rotate
import androidx.compose.ui.draw.scale
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.stablechannels.app.R
import com.stablechannels.app.ui.settings.seed.RevealColors
import com.stablechannels.app.ui.theme.AppColors

internal enum class OnboardingAccent {
    BITCOIN_COIN,
    DOLLAR_COIN,
    LIGHTNING,
    LINK,
    SHIELD,
    PRICE_LINE,
    QR_TILE,
    SPARKLE,
}

@Composable
internal fun OnboardingAccentView(
    accent: OnboardingAccent,
    size: Dp,
    modifier: Modifier = Modifier,
) {
    when (accent) {
        OnboardingAccent.BITCOIN_COIN ->
            CoinAccent(Icons.Filled.CurrencyBitcoin, AppColors.BrandOrange, size, modifier)
        OnboardingAccent.DOLLAR_COIN ->
            CoinAccent(Icons.Filled.AttachMoney, RevealColors.green, size, modifier)
        OnboardingAccent.LIGHTNING ->
            TileAccent(Icons.Filled.Bolt, AppColors.SendBlue, size, size, modifier)
        OnboardingAccent.LINK ->
            TileAccent(Icons.Filled.Link, AppColors.ReceiveGreen, size * 1.6f, size, modifier)
        OnboardingAccent.SHIELD ->
            TileAccent(Icons.Filled.Shield, AppColors.AppIconCharcoal, size, size, modifier)
        OnboardingAccent.PRICE_LINE -> PriceLineCard(size, modifier)
        OnboardingAccent.QR_TILE ->
            AccentCard(size, modifier) {
                Icon(
                    Icons.Outlined.QrCode2,
                    contentDescription = null,
                    modifier = Modifier.size(size * 0.6f),
                    tint = MaterialTheme.colorScheme.onSurface,
                )
            }
        OnboardingAccent.SPARKLE ->
            Icon(
                Icons.Filled.AutoAwesome,
                contentDescription = null,
                modifier = modifier.size(size),
                tint = AppColors.BrandOrange,
            )
    }
}

@Composable
private fun CoinAccent(icon: ImageVector, fill: Color, size: Dp, modifier: Modifier) {
    Box(
        modifier = modifier.size(size).solidShadow(CircleShape).clip(CircleShape).background(fill),
        contentAlignment = Alignment.Center,
    ) {
        Icon(icon, null, Modifier.size(size * 0.56f), tint = Color.White)
    }
}

@Composable
private fun TileAccent(
    icon: ImageVector,
    fill: Color,
    width: Dp,
    height: Dp,
    modifier: Modifier,
) {
    val shape = RoundedCornerShape(height * 0.28f)
    Box(
        modifier = modifier.size(width, height).solidShadow(shape).clip(shape).background(fill),
        contentAlignment = Alignment.Center,
    ) {
        Icon(icon, null, Modifier.size(height * 0.54f), tint = Color.White)
    }
}

@Composable
private fun PriceLineCard(size: Dp, modifier: Modifier) {
    AccentCard(size, modifier) {
        Canvas(Modifier.size(size, size * 0.6f)) {
            val path =
                Path().apply {
                    moveTo(0f, this@Canvas.size.height * 0.8f)
                    lineTo(this@Canvas.size.width * 0.3f, this@Canvas.size.height * 0.55f)
                    lineTo(this@Canvas.size.width * 0.5f, this@Canvas.size.height * 0.65f)
                    lineTo(this@Canvas.size.width, this@Canvas.size.height * 0.15f)
                }
            drawPath(
                path = path,
                color = AppColors.TrendPositive,
                style =
                    Stroke(
                        width = 3.dp.toPx(),
                        cap = StrokeCap.Round,
                        join = StrokeJoin.Round,
                    ),
            )
        }
    }
}

@Composable
private fun AccentCard(size: Dp, modifier: Modifier, content: @Composable BoxScope.() -> Unit) {
    val shape = RoundedCornerShape(size * 0.28f)
    Box(
        modifier =
            modifier
                .solidShadow(shape)
                .onboardingHairlineCard(cornerRadius = size * 0.28f)
                .padding(size * 0.2f),
        contentAlignment = Alignment.Center,
        content = content,
    )
}

@Composable
internal fun OnboardingAccentsBox(
    first: OnboardingAccent,
    second: OnboardingAccent,
    modifier: Modifier = Modifier,
    content: @Composable BoxScope.() -> Unit,
) {
    Box(modifier) {
        content()
        OnboardingAccentView(
            accent = first,
            size = 40.dp,
            modifier = Modifier.align(Alignment.TopEnd).padding(end = 8.dp).rotate(10f),
        )
        OnboardingAccentView(
            accent = second,
            size = 32.dp,
            modifier = Modifier.align(Alignment.BottomStart).padding(start = 8.dp).rotate(-8f),
        )
    }
}

@Composable
internal fun OnboardingCreatingWallet(modifier: Modifier = Modifier) {
    val text = stringResource(R.string.onboarding_creating_wallet)
    Column(
        modifier =
            modifier.fillMaxSize().background(MaterialTheme.colorScheme.background).semantics(
                mergeDescendants = true
            ) {
                liveRegion = LiveRegionMode.Polite
            },
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(24.dp, Alignment.CenterVertically),
    ) {
        CircularProgressIndicator(Modifier.size(44.dp), color = AppColors.BrandOrange)
        Text(text, fontSize = 22.sp, fontWeight = FontWeight.SemiBold)
    }
}

@Composable
internal fun OnboardingFinishMoment(reduceMotion: Boolean, modifier: Modifier = Modifier) {
    val text = stringResource(R.string.onboarding_wallet_ready)
    var isComplete by remember { mutableStateOf(reduceMotion) }
    LaunchedEffect(reduceMotion) { isComplete = true }
    val animMs = if (reduceMotion) 0 else OnboardingMotion.CALM_MS
    val checkAlpha by
        animateFloatAsState(
            if (isComplete) 1f else 0f,
            tween(animMs, easing = EaseInOut),
            label = "a",
        )
    val checkScale by
        animateFloatAsState(
            if (isComplete) 1f else 0.92f,
            tween(animMs, easing = EaseInOut),
            label = "s",
        )
    Column(
        modifier =
            modifier.fillMaxSize().background(MaterialTheme.colorScheme.background).semantics(
                mergeDescendants = true
            ) {
                liveRegion = LiveRegionMode.Polite
            },
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(24.dp, Alignment.CenterVertically),
    ) {
        Icon(
            Icons.Filled.Check,
            contentDescription = null,
            tint = AppColors.BrandOrange,
            modifier = Modifier.size(48.dp).alpha(checkAlpha).scale(checkScale),
        )
        OnboardingProgressBeam(
            progress = if (isComplete) 1.0 else 0.0,
            reduceMotion = reduceMotion,
        )
        Text(text, fontSize = 22.sp, fontWeight = FontWeight.SemiBold)
    }
}
