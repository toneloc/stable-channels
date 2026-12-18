package com.stablechannels.app.ui.transfer

import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.HorizontalDivider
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
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import com.stablechannels.app.services.OnboardingSwapResume
import com.stablechannels.app.services.SwapAttempt
import com.stablechannels.app.services.SwapRail
import com.stablechannels.app.services.SwapState
import com.stablechannels.app.ui.components.InkButton
import com.stablechannels.app.ui.components.NeutralOutlinedButton
import com.stablechannels.app.util.usdFormatted
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import kotlinx.coroutines.delay

/**
 * A generated stablecoin "invoice", laid out like the Lightning one: banner, amount, QR, Copy / New
 * Invoice, then the details. Progress lives in History, not here.
 */
@Composable
fun StablecoinInvoiceView(
    attempt: SwapAttempt,
    rail: SwapRail?,
    createdAtSecs: Long,
    generatedRange: String?,
    onNewInvoice: () -> Unit,
) {
    val clipboard = LocalClipboardManager.current
    var isCopied by remember { mutableStateOf(false) }
    LaunchedEffect(isCopied) {
        if (isCopied) {
            delay(2000)
            isCopied = false
        }
    }
    val asset = ReceiveAsset.Stablecoin(rail ?: attempt.toRail())

    // The swap's channel only opens while this app is online.
    KeepScreenOn()

    Column(modifier = Modifier.fillMaxWidth(), horizontalAlignment = Alignment.CenterHorizontally) {
        ReceiveAssetBanner(asset)
        Spacer(Modifier.height(16.dp))

        Text(
            "${attempt.depositAmount} ${attempt.coin}",
            style = MaterialTheme.typography.headlineMedium,
            fontWeight = FontWeight.Bold,
        )
        Text(
            "on ${networkLabel(attempt.network)}",
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Text(
            "Expires: ${expiryDate(createdAtSecs)}",
            style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Spacer(Modifier.height(12.dp))

        QrWithLogo(text = attempt.depositAddress, asset = asset)

        Spacer(Modifier.height(12.dp))
        Text(
            text = attempt.depositAddress.take(12) + "..." + attempt.depositAddress.takeLast(10),
            fontFamily = FontFamily.Monospace,
            style = MaterialTheme.typography.bodySmall,
            textAlign = TextAlign.Center,
        )
        Spacer(Modifier.height(12.dp))
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            InkButton(
                onClick = {
                    clipboard.setText(AnnotatedString(attempt.depositAddress))
                    isCopied = true
                }
            ) {
                Text(if (isCopied) "Copied!" else "Copy")
            }
            NeutralOutlinedButton(onClick = onNewInvoice) { Text("New Invoice") }
        }

        Spacer(Modifier.height(20.dp))
        // Range, exchange fee, then the address (a divider only between rows that are shown).
        GroupedCard {
            generatedRange?.let {
                DetailRow("Range", it)
                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
            }
            exchangeFeeUsd(attempt.fee)?.let {
                DetailRow("Exchange fee", "≈ ${it.usdFormatted()}")
                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
            }
            CopyRow(
                label = "${attempt.network} address",
                display = attempt.depositAddress,
                monospace = true,
            )
        }
    }
}

/** Label / value row in a grouped card. */
@Composable
internal fun DetailRow(label: String, value: String) {
    Row(
        modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            label,
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.weight(1f),
        )
        Text(value, style = MaterialTheme.typography.bodyMedium, fontWeight = FontWeight.Medium)
    }
}

/**
 * Deposit QR (dark on white, as for Lightning) with the coin's logo in a white ring at its centre.
 */
@Composable
internal fun QrWithLogo(text: String, asset: ReceiveAsset) {
    val qr = remember(text) { generateLogoQRCode(text) } ?: return
    Box(contentAlignment = Alignment.Center) {
        Image(
            bitmap = qr.asImageBitmap(),
            contentDescription = "Deposit address QR code",
            modifier = Modifier.size(200.dp),
        )
        Box(
            modifier =
                Modifier.size(60.dp)
                    .background(Color.White, CircleShape)
                    .border(2.dp, Color.White, CircleShape),
            contentAlignment = Alignment.Center,
        ) {
            AssetLogo(asset, size = 46)
        }
    }
}

/** "31 Oct, 2026": the end of the window in which this payment (or its refund) is tracked. */
internal fun expiryDate(createdAtSecs: Long, locale: Locale = Locale.getDefault()): String =
    SimpleDateFormat("d MMM, yyyy", locale)
        .format(Date((createdAtSecs + OnboardingSwapResume.REFUND_WINDOW_SECS) * 1000))

/** Rebuild a rail from an attempt when the options list no longer has it (e.g. after a restart). */
private fun SwapAttempt.toRail(): SwapRail =
    SwapRail(payInAsset, coin, network, depositRisk, minMsat = 0, maxMsat = 0)

// ─── Previews ────────────────────────────────────────────────────────────────

@StablecoinPreviews
@Composable
private fun InvoiceTronPreview() {
    StablecoinPreviewSurface {
        Column(Modifier.padding(vertical = 16.dp)) {
            StablecoinInvoiceView(
                attempt = StablecoinSamples.attempt(SwapState.AWAITING_DEPOSIT),
                rail = StablecoinSamples.rails[0],
                createdAtSecs = StablecoinSamples.NOW,
                generatedRange = "$8.81 – $100.00",
                onNewInvoice = {},
            )
        }
    }
}

@StablecoinPreviews
@Composable
private fun InvoiceEthereumPreview() {
    StablecoinPreviewSurface {
        Column(Modifier.padding(vertical = 16.dp)) {
            StablecoinInvoiceView(
                attempt = StablecoinSamples.attempt(SwapState.AWAITING_DEPOSIT, ethereum = true),
                rail = StablecoinSamples.rails[4],
                createdAtSecs = StablecoinSamples.NOW,
                generatedRange = "$18.60 – $100.00",
                onNewInvoice = {},
            )
        }
    }
}
