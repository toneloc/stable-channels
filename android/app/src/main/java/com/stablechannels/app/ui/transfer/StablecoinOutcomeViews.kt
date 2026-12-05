package com.stablechannels.app.ui.transfer

import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import com.stablechannels.app.services.SwapAttempt

// Refund pieces of a stablecoin swap (#391), shown in its History details when the exchange
// reports refund_required.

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

/** Refund address entry with a per-network placeholder and a Paste shortcut. */
@Composable
internal fun RefundAddressField(
    attempt: SwapAttempt,
    address: String,
    onAddressChange: (String) -> Unit,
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
