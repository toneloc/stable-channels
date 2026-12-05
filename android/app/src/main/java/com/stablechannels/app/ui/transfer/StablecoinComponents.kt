package com.stablechannels.app.ui.transfer

import android.content.res.Configuration
import android.graphics.Bitmap
import androidx.annotation.DrawableRes
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Check
import androidx.compose.material.icons.filled.ContentCopy
import androidx.compose.material.icons.outlined.Info
import androidx.compose.material.icons.rounded.WarningAmber
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.tooling.preview.Preview
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.google.zxing.BarcodeFormat
import com.google.zxing.EncodeHintType
import com.google.zxing.qrcode.QRCodeWriter
import com.google.zxing.qrcode.decoder.ErrorCorrectionLevel
import com.stablechannels.app.R
import com.stablechannels.app.services.ChannelOpenMessages
import com.stablechannels.app.services.DepositRisk
import com.stablechannels.app.services.SwapAttempt
import com.stablechannels.app.services.SwapFee
import com.stablechannels.app.services.SwapRail
import com.stablechannels.app.services.SwapState
import com.stablechannels.app.ui.components.DoneToolbarButton
import com.stablechannels.app.ui.components.NeutralTextButton
import com.stablechannels.app.ui.theme.LocalDarkTheme
import com.stablechannels.app.ui.theme.LocalSemanticColors
import com.stablechannels.app.ui.theme.StableChannelsTheme
import kotlinx.coroutines.delay

// Shared pieces of the stablecoin onboarding screens (#391), styled like Receive / Onchain Receive.

/** Toolbar matching Receive: a leading Back pill or Done button and a centered title. */
@Composable
internal fun StablecoinToolbar(
    title: String,
    onBack: (() -> Unit)? = null,
    onDone: (() -> Unit)? = null,
) {
    Box(modifier = Modifier.fillMaxWidth().height(56.dp)) {
        if (onBack != null) {
            NeutralTextButton(
                onClick = onBack,
                modifier = Modifier.align(Alignment.CenterStart),
                colors =
                    ButtonDefaults.textButtonColors(
                        containerColor = pillColor(),
                        contentColor = MaterialTheme.colorScheme.onSurface,
                    ),
                shape = RoundedCornerShape(20.dp),
                contentPadding = PaddingValues(horizontal = 16.dp, vertical = 8.dp),
            ) {
                Text("Back", style = MaterialTheme.typography.bodyMedium)
            }
        } else if (onDone != null) {
            DoneToolbarButton(onClick = onDone, modifier = Modifier.align(Alignment.CenterStart))
        }
        Text(
            text = title,
            style = MaterialTheme.typography.titleMedium,
            fontWeight = FontWeight.Bold,
            modifier = Modifier.align(Alignment.Center),
        )
    }
}

@Composable
internal fun pillColor(): Color =
    if (LocalDarkTheme.current) MaterialTheme.colorScheme.surfaceVariant else Color(0xFFE5E5EA)

/** Brand colour of each stablecoin, used only for its small coin badge. */
internal fun coinColor(coin: String): Color =
    when (coin.uppercase()) {
        "USDT" -> Color(0xFF26A17B)
        "USDC" -> Color(0xFF2775CA)
        else -> Color(0xFF8E8E93)
    }

/** The coin's own mark (no network), e.g. for the USDT / USDC groups in the dropdown. */
@DrawableRes
internal fun coinLogoRes(coin: String): Int? =
    when (coin.uppercase()) {
        "USDT" -> R.drawable.ic_coin_usdt
        "USDC" -> R.drawable.ic_coin_usdc
        else -> null
    }

/** The coin mark with its network badge (Tron, Solana, Ethereum) for a pay-in asset. */
@DrawableRes
internal fun railLogoRes(payInAsset: String): Int? =
    when (payInAsset) {
        "USDT_TRON" -> R.drawable.ic_coin_usdt_tron
        "USDT_SOL" -> R.drawable.ic_coin_usdt_sol
        "USDT_ETH" -> R.drawable.ic_coin_usdt_eth
        "USDC_SOL" -> R.drawable.ic_coin_usdc_sol
        "USDC_ETH" -> R.drawable.ic_coin_usdc_eth
        else -> null
    }

/** Draws [res] fitted inside a [size] square (the artwork keeps its own aspect ratio). */
@Composable
private fun LogoImage(@DrawableRes res: Int, size: Int, contentDescription: String?) {
    Image(
        painter = painterResource(res),
        contentDescription = contentDescription,
        contentScale = ContentScale.Fit,
        modifier = Modifier.size(size.dp),
    )
}

/** Fallback for a coin with no artwork: a coloured circle with its symbol. */
@Composable
private fun LetterBadge(coin: String, size: Int) {
    Box(
        modifier = Modifier.size(size.dp).background(coinColor(coin), CircleShape),
        contentAlignment = Alignment.Center,
    ) {
        Text(
            text = if (coin.uppercase() == "USDT") "₮" else "$",
            color = Color.White,
            fontWeight = FontWeight.Bold,
            fontSize = (size * 0.5f).sp,
        )
    }
}

@Composable
internal fun CoinBadge(coin: String, size: Int = 36) {
    val res = coinLogoRes(coin)
    if (res != null) LogoImage(res, size, contentDescription = coin) else LetterBadge(coin, size)
}

/** A stablecoin rail's logo: coin + network badge, or the plain coin mark if none matches. */
@Composable
internal fun StablecoinLogo(payInAsset: String, coin: String, size: Int = 36) {
    val res = railLogoRes(payInAsset)
    if (res != null) LogoImage(res, size, contentDescription = null) else CoinBadge(coin, size)
}

/** Logo for a receive option, drawn everywhere one appears (dropdown, QR centre, History). */
@Composable
internal fun AssetLogo(asset: ReceiveAsset, size: Int = 36) {
    when (asset) {
        ReceiveAsset.Lightning ->
            LogoImage(R.drawable.ic_coin_btc, size, contentDescription = "BTC")
        is ReceiveAsset.Stablecoin -> StablecoinLogo(asset.rail.asset, asset.rail.coin, size)
    }
}

/**
 * Banner at the top of Receive for the chosen asset. Lightning keeps the existing activation note;
 * a stablecoin gets a short lost-funds warning that names its network and token standard.
 */
@Composable
internal fun ReceiveAssetBanner(asset: ReceiveAsset) {
    when (asset) {
        ReceiveAsset.Lightning ->
            Surface(
                color = MaterialTheme.colorScheme.primaryContainer,
                shape = RoundedCornerShape(12.dp),
                modifier = Modifier.fillMaxWidth(),
            ) {
                Text(
                    ChannelOpenMessages.ACTIVATE,
                    modifier = Modifier.padding(12.dp),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onPrimaryContainer,
                )
            }
        is ReceiveAsset.Stablecoin -> {
            // One short line: the coin and its token standard is what the sender has to match.
            // The card is red for 0x (ERC-20) addresses, amber otherwise.
            val rail = asset.rail
            StablecoinNoticeCard(text = stablecoinBannerText(rail), risk = rail.depositRisk)
        }
    }
}

/** "Send only USDT (TRC-20)": the network's token standard, or its name if it has none. */
internal fun stablecoinBannerText(rail: SwapRail): String =
    "Send only ${rail.coin} (${tokenStandard(rail.network) ?: rail.network})"

/** Compact lost-funds warning: amber for single-network addresses, red for 0x addresses. */
@Composable
internal fun StablecoinNoticeCard(text: String, risk: DepositRisk) {
    val semantic = LocalSemanticColors.current
    val accent = if (risk == DepositRisk.CHAIN_AMBIGUOUS) semantic.error else semantic.warning
    Surface(
        color = accent.copy(alpha = if (LocalDarkTheme.current) 0.16f else 0.10f),
        shape = RoundedCornerShape(12.dp),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Row(modifier = Modifier.padding(12.dp), verticalAlignment = Alignment.Top) {
            Icon(
                imageVector = Icons.Rounded.WarningAmber,
                contentDescription = null,
                tint = accent,
                modifier = Modifier.size(18.dp),
            )
            Spacer(Modifier.width(8.dp))
            Text(text = text, style = MaterialTheme.typography.bodySmall)
        }
    }
}

/**
 * QR with the highest error correction, so the coin logo drawn over its centre (about a fifth of
 * the width) never stops it scanning. Dark modules on white, like the Lightning invoice QR.
 */
internal fun generateLogoQRCode(text: String, size: Int = 512): Bitmap? =
    try {
        val hints = mapOf(EncodeHintType.ERROR_CORRECTION to ErrorCorrectionLevel.H)
        val matrix = QRCodeWriter().encode(text, BarcodeFormat.QR_CODE, size, size, hints)
        val pixels = IntArray(size * size)
        for (y in 0 until size) {
            for (x in 0 until size) {
                pixels[y * size + x] =
                    if (matrix.get(x, y)) android.graphics.Color.BLACK
                    else android.graphics.Color.WHITE
            }
        }
        Bitmap.createBitmap(pixels, size, size, Bitmap.Config.ARGB_8888)
    } catch (_: Exception) {
        null
    }

/**
 * A tap-to-copy row in the Onchain Receive style. [copyValue] is exactly what lands on the
 * clipboard (the amount row copies only the number, never "9.81 USDT").
 */
@Composable
internal fun CopyRow(
    label: String,
    display: String,
    copyValue: String = display,
    monospace: Boolean = false,
    trailing: String? = null,
) {
    val clipboard = LocalClipboardManager.current
    var copied by remember { mutableStateOf(false) }
    LaunchedEffect(copied) {
        if (copied) {
            delay(2000)
            copied = false
        }
    }
    val success = LocalSemanticColors.current.success
    Row(
        modifier =
            Modifier.fillMaxWidth()
                .clickable {
                    clipboard.setText(AnnotatedString(copyValue))
                    copied = true
                }
                .padding(horizontal = 16.dp, vertical = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text = if (copied) "$label copied" else label,
                style = MaterialTheme.typography.labelSmall,
                color = if (copied) success else MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Spacer(Modifier.height(2.dp))
            Row(verticalAlignment = Alignment.Bottom) {
                Text(
                    text = display,
                    style =
                        if (monospace) MaterialTheme.typography.bodySmall
                        else MaterialTheme.typography.bodyLarge,
                    fontFamily = if (monospace) FontFamily.Monospace else null,
                    fontWeight = if (monospace) null else FontWeight.SemiBold,
                )
                if (trailing != null) {
                    Spacer(Modifier.width(4.dp))
                    Text(
                        text = trailing,
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
        }
        Spacer(Modifier.width(12.dp))
        Icon(
            imageVector = if (copied) Icons.Default.Check else Icons.Default.ContentCopy,
            contentDescription = "Copy $label",
            tint = if (copied) success else MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.size(20.dp),
        )
    }
}

/** Rounded grouped card (systemGray6), the container used for copy rows and choices. */
@Composable
internal fun GroupedCard(modifier: Modifier = Modifier, content: @Composable () -> Unit) {
    Surface(
        color = MaterialTheme.colorScheme.surfaceVariant,
        shape = RoundedCornerShape(12.dp),
        modifier = modifier.fillMaxWidth(),
    ) {
        Column { content() }
    }
}

/** A quiet informational line with an info icon. */
@Composable
internal fun InfoNote(text: String, modifier: Modifier = Modifier) {
    Row(modifier = modifier.fillMaxWidth(), verticalAlignment = Alignment.Top) {
        Icon(
            imageVector = Icons.Outlined.Info,
            contentDescription = null,
            tint = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.size(16.dp).padding(top = 1.dp),
        )
        Spacer(Modifier.width(8.dp))
        Text(
            text = text,
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

/** Keep the display on while this is shown: the JIT channel only opens while the app is open. */
@Composable
internal fun KeepScreenOn() {
    val view = LocalView.current
    DisposableEffect(view) {
        view.keepScreenOn = true
        onDispose { view.keepScreenOn = false }
    }
}

/** "09:41" for a deadline [secondsLeft] away. */
internal fun countdownText(secondsLeft: Long): String {
    val s = secondsLeft.coerceAtLeast(0)
    return "%02d:%02d".format(s / 60, s % 60)
}

/**
 * The exchange's fee in USD: what the deposit is worth minus what reaches the wallet. Null when the
 * server sent no fee (status responses never do) or the values don't make a positive fee.
 */
internal fun exchangeFeeUsd(fee: SwapFee?): Double? {
    val payIn = fee?.payInUsd?.toBigDecimalOrNull() ?: return null
    val payout = fee.payoutUsd.toBigDecimalOrNull() ?: return null
    return (payIn - payout).takeIf { it.signum() > 0 }?.toDouble()
}

/** USD value of [msat] at [btcPrice], or null before a price is known. */
internal fun msatToUsd(msat: Long, btcPrice: Double): Double? =
    if (btcPrice > 0) msat / 1000.0 / 100_000_000.0 * btcPrice else null

// ─── Previews ────────────────────────────────────────────────────────────────

@Preview(name = "Light", showBackground = true, backgroundColor = 0xFFFFFFFF, heightDp = 900)
@Preview(
    name = "Dark",
    showBackground = true,
    backgroundColor = 0xFF000000,
    heightDp = 900,
    uiMode = Configuration.UI_MODE_NIGHT_YES,
)
internal annotation class StablecoinPreviews

/** Previews in the app theme on the Receive sheet's black/white background. */
@Composable
internal fun StablecoinPreviewSurface(content: @Composable () -> Unit) {
    StableChannelsTheme {
        Surface(color = if (LocalDarkTheme.current) Color.Black else Color.White) {
            Box(Modifier.padding(horizontal = 24.dp)) { content() }
        }
    }
}

/** Realistic sample data for previews and screenshots. */
internal object StablecoinSamples {
    const val NOW = 1_800_000_000L

    val rails =
        listOf(
            SwapRail("USDT_TRON", "USDT", "Tron", DepositRisk.ASSET_ONLY, 10_611_000, 983_382_000),
            SwapRail("USDT_SOL", "USDT", "Solana", DepositRisk.ASSET_ONLY, 3_243_000, 983_382_000),
            SwapRail(
                "USDT_ETH",
                "USDT",
                "Ethereum",
                DepositRisk.CHAIN_AMBIGUOUS,
                22_401_000,
                983_382_000,
            ),
            SwapRail("USDC_SOL", "USDC", "Solana", DepositRisk.ASSET_ONLY, 2_948_000, 982_578_000),
            SwapRail(
                "USDC_ETH",
                "USDC",
                "Ethereum",
                DepositRisk.CHAIN_AMBIGUOUS,
                22_401_000,
                982_578_000,
            ),
        )

    fun attempt(
        state: SwapState,
        reason: String? = null,
        refundAddress: String? = null,
        ethereum: Boolean = false,
    ) =
        SwapAttempt(
            paymentHash = "9f2c".repeat(16),
            payInAsset = if (ethereum) "USDC_ETH" else "USDT_TRON",
            coin = if (ethereum) "USDC" else "USDT",
            network = if (ethereum) "Ethereum" else "Tron",
            amountMsat = 30_120_000,
            providerOrderId = "LS7Q2K9X",
            depositAddress =
                if (ethereum) "0x8C3fA1b2E4d5F6a7B8c9D0e1F2a3B4c5D6e7F8A9"
                else "TJYeasTPa6gpEEfYqZr8sb9UzW1qG6zRo1",
            depositAmount = "25.48",
            depositMemo = null,
            depositRisk = if (ethereum) DepositRisk.CHAIN_AMBIGUOUS else DepositRisk.ASSET_ONLY,
            networkWarningTitle = "Wrong currency or network = lost funds",
            networkWarning =
                if (ethereum)
                    "Be sure you are sending exactly 25.48 USDC on the Ethereum network. This 0x " +
                        "address also exists on other EVM networks: if you send the wrong " +
                        "currency or send on the wrong network, your funds will be lost!"
                else
                    "Be sure you are sending exactly 25.48 USDT on the Tron network. This " +
                        "address only accepts USDT on Tron: if you send any other currency, " +
                        "your funds will be lost!",
            state = state,
            stateReason = reason,
            expiresAt = NOW + 581,
            settled = false,
            refundAddress = refundAddress,
            fee = SwapFee("25.48", "24.95"),
        )

    const val REFUND_ADDRESS = "TNPeeaaFB7K9cmo4uQpcU32zGK8G1NYqeL"
}
