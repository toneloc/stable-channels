package com.stablechannels.app.ui.trade

import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Cancel
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.stablechannels.app.AppState
import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.models.PendingTradePayment
import com.stablechannels.app.services.BuyAmountPolicy
import com.stablechannels.app.services.WalletErrorMessages
import com.stablechannels.app.ui.components.CurveProgressIndicator
import com.stablechannels.app.ui.components.DoneButton
import com.stablechannels.app.ui.components.InkButton
import com.stablechannels.app.ui.components.NeutralTextButton
import com.stablechannels.app.ui.components.OfflineBadge
import com.stablechannels.app.ui.components.PaymentResultControls
import com.stablechannels.app.ui.theme.LocalDarkTheme
import com.stablechannels.app.util.Constants
import com.stablechannels.app.util.InputSanitizer
import com.stablechannels.app.util.OfflineMessages
import com.stablechannels.app.util.btcSpacedFormatted
import com.stablechannels.app.util.usdFormatted
import java.util.Locale
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch

enum class TradeStep {
    AMOUNT,
    CONFIRM,
    DONE,
}

@Composable
fun BuyScreen(appState: AppState, prefillAmountUSD: Double = 0.0, onDismiss: () -> Unit) {
    var step by remember { mutableStateOf(TradeStep.AMOUNT) }
    var amountText by remember {
        mutableStateOf(
            if (prefillAmountUSD > 0)
                String.format(Locale.US, "%.2f", BuyAmountPolicy.maximumUsd(prefillAmountUSD))
            else ""
        )
    }
    var amountField by remember { mutableStateOf(TextFieldValue("")) }
    var error by remember { mutableStateOf<String?>(null) }
    var isExecuting by remember { mutableStateOf(false) }
    var pendingPaymentId by remember { mutableStateOf<String?>(null) }
    val scope = rememberCoroutineScope()

    val sc by appState.stableChannel.collectAsState()
    // Trading fails closed while the displayed cache is stale or quarantined.
    val btcPrice by appState.priceService.accountingPrice.collectAsState()
    val isOnline by appState.isOnline.collectAsState()
    val maxBuyUSD = BuyAmountPolicy.maximumUsd(sc.expectedUSD.amount)
    val amountUSD = amountText.toDoubleOrNull() ?: 0.0
    val feeUSD = amountUSD * Constants.STABLE_CHANNEL_TRADE_FEE_RATE
    val feeLabel =
        String.format(Locale.US, "Fee (%.0f%%)", Constants.STABLE_CHANNEL_TRADE_FEE_RATE * 100)
    val btcAmount = if (btcPrice > 0) (amountUSD - feeUSD) / btcPrice else 0.0

    Column(
        modifier =
            Modifier.fillMaxWidth()
                .navigationBarsPadding()
                .imePadding()
                .verticalScroll(rememberScrollState())
                .padding(24.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        // Top Toolbar (Cancel / Title)
        Box(modifier = Modifier.fillMaxWidth().height(56.dp)) {
            NeutralTextButton(
                onClick = onDismiss,
                modifier = Modifier.align(Alignment.CenterStart),
                colors =
                    ButtonDefaults.textButtonColors(
                        containerColor =
                            if (LocalDarkTheme.current) {
                                MaterialTheme.colorScheme.surfaceVariant
                            } else {
                                Color(0xFFE5E5EA)
                            },
                        contentColor = MaterialTheme.colorScheme.onSurface,
                    ),
                shape = androidx.compose.foundation.shape.RoundedCornerShape(20.dp),
                contentPadding = PaddingValues(horizontal = 16.dp, vertical = 8.dp),
            ) {
                Text(
                    if (step == TradeStep.DONE) "Close" else "Cancel",
                    style = MaterialTheme.typography.bodyMedium,
                )
            }
            Text(
                text = if (step == TradeStep.CONFIRM) "Review USD -> BTC" else "USD → BTC",
                style = MaterialTheme.typography.titleMedium,
                fontWeight = FontWeight.Bold,
                modifier = Modifier.align(Alignment.Center),
            )
        }
        Spacer(Modifier.height(16.dp))

        when (step) {
            TradeStep.AMOUNT -> {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(
                        "How much USD to convert to BTC?",
                        style = MaterialTheme.typography.titleSmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    NeutralTextButton(
                        onClick = {
                            amountText = String.format(Locale.US, "%.2f", maxBuyUSD)
                            error = null
                        },
                        enabled = isOnline,
                        colors =
                            ButtonDefaults.textButtonColors(
                                containerColor =
                                    if (LocalDarkTheme.current) {
                                        MaterialTheme.colorScheme.surfaceVariant
                                    } else {
                                        androidx.compose.ui.graphics.Color(0xFFE5E5EA)
                                    },
                                contentColor = MaterialTheme.colorScheme.onSurface,
                            ),
                        shape = androidx.compose.foundation.shape.RoundedCornerShape(20.dp),
                        contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                    ) {
                        Text("Max", style = MaterialTheme.typography.labelMedium)
                    }
                }
                Spacer(Modifier.height(12.dp))

                Row(
                    horizontalArrangement = Arrangement.Center,
                    verticalAlignment = Alignment.CenterVertically,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text("$", fontSize = 44.sp, fontWeight = FontWeight.Bold)
                    Spacer(Modifier.width(2.dp))
                    BasicTextField(
                        value = InputSanitizer.fieldValue(amountText, amountField),
                        onValueChange = {
                            amountField = InputSanitizer.decimalEdit(it)
                            amountText = amountField.text
                            error = null
                        },
                        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Decimal),
                        textStyle =
                            TextStyle(
                                fontSize = 44.sp,
                                fontWeight = FontWeight.Bold,
                                color = MaterialTheme.colorScheme.onSurface,
                                textAlign = TextAlign.Start,
                            ),
                        singleLine = true,
                        cursorBrush = SolidColor(MaterialTheme.colorScheme.primary),
                        modifier = Modifier.width(IntrinsicSize.Min),
                        decorationBox = { innerTextField ->
                            Box(contentAlignment = Alignment.CenterStart) {
                                if (amountText.isEmpty()) {
                                    Text(
                                        text = "0.00",
                                        style =
                                            TextStyle(
                                                fontSize = 44.sp,
                                                fontWeight = FontWeight.Bold,
                                                color =
                                                    MaterialTheme.colorScheme.onSurfaceVariant.copy(
                                                        alpha = 0.5f
                                                    ),
                                                textAlign = TextAlign.Start,
                                            ),
                                    )
                                }
                                innerTextField()
                            }
                        },
                    )
                }

                if (amountUSD > 0 && btcPrice > 0) {
                    Spacer(Modifier.height(4.dp))
                    Text(
                        "~ ${Bitcoin.fromBTC(btcAmount).formatted}",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }

                Spacer(Modifier.height(8.dp))
                if (!isOnline) {
                    OfflineBadge()
                } else {
                    Text(
                        "Max: ${maxBuyUSD.usdFormatted()}",
                        style = MaterialTheme.typography.labelSmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }

                error?.let {
                    Spacer(Modifier.height(8.dp))
                    Text(
                        it,
                        color = MaterialTheme.colorScheme.error,
                        style = MaterialTheme.typography.bodySmall,
                    )
                }

                if (isOnline && btcPrice <= 0.0) {
                    Spacer(Modifier.height(8.dp))
                    Text(
                        "A fresh BTC/USD consensus is required before trading",
                        color = MaterialTheme.colorScheme.tertiary,
                        style = MaterialTheme.typography.bodySmall,
                    )
                }

                Spacer(Modifier.height(16.dp))
                InkButton(
                    onClick = {
                        if (!BuyAmountPolicy.accepts(amountUSD, sc.expectedUSD.amount)) {
                            error = "Enter an amount between $0 and ${maxBuyUSD.usdFormatted()}"
                        } else {
                            error = null
                            step = TradeStep.CONFIRM
                        }
                    },
                    enabled = btcPrice > 0.0 && isOnline,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text("Continue")
                }
            }

            TradeStep.CONFIRM -> {
                Card(
                    colors =
                        CardDefaults.cardColors(
                            containerColor =
                                MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.5f)
                        ),
                    shape = androidx.compose.foundation.shape.RoundedCornerShape(12.dp),
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Column(modifier = Modifier.padding(16.dp)) {
                        ConfirmRow("Amount", amountUSD.usdFormatted())
                        HorizontalDivider(
                            modifier = Modifier.padding(vertical = 8.dp),
                            color = MaterialTheme.colorScheme.outlineVariant,
                        )
                        ConfirmRow(feeLabel, feeUSD.usdFormatted())
                        HorizontalDivider(
                            modifier = Modifier.padding(vertical = 8.dp),
                            color = MaterialTheme.colorScheme.outlineVariant,
                        )
                        ConfirmRow("BTC Price", btcPrice.usdFormatted())
                        HorizontalDivider(
                            modifier = Modifier.padding(vertical = 8.dp),
                            color = MaterialTheme.colorScheme.outlineVariant,
                        )
                        ConfirmRow(
                            "You receive",
                            Math.round(btcAmount * Constants.SATS_IN_BTC).btcSpacedFormatted() +
                                " BTC",
                        )
                    }
                }

                (error ?: OfflineMessages.TRADE.takeIf { !isOnline })?.let {
                    Spacer(Modifier.height(8.dp))
                    Text(
                        it,
                        color = MaterialTheme.colorScheme.error,
                        style = MaterialTheme.typography.bodySmall,
                    )
                }

                Spacer(Modifier.height(24.dp))
                InkButton(
                    onClick = {
                        if (!appState.isOnline.value) {
                            error = OfflineMessages.TRADE
                            return@InkButton
                        }
                        isExecuting = true
                        error = null
                        scope.launch(Dispatchers.IO) {
                            try {
                                appState.ensureLSPConnected()
                                val tradePrice = appState.priceService.currentAccountingPrice()
                                if (tradePrice <= 0.0) {
                                    throw Exception(
                                        "A fresh BTC/USD consensus is required before trading"
                                    )
                                }
                                val service =
                                    appState.tradeService
                                        ?: throw Exception("Trade service unavailable")
                                val result =
                                    service.executeBuy(
                                        appState.stableChannel.value,
                                        amountUSD,
                                        feeUSD,
                                        tradePrice,
                                    )
                                val awaitingResult =
                                    appState.addPendingTradePayment(
                                        result.paymentId,
                                        PendingTradePayment(
                                            newExpectedUSD = result.newExpectedUSD,
                                            price = tradePrice,
                                            tradeDbId = result.tradeDbId,
                                            action = "buy",
                                        ),
                                    )
                                pendingPaymentId = result.paymentId
                                if (awaitingResult) {
                                    appState.setStatus(
                                        String.format(
                                            Locale.US,
                                            "Order pending (fee: $%.2f)",
                                            feeUSD,
                                        )
                                    )
                                }
                                step = TradeStep.DONE
                            } catch (e: Exception) {
                                error =
                                    WalletErrorMessages.operation(
                                        e,
                                        "The trade could not start. Try again later.",
                                    )
                            }
                            isExecuting = false
                        }
                    },
                    enabled = !isExecuting && btcPrice > 0.0 && isOnline,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    if (isExecuting) CircularProgressIndicator(Modifier.size(20.dp))
                    else Text("Confirm Order")
                }
                Spacer(Modifier.height(8.dp))
                NeutralTextButton(onClick = { step = TradeStep.AMOUNT }) { Text("Back") }
            }

            TradeStep.DONE -> {
                // Signed results and definitive fee failures come from durable outcomes.
                val tradeOutcomes by appState.tradeOutcomes.collectAsState()
                val pendingTrades by appState.pendingTradePayments.collectAsState()
                val outcome = pendingPaymentId?.let { tradeOutcomes[it] }
                val isDelayed = pendingPaymentId?.let { pendingTrades[it]?.status } == "uncertain"
                // Background services commit results straight to SQLite without touching
                // the in-memory outcome map, so poll the database while the result is
                // unknown — otherwise a trade resolved while backgrounded stays "Pending".
                LaunchedEffect(pendingPaymentId) {
                    val pid = pendingPaymentId ?: return@LaunchedEffect
                    while (!appState.tradeOutcomes.value.containsKey(pid)) {
                        appState.refreshTradeOutcome(pid)
                        kotlinx.coroutines.delay(2_000)
                    }
                }
                val isConfirmed = outcome?.accepted == true
                val isRejected = outcome?.accepted == false

                if (isRejected) {
                    Icon(
                        Icons.Filled.Cancel,
                        contentDescription =
                            if (outcome?.sendFailed == true) "Failed" else "Rejected",
                        tint = Color(0xFFEF4444),
                        modifier = Modifier.size(48.dp),
                    )
                    Spacer(Modifier.height(8.dp))
                    Text(
                        if (outcome?.sendFailed == true) "Order Failed" else "Order Rejected",
                        style = MaterialTheme.typography.headlineMedium,
                    )
                    Spacer(Modifier.height(8.dp))
                    Text(
                        outcome?.message ?: "The provider could not process the trade.",
                        style = MaterialTheme.typography.bodyMedium,
                    )
                } else if (isConfirmed) {
                    Icon(
                        Icons.Filled.CheckCircle,
                        contentDescription = "Confirmed",
                        tint = Color(0xFF10B981),
                        modifier = Modifier.size(48.dp),
                    )
                    Spacer(Modifier.height(8.dp))
                    Text("Order Confirmed", style = MaterialTheme.typography.headlineMedium)
                    Spacer(Modifier.height(8.dp))
                    Text(
                        "Your order has been confirmed.",
                        style = MaterialTheme.typography.bodyMedium,
                    )
                } else {
                    CurveProgressIndicator(size = 56.dp)
                    Spacer(Modifier.height(12.dp))
                    Text(
                        if (isDelayed) "Order Result Delayed" else "Order Pending",
                        style = MaterialTheme.typography.headlineMedium,
                    )
                    Spacer(Modifier.height(8.dp))
                    Text(
                        if (isDelayed) TRADE_RESULT_DELAYED_MESSAGE
                        else
                            "Your order is being processed. Balance will update when the provider confirms the order. Do not place this order again while its result is unknown.",
                        style = MaterialTheme.typography.bodyMedium,
                    )
                }
                Spacer(Modifier.height(16.dp))
                if (PaymentResultControls.showsTradeDone(outcome)) {
                    DoneButton(onClick = onDismiss)
                }
            }
        }
    }
}

@Composable
fun ConfirmRow(label: String, value: String) {
    Row(
        modifier = Modifier.fillMaxWidth().padding(vertical = 4.dp),
        horizontalArrangement = Arrangement.SpaceBetween,
    ) {
        Text(
            label,
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Text(value, style = MaterialTheme.typography.bodyMedium, fontWeight = FontWeight.Medium)
    }
}
