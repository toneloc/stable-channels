package com.stablechannels.app.ui.home

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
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
import androidx.compose.material3.Text
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import com.stablechannels.app.AppState
import com.stablechannels.app.services.AppAccessPreferencesManager
import com.stablechannels.app.services.BiometricService
import com.stablechannels.app.services.ChannelOpenMessages
import com.stablechannels.app.services.ChannelOpenQuote
import com.stablechannels.app.ui.components.InkButton
import com.stablechannels.app.ui.components.NeutralTextButton
import com.stablechannels.app.ui.theme.LocalDarkTheme
import com.stablechannels.app.ui.theme.LocalSemanticColors
import com.stablechannels.app.ui.trade.ConfirmRow
import com.stablechannels.app.ui.transfer.findActivity
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** Review and confirm opening a channel with the whole on-chain balance (#283). */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun ChannelOpenSheet(appState: AppState, btcPrice: Double, onDismiss: () -> Unit) {
    val isDark = LocalDarkTheme.current
    val context = LocalContext.current
    val activity = context.findActivity()
    val scope = rememberCoroutineScope()
    var quote by remember { mutableStateOf<ChannelOpenQuote?>(null) }
    var quoteFailure by remember { mutableStateOf<String?>(null) }
    var isLoadingQuote by remember { mutableStateOf(true) }
    var isOpening by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<String?>(null) }

    LaunchedEffect(Unit) {
        withContext(Dispatchers.IO) {
            quote = appState.channelOpenQuote()
            if (quote == null) quoteFailure = appState.channelOpenQuoteFailure()
        }
        isLoadingQuote = false
    }

    val message =
        error
            ?: when {
                isLoadingQuote -> null
                quote == null -> quoteFailure ?: ChannelOpenMessages.NO_FEE_ESTIMATE
                quote?.belowMinimum == true -> ChannelOpenMessages.belowMinimum()
                else -> null
            }
    // The fee is shown in the sheet; a high one is a warning and the user decides.
    val feeWarning =
        if (quote?.feeHigh == true && quote?.belowMinimum == false) ChannelOpenMessages.FEE_HIGH
        else null

    ModalBottomSheet(
        onDismissRequest = { if (!isOpening) onDismiss() },
        sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        shape = RoundedCornerShape(topStart = 16.dp, topEnd = 16.dp),
        containerColor = if (isDark) Color.Black else Color.White,
    ) {
        Column(
            modifier =
                Modifier.fillMaxWidth()
                    .navigationBarsPadding()
                    .verticalScroll(rememberScrollState())
                    .padding(bottom = 24.dp, start = 24.dp, end = 24.dp)
        ) {
            Box(modifier = Modifier.fillMaxWidth().height(56.dp)) {
                NeutralTextButton(
                    onClick = onDismiss,
                    enabled = !isOpening,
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
                    text = ChannelOpenMessages.SHEET_TITLE,
                    style = MaterialTheme.typography.titleMedium,
                    fontWeight = FontWeight.Bold,
                    modifier = Modifier.align(Alignment.Center),
                )
            }
            Spacer(Modifier.height(16.dp))

            Card(
                colors =
                    CardDefaults.cardColors(
                        containerColor = MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.5f)
                    ),
                shape = RoundedCornerShape(12.dp),
                modifier = Modifier.fillMaxWidth(),
            ) {
                Column(modifier = Modifier.padding(16.dp)) {
                    ConfirmRow(
                        "From Onchain Account",
                        quote?.let { PendingAmountFormatter.amountText(it.amountSats, btcPrice) }
                            ?: "—",
                    )
                    HorizontalDivider(
                        modifier = Modifier.padding(vertical = 8.dp),
                        color = MaterialTheme.colorScheme.outlineVariant,
                    )
                    ConfirmRow(
                        "Estimated network fee",
                        quote?.let { PendingAmountFormatter.amountText(it.feeSats, btcPrice) }
                            ?: "—",
                    )
                    HorizontalDivider(
                        modifier = Modifier.padding(vertical = 8.dp),
                        color = MaterialTheme.colorScheme.outlineVariant,
                    )
                    ConfirmRow("Ready in", "Usually under an hour.")
                }
            }

            Spacer(Modifier.height(16.dp))
            ChannelOpenMessages.SHEET_NOTES.forEach { note ->
                Text(
                    note,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.padding(bottom = 8.dp),
                )
            }

            feeWarning?.let {
                Spacer(Modifier.height(4.dp))
                Text(
                    it,
                    color = LocalSemanticColors.current.warning,
                    style = MaterialTheme.typography.bodySmall,
                    modifier = Modifier.padding(bottom = 8.dp),
                )
            }

            message?.let {
                Spacer(Modifier.height(4.dp))
                Text(
                    it,
                    color = MaterialTheme.colorScheme.error,
                    style = MaterialTheme.typography.bodySmall,
                )
            }

            Spacer(Modifier.height(16.dp))
            InkButton(
                onClick = {
                    val confirmed = quote ?: return@InkButton
                    isOpening = true
                    error = null
                    scope.launch {
                        // Same gate as an on-chain send: it moves the on-chain balance.
                        if (
                            AppAccessPreferencesManager.shouldRequireAuth(context, isOnChain = true)
                        ) {
                            val authenticated =
                                activity != null &&
                                    BiometricService.authenticate(
                                        activity,
                                        "Confirm opening your account",
                                    ) == BiometricService.AuthResult.SUCCESS
                            if (!authenticated) {
                                error = "Authentication required to open an account"
                                isOpening = false
                                return@launch
                            }
                        }
                        val failure =
                            withContext(Dispatchers.IO) {
                                appState.startChannelOpen(confirmed.amountSats)
                            }
                        if (failure == null) {
                            isOpening = false
                            onDismiss()
                        } else {
                            // The balance may be what changed: show what a new try would use.
                            error = failure
                            quote = withContext(Dispatchers.IO) { appState.channelOpenQuote() }
                            isOpening = false
                        }
                    }
                },
                enabled = !isOpening && quote?.belowMinimum == false,
                modifier = Modifier.fillMaxWidth(),
            ) {
                if (isOpening || isLoadingQuote) CircularProgressIndicator(Modifier.size(20.dp))
                else Text(ChannelOpenMessages.SHEET_TITLE)
            }
        }
    }
}
