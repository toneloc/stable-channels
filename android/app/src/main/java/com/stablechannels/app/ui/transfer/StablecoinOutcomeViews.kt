package com.stablechannels.app.ui.transfer

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.Undo
import androidx.compose.material.icons.rounded.CheckCircle
import androidx.compose.material.icons.rounded.HourglassBottom
import androidx.compose.material.icons.rounded.SupportAgent
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import com.stablechannels.app.services.SwapAttempt
import com.stablechannels.app.services.SwapState
import com.stablechannels.app.ui.components.InkButton
import com.stablechannels.app.ui.components.NeutralOutlinedButton
import com.stablechannels.app.ui.theme.LocalSemanticColors

/** Big round icon + title + body, the header every outcome screen shares. */
@Composable
private fun OutcomeHeader(icon: ImageVector, tint: Color, title: String, body: String) {
    Box(
        modifier = Modifier.size(72.dp).background(tint.copy(alpha = 0.14f), CircleShape),
        contentAlignment = Alignment.Center,
    ) {
        Icon(icon, contentDescription = null, tint = tint, modifier = Modifier.size(36.dp))
    }
    Spacer(Modifier.height(16.dp))
    Text(
        title,
        style = MaterialTheme.typography.titleLarge,
        fontWeight = FontWeight.Bold,
        textAlign = TextAlign.Center,
    )
    Spacer(Modifier.height(8.dp))
    Text(
        body,
        style = MaterialTheme.typography.bodyMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        textAlign = TextAlign.Center,
    )
}

@Composable
private fun OutcomeColumn(title: String, onDone: () -> Unit, content: @Composable () -> Unit) {
    Column(
        modifier =
            Modifier.fillMaxWidth()
                .navigationBarsPadding()
                .imePadding()
                .verticalScroll(rememberScrollState())
                .padding(24.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        StablecoinToolbar(title = title, onDone = onDone)
        Spacer(Modifier.height(32.dp))
        content()
    }
}

/** The deposit window closed with nothing received: nothing was charged. */
@Composable
fun StablecoinExpiredView(onStartAgain: () -> Unit, onClose: () -> Unit) {
    OutcomeColumn(title = "Pay with Stablecoins", onDone = onClose) {
        OutcomeHeader(
            icon = Icons.Rounded.HourglassBottom,
            tint = LocalSemanticColors.current.warning,
            title = "Deposit window closed",
            body =
                "No payment arrived in time, so nothing was charged. Start again to get a fresh " +
                    "deposit address.",
        )
        Spacer(Modifier.height(28.dp))
        InkButton(onClick = onStartAgain, modifier = Modifier.fillMaxWidth()) {
            Text("Start again")
        }
        Spacer(Modifier.height(8.dp))
        InfoNote(
            "Sent funds after the window closed? Don't send again — the exchange will offer a " +
                "refund here once it sees them."
        )
    }
}

/** Plain-words explanation of a refund reason (server refund_reason). */
internal fun refundReasonText(attempt: SwapAttempt): String {
    val amount = "${attempt.depositAmount} ${attempt.coin}"
    return when (attempt.stateReason) {
        "underpaid" -> "You sent less than $amount, so it couldn't be converted."
        "overpaid" -> "You sent more than $amount. The exchange only converts the exact amount."
        "late_deposit" -> "Your payment arrived after the deposit window closed."
        "underpaid_and_late" ->
            "You sent less than $amount, and it arrived after the window closed."
        "overpaid_and_late" -> "You sent more than $amount, and it arrived after the window closed."
        else -> "The exchange couldn't convert this payment."
    }
}

/** Format hint for a refund address on the deposit's own network. */
internal fun refundAddressHint(network: String): String =
    when (network) {
        "Tron" -> "Your Tron address, starting with T"
        "Ethereum" -> "Your Ethereum address, starting with 0x"
        "Solana" -> "Your Solana address"
        else -> "Your $network address"
    }

/** refund_required → form; refund_pending / refunded → status. */
@Composable
fun StablecoinRefundView(
    attempt: SwapAttempt,
    address: String,
    onAddressChange: (String) -> Unit,
    isSubmitting: Boolean,
    error: String?,
    onSubmit: () -> Unit,
    onClose: () -> Unit,
) {
    val semantic = LocalSemanticColors.current
    OutcomeColumn(title = "Refund", onDone = onClose) {
        when (attempt.state) {
            SwapState.REFUND_REQUIRED -> {
                OutcomeHeader(
                    icon = Icons.AutoMirrored.Rounded.Undo,
                    tint = semantic.warning,
                    title = "Your payment can be refunded",
                    body = refundReasonText(attempt),
                )
                Spacer(Modifier.height(24.dp))
                Text(
                    "Where should the exchange return your ${attempt.coin}?",
                    style = MaterialTheme.typography.titleSmall,
                    fontWeight = FontWeight.SemiBold,
                    modifier = Modifier.fillMaxWidth(),
                )
                Spacer(Modifier.height(8.dp))
                RefundAddressField(attempt, address, onAddressChange, onSubmit)
                Spacer(Modifier.height(8.dp))
                InfoNote(
                    "Use an address on the ${attempt.network} network that you control. Request " +
                        "your refund within 7 days. The exchange may deduct a network fee."
                )
                error?.let {
                    Spacer(Modifier.height(8.dp))
                    Text(
                        it,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.error,
                        textAlign = TextAlign.Center,
                    )
                }
                Spacer(Modifier.height(16.dp))
                InkButton(
                    onClick = onSubmit,
                    enabled = !isSubmitting && address.isNotBlank(),
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    if (isSubmitting) {
                        CircularProgressIndicator(Modifier.size(20.dp), strokeWidth = 2.dp)
                    } else {
                        Text("Request refund")
                    }
                }
            }
            SwapState.REFUND_PENDING -> {
                OutcomeHeader(
                    icon = Icons.Rounded.HourglassBottom,
                    tint = semantic.info,
                    title = "Refund on its way",
                    body =
                        "The exchange is returning your ${attempt.coin} on ${attempt.network}. " +
                            "This usually takes a few minutes.",
                )
                attempt.refundAddress?.let { RefundDestination(it) }
            }
            else -> {
                OutcomeHeader(
                    icon = Icons.Rounded.CheckCircle,
                    tint = semantic.success,
                    title = "Refund sent",
                    body = "Your ${attempt.coin} was returned on ${attempt.network}.",
                )
                attempt.refundAddress?.let { RefundDestination(it) }
                Spacer(Modifier.height(24.dp))
                InkButton(onClick = onClose, modifier = Modifier.fillMaxWidth()) { Text("Done") }
            }
        }
    }
}

@Composable
private fun RefundAddressField(
    attempt: SwapAttempt,
    address: String,
    onAddressChange: (String) -> Unit,
    onSubmit: () -> Unit,
) {
    val clipboard = LocalClipboardManager.current
    OutlinedTextField(
        value = address,
        onValueChange = { onAddressChange(it.trim()) },
        placeholder = { Text(refundAddressHint(attempt.network)) },
        singleLine = true,
        textStyle = MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace),
        keyboardOptions =
            KeyboardOptions(
                keyboardType = KeyboardType.Ascii,
                imeAction = ImeAction.Done,
                autoCorrectEnabled = false,
            ),
        trailingIcon = {
            if (address.isEmpty()) {
                TextButton(
                    onClick = { clipboard.getText()?.text?.let { onAddressChange(it.trim()) } }
                ) {
                    Text("Paste")
                }
            }
        },
        shape = RoundedCornerShape(12.dp),
        colors =
            OutlinedTextFieldDefaults.colors(
                unfocusedContainerColor = MaterialTheme.colorScheme.surfaceVariant,
                focusedContainerColor = MaterialTheme.colorScheme.surfaceVariant,
                unfocusedBorderColor = Color.Transparent,
            ),
        modifier = Modifier.fillMaxWidth(),
    )
}

@Composable
private fun RefundDestination(address: String) {
    Spacer(Modifier.height(20.dp))
    GroupedCard { CopyRow(label = "Refund address", display = address, monospace = true) }
}

/** attention / failed / unknown: calm, with the order id support needs. */
@Composable
fun StablecoinAttentionView(attempt: SwapAttempt, onClose: () -> Unit) {
    val failed = attempt.state == SwapState.FAILED
    OutcomeColumn(title = "Pay with Stablecoins", onDone = onClose) {
        OutcomeHeader(
            icon = Icons.Rounded.SupportAgent,
            tint = MaterialTheme.colorScheme.primary,
            title =
                if (failed) "The exchange couldn't finish" else "This payment needs a closer look",
            body =
                "Your funds are tracked by the exchange under the order ID below. Contact " +
                    "Stable Channels support with it and we'll sort it out.",
        )
        Spacer(Modifier.height(24.dp))
        GroupedCard {
            CopyRow(label = "Order ID", display = attempt.providerOrderId, monospace = true)
        }
        Spacer(Modifier.height(16.dp))
        NeutralOutlinedButton(onClick = onClose, modifier = Modifier.fillMaxWidth()) {
            Text("Close")
        }
    }
}

// ─── Previews ────────────────────────────────────────────────────────────────

@StablecoinPreviews
@Composable
private fun ExpiredPreview() {
    StablecoinPreviewSurface { StablecoinExpiredView(onStartAgain = {}, onClose = {}) }
}

@StablecoinPreviews
@Composable
private fun RefundRequiredPreview() {
    StablecoinPreviewSurface {
        StablecoinRefundView(
            attempt = StablecoinSamples.attempt(SwapState.REFUND_REQUIRED, reason = "underpaid"),
            address = "",
            onAddressChange = {},
            isSubmitting = false,
            error = null,
            onSubmit = {},
            onClose = {},
        )
    }
}

@StablecoinPreviews
@Composable
private fun RefundPendingPreview() {
    StablecoinPreviewSurface {
        StablecoinRefundView(
            attempt =
                StablecoinSamples.attempt(
                    SwapState.REFUND_PENDING,
                    reason = "late_deposit",
                    refundAddress = StablecoinSamples.REFUND_ADDRESS,
                ),
            address = "",
            onAddressChange = {},
            isSubmitting = false,
            error = null,
            onSubmit = {},
            onClose = {},
        )
    }
}

@StablecoinPreviews
@Composable
private fun RefundedPreview() {
    StablecoinPreviewSurface {
        StablecoinRefundView(
            attempt =
                StablecoinSamples.attempt(
                    SwapState.REFUNDED,
                    reason = "overpaid",
                    refundAddress = StablecoinSamples.REFUND_ADDRESS,
                ),
            address = "",
            onAddressChange = {},
            isSubmitting = false,
            error = null,
            onSubmit = {},
            onClose = {},
        )
    }
}

@StablecoinPreviews
@Composable
private fun AttentionPreview() {
    StablecoinPreviewSurface {
        StablecoinAttentionView(StablecoinSamples.attempt(SwapState.ATTENTION), onClose = {})
    }
}

@StablecoinPreviews
@Composable
private fun FailedPreview() {
    StablecoinPreviewSurface {
        StablecoinAttentionView(StablecoinSamples.attempt(SwapState.FAILED), onClose = {})
    }
}
