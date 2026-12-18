package com.stablechannels.app.ui.history

import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.togetherWith
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import com.stablechannels.app.AppState
import com.stablechannels.app.services.OnboardingSwapError
import com.stablechannels.app.services.SwapAttempt
import com.stablechannels.app.services.SwapState
import com.stablechannels.app.services.WalletErrorMessages
import com.stablechannels.app.ui.components.DoneButton
import com.stablechannels.app.ui.components.InkButton
import com.stablechannels.app.ui.components.NeutralTextButton
import com.stablechannels.app.ui.theme.LocalDarkTheme
import com.stablechannels.app.ui.theme.LocalSemanticColors
import com.stablechannels.app.ui.transfer.RefundAddressField
import com.stablechannels.app.ui.transfer.StablecoinLogo
import com.stablechannels.app.ui.transfer.StablecoinPreviewSurface
import com.stablechannels.app.ui.transfer.StablecoinPreviews
import com.stablechannels.app.ui.transfer.StablecoinSamples
import com.stablechannels.app.ui.transfer.coinColor
import com.stablechannels.app.ui.transfer.exchangeFeeUsd
import com.stablechannels.app.util.relativeString
import com.stablechannels.app.util.shortString
import com.stablechannels.app.util.usdFormatted
import java.util.Date
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch

// Stablecoin onboarding swaps (#391) in History → Payments: one row for the swap, and a details
// sheet in the same style as Payment Details for a Lightning payment. Receive shows only the
// invoice.

/** Short status shown on the History row and in the details. */
internal fun swapStatusLabel(state: SwapState): String =
    when (state) {
        SwapState.AWAITING_DEPOSIT -> "Waiting for deposit"
        SwapState.CONFIRMING -> "Confirming"
        SwapState.EXCHANGING -> "Converting"
        SwapState.PAYING_INVOICE -> "Sending to wallet"
        SwapState.COMPLETED -> "Completed"
        SwapState.EXPIRED -> "Expired"
        SwapState.REFUND_REQUIRED -> "Refund needed"
        SwapState.REFUND_PENDING -> "Refund pending"
        SwapState.REFUNDED -> "Refunded"
        SwapState.ATTENTION -> "Needs attention"
        SwapState.FAILED -> "Failed"
        SwapState.UNKNOWN -> "Processing"
    }

@Composable
private fun swapStatusColor(state: SwapState): Color {
    val semantic = LocalSemanticColors.current
    return when (state) {
        SwapState.COMPLETED -> semantic.success
        SwapState.REFUND_REQUIRED,
        SwapState.ATTENTION,
        SwapState.FAILED -> semantic.error
        SwapState.EXPIRED,
        SwapState.REFUNDED -> MaterialTheme.colorScheme.onSurfaceVariant
        else -> semantic.warning
    }
}

/**
 * Which way the money went, for the row title and the Direction detail. Only a completed swap
 * reached this wallet; a refund goes back to the sender's own address.
 */
internal fun swapDirectionLabel(state: SwapState): String =
    when (state) {
        SwapState.COMPLETED -> "Received"
        SwapState.EXPIRED,
        SwapState.ATTENTION,
        SwapState.FAILED -> "Not received"
        SwapState.REFUND_REQUIRED,
        SwapState.REFUND_PENDING -> "Refunding"
        SwapState.REFUNDED -> "Refunded"
        else -> "Receiving"
    }

/**
 * The row amount: the full deposit (fee included), in dollars, since the stablecoin is pegged. Only
 * a completed swap added money here, so only it gets "+"; the rest show no sign.
 */
internal fun swapAmountText(attempt: SwapAttempt): String {
    val usd = (attempt.depositAmount.toDoubleOrNull() ?: 0.0).usdFormatted()
    return if (attempt.state == SwapState.COMPLETED) "+$usd" else usd
}

/** Payments-list row, styled like PaymentRow: tinted icon, title + subtitle, amount + status. */
@Composable
fun StablecoinSwapRow(
    attempt: SwapAttempt,
    createdAtSecs: Long,
    btcPrice: Double,
    onClick: () -> Unit,
) {
    Row(
        modifier =
            Modifier.fillMaxWidth()
                .clickable(onClick = onClick)
                .padding(vertical = 12.dp, horizontal = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Surface(
            shape = RoundedCornerShape(10.dp),
            color = coinColor(attempt.coin).copy(alpha = 0.12f),
            modifier = Modifier.size(48.dp),
        ) {
            Box(contentAlignment = Alignment.Center, modifier = Modifier.fillMaxSize()) {
                StablecoinLogo(
                    attempt.payInAsset,
                    attempt.coin,
                    size = if (attempt.coin == "USDC") 42 else 38,
                )
            }
        }
        Spacer(Modifier.width(12.dp))
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text = swapDirectionLabel(attempt.state),
                style = MaterialTheme.typography.bodyLarge,
                fontWeight = FontWeight.Medium,
            )
            Text(
                text =
                    "${attempt.coin} · ${attempt.network} · " +
                        Date(createdAtSecs * 1000).relativeString(),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        Column(horizontalAlignment = Alignment.End) {
            Text(
                text = swapAmountText(attempt),
                style = MaterialTheme.typography.bodyLarge,
                fontWeight = FontWeight.Medium,
                color =
                    when (attempt.state) {
                        SwapState.COMPLETED -> Color(0xFF10B981)
                        in NOT_RECEIVED -> MaterialTheme.colorScheme.onSurfaceVariant
                        else -> MaterialTheme.colorScheme.onSurface
                    },
            )
            AnimatedValueText(
                value = swapStatusLabel(attempt.state),
                color = swapStatusColor(attempt.state),
                style = MaterialTheme.typography.labelSmall,
            )
        }
    }
}

/**
 * Payment Details for a stablecoin swap, laid out like the Lightning one (Cancel, title, one
 * rounded block of rows, Done). The status crossfades when the exchange moves it on; a refund form
 * appears under the rows only when the exchange asks for an address.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun StablecoinSwapDetailSheet(appState: AppState, onDismiss: () -> Unit) {
    val session by appState.onboardingSwap.collectAsState()
    val btcPrice by appState.priceService.currentPrice.collectAsState()
    val current = session ?: return
    val attempt = current.attempt ?: return
    val scope = rememberCoroutineScope()
    var refundAddress by remember { mutableStateOf("") }
    var refundSubmitting by remember { mutableStateOf(false) }
    var refundError by remember { mutableStateOf<String?>(null) }
    val isDark = LocalDarkTheme.current

    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        shape = RoundedCornerShape(topStart = 16.dp, topEnd = 16.dp),
        containerColor = if (isDark) Color.Black else Color.White,
    ) {
        Column(
            modifier =
                Modifier.fillMaxWidth()
                    .navigationBarsPadding()
                    .verticalScroll(rememberScrollState())
                    .padding(bottom = 24.dp, start = 24.dp, end = 24.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Box(modifier = Modifier.fillMaxWidth().height(56.dp)) {
                NeutralTextButton(
                    onClick = onDismiss,
                    modifier = Modifier.align(Alignment.CenterStart),
                    colors =
                        ButtonDefaults.textButtonColors(
                            containerColor =
                                if (isDark) MaterialTheme.colorScheme.surfaceVariant
                                else Color(0xFFE5E5EA),
                            contentColor = MaterialTheme.colorScheme.onSurface,
                        ),
                    shape = RoundedCornerShape(20.dp),
                    contentPadding = PaddingValues(horizontal = 16.dp, vertical = 8.dp),
                ) {
                    Text("Cancel", style = MaterialTheme.typography.bodyMedium)
                }
                Text(
                    text = "Payment Details",
                    style = MaterialTheme.typography.titleMedium,
                    fontWeight = FontWeight.Bold,
                    modifier = Modifier.align(Alignment.Center),
                )
            }

            Spacer(Modifier.height(16.dp))
            SwapDetailsCard(attempt, current.pending.createdAt, btcPrice)

            if (attempt.state == SwapState.REFUND_REQUIRED) {
                Spacer(Modifier.height(20.dp))
                Text(
                    "Refund required. Enter your ${attempt.coin} address on ${attempt.network}.",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.fillMaxWidth(),
                )
                Spacer(Modifier.height(8.dp))
                RefundAddressField(attempt, refundAddress) {
                    refundAddress = it
                    refundError = null
                }
                refundError?.let {
                    Spacer(Modifier.height(8.dp))
                    Text(
                        it,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.error,
                        textAlign = TextAlign.Center,
                    )
                }
                Spacer(Modifier.height(12.dp))
                InkButton(
                    onClick = {
                        refundSubmitting = true
                        refundError = null
                        scope.launch(Dispatchers.IO) {
                            try {
                                appState.requestOnboardingSwapRefund(refundAddress)
                            } catch (e: OnboardingSwapError) {
                                refundError = e.message
                            } catch (e: Exception) {
                                refundError =
                                    WalletErrorMessages.operation(
                                        e,
                                        "The refund request didn't go through.",
                                    )
                            }
                            refundSubmitting = false
                        }
                    },
                    enabled = !refundSubmitting && refundAddress.isNotBlank(),
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    if (refundSubmitting) {
                        CircularProgressIndicator(Modifier.size(20.dp), strokeWidth = 2.dp)
                    } else {
                        Text("Request refund")
                    }
                }
            }

            if (attempt.state in NEEDS_SUPPORT) {
                Spacer(Modifier.height(12.dp))
                Text(
                    "Contact Stable Channels support with the Order ID above.",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    textAlign = TextAlign.Center,
                )
            }

            Spacer(Modifier.height(24.dp))
            DoneButton(onClick = onDismiss)
        }
    }
}

/** States where nothing reached this wallet: the amount is shown muted. */
private val NOT_RECEIVED =
    setOf(
        SwapState.EXPIRED,
        SwapState.ATTENTION,
        SwapState.FAILED,
        SwapState.REFUND_REQUIRED,
        SwapState.REFUND_PENDING,
        SwapState.REFUNDED,
    )

private val NEEDS_SUPPORT = setOf(SwapState.ATTENTION, SwapState.FAILED, SwapState.UNKNOWN)

/** The rows, in the same rounded block and order style as Lightning Payment Details. */
@Composable
internal fun SwapDetailsCard(attempt: SwapAttempt, createdAtSecs: Long, btcPrice: Double) {
    val isDark = LocalDarkTheme.current
    Card(
        colors =
            CardDefaults.cardColors(
                containerColor =
                    if (isDark) MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.5f)
                    else Color(0xFFF2F2F7)
            ),
        shape = RoundedCornerShape(12.dp),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(modifier = Modifier.padding(16.dp)) {
            DetailRow("Direction", swapDirectionLabel(attempt.state))
            RowDivider()
            DetailRow("Type", "${attempt.coin} · ${attempt.network}")
            RowDivider()
            DetailRow("Amount", "${attempt.depositAmount} ${attempt.coin}")
            exchangeFeeUsd(attempt.fee)?.let {
                RowDivider()
                DetailRow("Exchange fee", "≈ ${it.usdFormatted()}")
            }
            RowDivider()
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    "Status",
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                AnimatedValueText(
                    value = swapStatusLabel(attempt.state),
                    color = swapStatusColor(attempt.state),
                    style = MaterialTheme.typography.bodyMedium,
                )
            }
            RowDivider()
            DetailRow("Date", Date(createdAtSecs * 1000).shortString())
            RowDivider()
            CopyableDetailRow(
                "Order ID",
                attempt.providerOrderId,
                attempt.providerOrderId,
            )
            RowDivider()
            CopyableDetailRow(
                "Address",
                attempt.depositAddress.shortened(),
                attempt.depositAddress,
            )
            attempt.refundAddress?.let {
                RowDivider()
                CopyableDetailRow("Refund address", it.shortened(), it)
            }
        }
    }
}

@Composable
private fun RowDivider() {
    HorizontalDivider(
        modifier = Modifier.padding(vertical = 8.dp),
        color = MaterialTheme.colorScheme.outlineVariant,
    )
}

/** A value that crossfades when it changes, e.g. a status moving from Confirming to Converting. */
@Composable
private fun AnimatedValueText(
    value: String,
    color: Color,
    style: androidx.compose.ui.text.TextStyle,
) {
    AnimatedContent(
        targetState = value,
        transitionSpec = { fadeIn(tween(250)) togetherWith fadeOut(tween(250)) },
        label = "swap-status",
    ) { text ->
        Text(text, style = style, fontWeight = FontWeight.Medium, color = color)
    }
}

private fun String.shortened(): String = if (length > 16) take(8) + "..." + takeLast(8) else this

// ─── Previews ────────────────────────────────────────────────────────────────

@StablecoinPreviews
@Composable
private fun SwapRowsPreview() {
    StablecoinPreviewSurface {
        Column {
            listOf(
                    SwapState.AWAITING_DEPOSIT,
                    SwapState.EXCHANGING,
                    SwapState.COMPLETED,
                    SwapState.REFUND_REQUIRED,
                )
                .forEach {
                    StablecoinSwapRow(
                        StablecoinSamples.attempt(it),
                        createdAtSecs = System.currentTimeMillis() / 1000 - 120,
                        btcPrice = 83_000.0,
                        onClick = {},
                    )
                }
        }
    }
}

@StablecoinPreviews
@Composable
private fun SwapDetailsPreview() {
    StablecoinPreviewSurface {
        Column(Modifier.padding(vertical = 16.dp)) {
            SwapDetailsCard(
                StablecoinSamples.attempt(SwapState.EXCHANGING),
                createdAtSecs = System.currentTimeMillis() / 1000 - 120,
                btcPrice = 83_000.0,
            )
        }
    }
}
