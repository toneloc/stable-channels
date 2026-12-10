package com.stablechannels.app.ui.onboarding

import androidx.compose.animation.core.EaseInOut
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Link
import androidx.compose.material.icons.outlined.QrCode2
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
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.stablechannels.app.R
import com.stablechannels.app.ui.home.HomeActionButtons
import kotlinx.coroutines.delay

private const val RECEIVED_USD = 86.47

/** Home with Send/Receive above the two Receive screens; balance rolls up once when shown. */
@Composable
internal fun OnboardingAddFundsIllustration(
    isVisible: Boolean,
    reduceMotion: Boolean,
    modifier: Modifier = Modifier,
) {
    var hasArrived by remember { mutableStateOf(reduceMotion) }
    LaunchedEffect(isVisible, reduceMotion) {
        if (!isVisible) {
            hasArrived = reduceMotion
            return@LaunchedEffect
        }
        if (reduceMotion) {
            hasArrived = true
            return@LaunchedEffect
        }
        hasArrived = false
        delay(OnboardingMotion.CALM_MS.toLong())
        hasArrived = true
    }

    val animatedUsd by
        animateFloatAsState(
            targetValue = if (hasArrived) RECEIVED_USD.toFloat() else 0f,
            animationSpec =
                tween(
                    durationMillis = if (reduceMotion) 0 else OnboardingMotion.CALM_MS,
                    easing = EaseInOut,
                ),
            label = "addFundsUsd",
        )

    OnboardingIllustrationStage(modifier) {
        BoxWithConstraints(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
            val compact = maxHeight < 330.dp
            Column(
                modifier =
                    Modifier.fillMaxWidth()
                        .padding(horizontal = 20.dp, vertical = if (compact) 4.dp else 16.dp),
                verticalArrangement = Arrangement.spacedBy(if (compact) 12.dp else 18.dp),
            ) {
                Column(
                    modifier = Modifier.fillMaxWidth().onboardingScreenCard().padding(16.dp),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    OnboardingMiniBalance(
                        usd = animatedUsd.toDouble(),
                        finalUSD = RECEIVED_USD,
                    )
                    HomeActionButtons(
                        hasReadyChannel = false,
                        pulseReceive = false,
                        onSend = {},
                        onReceive = {},
                        onBuy = {},
                        onSell = {},
                    )
                }
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    ReceiveCard(
                        way = stringResource(R.string.payment_type_lightning),
                        title = stringResource(R.string.title_receive),
                        caption = stringResource(R.string.label_your_invoice),
                        showsOnchainLink = true,
                        compact = compact,
                        modifier = Modifier.weight(1f),
                    )
                    ReceiveCard(
                        way = stringResource(R.string.payment_type_on_chain),
                        title = stringResource(R.string.title_on_chain_receive),
                        caption = stringResource(R.string.label_your_address),
                        showsOnchainLink = false,
                        compact = compact,
                        modifier = Modifier.weight(1f),
                    )
                }
            }
        }
    }
}

@Composable
private fun ReceiveCard(
    way: String,
    title: String,
    caption: String,
    showsOnchainLink: Boolean,
    compact: Boolean,
    modifier: Modifier = Modifier,
) {
    Column(
        modifier = modifier,
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Text(
            way.uppercase(),
            fontSize = 11.sp,
            fontWeight = FontWeight.SemiBold,
            letterSpacing = 0.6.sp,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Column(
            modifier = Modifier.fillMaxWidth().onboardingScreenCard().padding(12.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Box(Modifier.fillMaxWidth()) {
                Text(
                    title,
                    fontSize = 11.sp,
                    fontWeight = FontWeight.SemiBold,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.align(Alignment.Center),
                )
                if (showsOnchainLink) {
                    Icon(
                        Icons.Filled.Link,
                        contentDescription = null,
                        tint = MaterialTheme.colorScheme.primary,
                        modifier = Modifier.align(Alignment.CenterEnd).size(14.dp),
                    )
                }
            }
            Icon(
                Icons.Outlined.QrCode2,
                contentDescription = null,
                modifier = Modifier.size(if (compact) 40.dp else 56.dp),
                tint = MaterialTheme.colorScheme.onSurface,
            )
            Text(
                caption,
                fontSize = 10.sp,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}
