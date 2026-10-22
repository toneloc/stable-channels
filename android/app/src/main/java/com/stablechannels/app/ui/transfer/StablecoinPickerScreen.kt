package com.stablechannels.app.ui.transfer

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.IntrinsicSize
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.stablechannels.app.services.SwapRail
import com.stablechannels.app.ui.components.InkButton
import com.stablechannels.app.util.Constants
import com.stablechannels.app.util.InputSanitizer
import com.stablechannels.app.util.btcSpacedFormatted
import com.stablechannels.app.util.usdFormatted
import kotlin.math.ceil

/**
 * Step 1 of stablecoin onboarding: choose coin + network and the dollar amount to receive. The
 * amount entry and the [Constants.MAX_CHANNEL_USD] cap match the Lightning flow on Receive.
 */
@Composable
fun StablecoinPickerScreen(
    rails: List<SwapRail>,
    btcPrice: Double,
    isStarting: Boolean,
    error: String?,
    onBack: () -> Unit,
    onContinue: (rail: SwapRail, amountSats: Long) -> Unit,
    initialAmountUsd: String = "",
    initialRail: SwapRail? = null,
) {
    var amountUSD by remember { mutableStateOf(initialAmountUsd) }
    var selected by remember { mutableStateOf(initialRail ?: rails.firstOrNull()) }

    val enteredUSD = amountUSD.toDoubleOrNull() ?: 0.0
    val enteredSats =
        if (btcPrice > 0 && enteredUSD > 0) (enteredUSD / btcPrice * Constants.SATS_IN_BTC).toLong()
        else 0L
    val rail = selected
    val minSats = rail?.let { ceil(it.minMsat / 1000.0).toLong() } ?: 0L
    val maxSats = rail?.let { it.maxMsat / 1000 } ?: Long.MAX_VALUE

    val validation: String? =
        when {
            enteredSats <= 0 || rail == null -> null
            enteredUSD > Constants.MAX_CHANNEL_USD ->
                "Amount exceeds $${Constants.MAX_CHANNEL_USD.toInt()} channel limit"
            enteredSats < minSats -> {
                val minUsd = msatToUsd(rail.minMsat, btcPrice)?.let { ceil(it * 100) / 100 }
                val min = minUsd?.usdFormatted() ?: "${minSats.btcSpacedFormatted()} BTC"
                "The minimum for ${rail.coin} on ${rail.network} is $min"
            }
            enteredSats > maxSats -> "That's above the maximum for ${rail.coin} on ${rail.network}"
            else -> null
        }

    Column(
        modifier =
            Modifier.fillMaxWidth()
                .navigationBarsPadding()
                .imePadding()
                .verticalScroll(rememberScrollState())
                .padding(24.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        StablecoinToolbar(title = "Pay with Stablecoins", onBack = onBack)
        Spacer(Modifier.height(8.dp))
        Text(
            "Send USDT or USDC from any wallet or exchange. It's converted to bitcoin and opens " +
                "your Stable Channels account.",
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            textAlign = TextAlign.Center,
        )
        Spacer(Modifier.height(24.dp))

        // Coin & network, grouped by coin.
        rails
            .groupBy { it.coin }
            .forEach { (coin, coinRails) ->
                Row(
                    modifier = Modifier.fillMaxWidth().padding(bottom = 8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    CoinBadge(coin, size = 22)
                    Spacer(Modifier.width(8.dp))
                    Text(
                        coin,
                        style = MaterialTheme.typography.titleSmall,
                        fontWeight = FontWeight.Bold,
                    )
                }
                coinRails.forEach { option ->
                    RailOption(
                        rail = option,
                        btcPrice = btcPrice,
                        selected = option == selected,
                        onClick = { selected = option },
                    )
                    Spacer(Modifier.height(8.dp))
                }
                Spacer(Modifier.height(12.dp))
            }

        Text(
            "Amount to receive (USD)",
            style = MaterialTheme.typography.titleSmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Spacer(Modifier.height(12.dp))
        Row(
            horizontalArrangement = Arrangement.Center,
            verticalAlignment = Alignment.CenterVertically,
            modifier = Modifier.fillMaxWidth(),
        ) {
            Text("$", fontSize = 44.sp, fontWeight = FontWeight.Bold)
            Spacer(Modifier.width(2.dp))
            BasicTextField(
                value = amountUSD,
                onValueChange = { amountUSD = InputSanitizer.decimal(it) },
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Decimal),
                textStyle =
                    TextStyle(
                        fontSize = 44.sp,
                        fontWeight = FontWeight.Bold,
                        color = MaterialTheme.colorScheme.onSurface,
                    ),
                singleLine = true,
                cursorBrush = SolidColor(MaterialTheme.colorScheme.primary),
                modifier = Modifier.width(IntrinsicSize.Min),
                decorationBox = { inner ->
                    if (amountUSD.isEmpty()) {
                        Text(
                            "0.00",
                            fontSize = 44.sp,
                            fontWeight = FontWeight.Bold,
                            color = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.5f),
                        )
                    }
                    inner()
                },
            )
        }
        Text(
            "$${Constants.MAX_CHANNEL_USD.toInt()} Maximum",
            style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        if (enteredSats > 0) {
            Spacer(Modifier.height(4.dp))
            Text(
                "${enteredSats.btcSpacedFormatted()} BTC",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }

        (validation ?: error)?.let {
            Spacer(Modifier.height(8.dp))
            Text(
                it,
                color = MaterialTheme.colorScheme.error,
                style = MaterialTheme.typography.bodySmall,
                textAlign = TextAlign.Center,
            )
        }

        Spacer(Modifier.height(16.dp))
        InfoNote("You'll send slightly more than this amount to cover the exchange's fee.")
        Spacer(Modifier.height(16.dp))
        InkButton(
            onClick = { rail?.let { onContinue(it, enteredSats) } },
            enabled = !isStarting && rail != null && enteredSats > 0 && validation == null,
            modifier = Modifier.fillMaxWidth(),
        ) {
            if (isStarting) CircularProgressIndicator(Modifier.size(20.dp), strokeWidth = 2.dp)
            else Text("Continue")
        }
    }
}

@Composable
private fun RailOption(rail: SwapRail, btcPrice: Double, selected: Boolean, onClick: () -> Unit) {
    val minUsd = msatToUsd(rail.minMsat, btcPrice)?.let { ceil(it * 100) / 100 }
    Surface(
        onClick = onClick,
        color = MaterialTheme.colorScheme.surfaceVariant,
        shape = RoundedCornerShape(12.dp),
        border =
            if (selected) BorderStroke(2.dp, MaterialTheme.colorScheme.primary)
            else BorderStroke(2.dp, Color.Transparent),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 14.dp, vertical = 12.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            CoinBadge(rail.coin)
            Spacer(Modifier.width(12.dp))
            Column(modifier = Modifier.weight(1f)) {
                Text(
                    "${rail.coin} · ${rail.network}",
                    style = MaterialTheme.typography.bodyLarge,
                    fontWeight = FontWeight.SemiBold,
                )
                Text(
                    if (minUsd != null) "Minimum ${minUsd.usdFormatted()}"
                    else "Minimum ${(rail.minMsat / 1000).btcSpacedFormatted()} BTC",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            if (selected) {
                Icon(
                    Icons.Filled.CheckCircle,
                    contentDescription = "Selected",
                    tint = MaterialTheme.colorScheme.primary,
                )
            }
        }
    }
}

// ─── Previews ────────────────────────────────────────────────────────────────

@StablecoinPreviews
@Composable
private fun PickerPreview() {
    StablecoinPreviewSurface {
        StablecoinPickerScreen(
            rails = StablecoinSamples.rails,
            btcPrice = 83_000.0,
            isStarting = false,
            error = null,
            onBack = {},
            onContinue = { _, _ -> },
            initialAmountUsd = "25",
        )
    }
}

@StablecoinPreviews
@Composable
private fun PickerBelowMinimumPreview() {
    StablecoinPreviewSurface {
        StablecoinPickerScreen(
            rails = StablecoinSamples.rails,
            btcPrice = 83_000.0,
            isStarting = false,
            error = null,
            onBack = {},
            onContinue = { _, _ -> },
            initialAmountUsd = "5",
            initialRail = StablecoinSamples.rails[2],
        )
    }
}
