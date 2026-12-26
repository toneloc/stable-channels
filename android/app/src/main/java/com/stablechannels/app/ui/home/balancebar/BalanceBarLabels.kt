package com.stablechannels.app.ui.home.balancebar

import androidx.compose.foundation.layout.*
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.CurrencyBitcoin
import androidx.compose.material.icons.filled.MonetizationOn
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.util.usdFormatted

@Composable
fun BalanceBarLabels(
    stableUSD: Double,
    nativeSats: Long,
    nativeUSD: Double,
    btcPrice: Double,
    showBtcFormat: Boolean,
    isEmpty: Boolean,
    stableColor: Color,
    nativeColor: Color,
    modifier: Modifier = Modifier,
    stableSats: Long?,
    leadingBadge: @Composable () -> Unit = {},
) =
    Box(modifier = modifier.fillMaxWidth()) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            // Left: USD label + amount
            Column {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    Icon(
                        Icons.Default.MonetizationOn,
                        contentDescription = null,
                        tint = stableColor,
                        modifier = Modifier.size(12.dp),
                    )
                    Text(
                        "USD",
                        style = MaterialTheme.typography.labelSmall,
                        fontWeight = FontWeight.Bold,
                        color = stableColor,
                    )
                }
                Text(
                    when {
                        !showBtcFormat -> stableUSD.usdFormatted()
                        stableSats != null -> Bitcoin(stableSats).formatted
                        else -> "..."
                    },
                    style = MaterialTheme.typography.labelSmall,
                    color =
                        if (btcPrice > 0 && !isEmpty) MaterialTheme.colorScheme.onSurface
                        else MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }

            // Right: BTC label + amount
            Column(horizontalAlignment = Alignment.End) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    Text(
                        "BTC",
                        style = MaterialTheme.typography.labelSmall,
                        fontWeight = FontWeight.Bold,
                        color = nativeColor,
                    )
                    Icon(
                        Icons.Default.CurrencyBitcoin,
                        contentDescription = null,
                        tint = nativeColor,
                        modifier = Modifier.size(12.dp),
                    )
                }
                Text(
                    when {
                        showBtcFormat && stableSats != null -> Bitcoin(nativeSats).formatted
                        btcPrice > 0 -> nativeUSD.usdFormatted()
                        else -> "..."
                    },
                    style = MaterialTheme.typography.labelSmall,
                    color =
                        if (btcPrice > 0 && !isEmpty) MaterialTheme.colorScheme.onSurface
                        else MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }

        // Sits in the screen margin, so it never moves the labels.
        Box(
            modifier = Modifier.align(Alignment.CenterStart).offset(x = -34.dp).size(34.dp, 32.dp),
            contentAlignment = Alignment.Center,
        ) {
            leadingBadge()
        }
    }
