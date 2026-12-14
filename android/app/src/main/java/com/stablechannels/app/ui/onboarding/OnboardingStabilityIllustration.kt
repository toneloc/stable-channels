package com.stablechannels.app.ui.onboarding

import androidx.compose.animation.core.EaseInOut
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.CurrencyBitcoin
import androidx.compose.material.icons.filled.Shield
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.shadow
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.stablechannels.app.R
import com.stablechannels.app.ui.home.balancebar.BalanceBarHeader
import com.stablechannels.app.ui.home.balancebar.BalanceBarTradeCalculator
import com.stablechannels.app.ui.settings.seed.RevealColors
import com.stablechannels.app.ui.theme.LocalSemanticColors
import kotlin.math.roundToInt
import kotlinx.coroutines.delay

private const val STABILITY_BALANCE_USD = 86.47
private const val START_FRACTION = 0.3f
private const val END_FRACTION = 0.7f
private val BAR_WIDTH = 248.dp
private val BAR_HEIGHT = 20.dp

/** Home balance and stability bar: thumb slides from 30% to 70% USD once when shown. */
@Composable
internal fun OnboardingStabilityIllustration(
    isVisible: Boolean,
    reduceMotion: Boolean,
    modifier: Modifier = Modifier,
) {
    var targetFraction by remember {
        mutableFloatStateOf(if (reduceMotion) END_FRACTION else START_FRACTION)
    }
    LaunchedEffect(isVisible, reduceMotion) {
        if (!isVisible) {
            targetFraction = if (reduceMotion) END_FRACTION else START_FRACTION
            return@LaunchedEffect
        }
        if (reduceMotion) {
            targetFraction = END_FRACTION
            return@LaunchedEffect
        }
        targetFraction = START_FRACTION
        delay(OnboardingMotion.CALM_MS.toLong())
        targetFraction = END_FRACTION
    }

    val fraction by
        animateFloatAsState(
            targetValue = targetFraction,
            animationSpec =
                tween(
                    durationMillis = if (reduceMotion) 0 else OnboardingMotion.CALM_MS,
                    easing = EaseInOut,
                ),
            label = "stabilityFraction",
        )
    val usdPct = (fraction * 100f).roundToInt()
    val btcPct = 100 - usdPct
    val semantics = LocalSemanticColors.current

    OnboardingIllustrationStage(modifier) {
        Column(
            modifier =
                Modifier.padding(20.dp)
                    .onboardingScreenCard()
                    .padding(horizontal = 24.dp, vertical = 20.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(20.dp),
        ) {
            OnboardingMiniBalance(usd = STABILITY_BALANCE_USD)
            Column(
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                BalanceBarHeader(
                    usdPct = usdPct,
                    btcPct = btcPct,
                    atSellLimit = false,
                    maxSellUSD = 0.0,
                    showConversion = true,
                    showDepositPrompt = false,
                    stableColor = semantics.usdStable,
                    nativeColor = semantics.btcNative,
                )
                StabilitySplitBar(fraction = fraction)
                SideLabels()
            }
        }
    }
}

@Composable
private fun StabilitySplitBar(fraction: Float) {
    val thumbDiameter = BalanceBarTradeCalculator.DEFAULT_THUMB_DIAMETER
    val thumbX =
        BalanceBarTradeCalculator.calculateThumbPosition(
            fraction = fraction,
            barWidth = BAR_WIDTH.value,
            thumbDiameter = thumbDiameter,
        )
    Box(
        modifier = Modifier.width(BAR_WIDTH).height(thumbDiameter.dp),
        contentAlignment = Alignment.CenterStart,
    ) {
        Box(
            modifier =
                Modifier.width(BAR_WIDTH)
                    .height(BAR_HEIGHT)
                    .clip(RoundedCornerShape(8.dp))
                    .background(RevealColors.orange.copy(alpha = 0.85f))
        ) {
            Box(
                Modifier.width(thumbX.dp)
                    .fillMaxHeight()
                    .background(RevealColors.green.copy(alpha = 0.85f))
            )
        }
        Box(
            modifier =
                Modifier.offset(x = (thumbX - thumbDiameter / 2f).dp)
                    .size(thumbDiameter.dp)
                    .shadow(4.dp, CircleShape, ambientColor = Color.Black.copy(alpha = 0.16f))
                    .clip(CircleShape)
                    .background(Color.White)
                    .border(1.dp, Color.Black.copy(alpha = 0.08f), CircleShape)
        )
    }
}

@Composable
private fun SideLabels() {
    Row(modifier = Modifier.width(BAR_WIDTH), verticalAlignment = Alignment.CenterVertically) {
        Row(
            horizontalArrangement = Arrangement.spacedBy(4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Icon(Icons.Filled.Shield, null, Modifier.size(14.dp), tint = RevealColors.green)
            Text(
                stringResource(R.string.label_usd),
                fontSize = 12.sp,
                fontWeight = FontWeight.SemiBold,
                color = RevealColors.green,
            )
        }
        Spacer(Modifier.weight(1f))
        Row(
            horizontalArrangement = Arrangement.spacedBy(4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                stringResource(R.string.label_btc),
                fontSize = 12.sp,
                fontWeight = FontWeight.SemiBold,
                color = RevealColors.orange,
            )
            Icon(
                Icons.Filled.CurrencyBitcoin,
                null,
                Modifier.size(14.dp),
                tint = RevealColors.orange,
            )
        }
    }
}
