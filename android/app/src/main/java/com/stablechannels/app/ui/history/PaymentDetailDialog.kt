package com.stablechannels.app.ui.history

import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import com.stablechannels.app.domain.history.directionLabel
import com.stablechannels.app.domain.history.displayUsd
import com.stablechannels.app.domain.history.explorerTxid
import com.stablechannels.app.domain.history.isOnchain
import com.stablechannels.app.domain.history.showsConfirmations
import com.stablechannels.app.domain.history.typeLabel
import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.models.PaymentRecord
import com.stablechannels.app.ui.ConfirmationLabels
import com.stablechannels.app.ui.components.DoneButton
import com.stablechannels.app.ui.components.NeutralTextButton
import com.stablechannels.app.ui.theme.LocalDarkTheme
import com.stablechannels.app.util.abbreviatedID
import com.stablechannels.app.util.openInAppBrowser
import com.stablechannels.app.util.shortString
import com.stablechannels.app.util.usdFormatted

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun PaymentDetailBottomSheet(
    payment: PaymentRecord,
    currentPrice: Double = 0.0,
    onDismiss: () -> Unit,
) {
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
            // Header Row (Item 32: cancel button in bottomsheet, Item 12: title at center)
            Box(modifier = Modifier.fillMaxWidth().height(56.dp)) {
                NeutralTextButton(
                    onClick = onDismiss,
                    modifier = Modifier.align(Alignment.CenterStart),
                    colors =
                        ButtonDefaults.textButtonColors(
                            containerColor =
                                if (isDark) {
                                    MaterialTheme.colorScheme.surfaceVariant
                                } else {
                                    Color(0xFFE5E5EA)
                                },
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

            // Details rows in a nice rounded block matching iOS list look
            Card(
                colors =
                    CardDefaults.cardColors(
                        containerColor =
                            if (isDark) {
                                MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.5f)
                            } else {
                                Color(0xFFF2F2F7)
                            }
                    ),
                shape = RoundedCornerShape(12.dp),
                modifier = Modifier.fillMaxWidth(),
            ) {
                Column(modifier = Modifier.padding(16.dp)) {
                    DetailRow("Direction", payment.directionLabel)
                    HorizontalDivider(
                        modifier = Modifier.padding(vertical = 8.dp),
                        color = MaterialTheme.colorScheme.outlineVariant,
                    )

                    DetailRow("Type", payment.typeLabel)

                    HorizontalDivider(
                        modifier = Modifier.padding(vertical = 8.dp),
                        color = MaterialTheme.colorScheme.outlineVariant,
                    )
                    val amountStr =
                        payment.displayUsd(currentPrice)?.usdFormatted()
                            ?: Bitcoin(payment.amountSats).formatted
                    DetailRow("Amount", amountStr)

                    payment.btcPrice?.let {
                        HorizontalDivider(
                            modifier = Modifier.padding(vertical = 8.dp),
                            color = MaterialTheme.colorScheme.outlineVariant,
                        )
                        DetailRow("BTC Price", it.usdFormatted())
                    }

                    if (payment.feeMsat > 0) {
                        HorizontalDivider(
                            modifier = Modifier.padding(vertical = 8.dp),
                            color = MaterialTheme.colorScheme.outlineVariant,
                        )
                        DetailRow("Fee", Bitcoin(payment.feeMsat / 1000).formatted)
                    }

                    HorizontalDivider(
                        modifier = Modifier.padding(vertical = 8.dp),
                        color = MaterialTheme.colorScheme.outlineVariant,
                    )
                    DetailRow("Status", payment.shownStatus().label)

                    HorizontalDivider(
                        modifier = Modifier.padding(vertical = 8.dp),
                        color = MaterialTheme.colorScheme.outlineVariant,
                    )
                    DetailRow("Date", payment.date.shortString())

                    payment.paymentId?.let { pid ->
                        HorizontalDivider(
                            modifier = Modifier.padding(vertical = 8.dp),
                            color = MaterialTheme.colorScheme.outlineVariant,
                        )
                        val displayPid = pid.abbreviatedID()
                        CopyableDetailRow("Payment ID", displayPid, pid)
                    }

                    payment.explorerTxid()?.let { txid ->
                        HorizontalDivider(
                            modifier = Modifier.padding(vertical = 8.dp),
                            color = MaterialTheme.colorScheme.outlineVariant,
                        )
                        val displayTxid = txid.abbreviatedID()
                        CopyableDetailRow("TXID", displayTxid, txid)
                        val context = LocalContext.current
                        if (payment.isOnchain) {
                            NeutralTextButton(
                                onClick = {
                                    context.openInAppBrowser(
                                        "https://mempool.space/tx/${txid.substringBefore(":")}"
                                    )
                                },
                                contentPadding = PaddingValues(0.dp),
                            ) {
                                Text(
                                    "View on explorer",
                                    style = MaterialTheme.typography.labelSmall,
                                )
                            }
                        }
                    }

                    payment.address?.let { addr ->
                        HorizontalDivider(
                            modifier = Modifier.padding(vertical = 8.dp),
                            color = MaterialTheme.colorScheme.outlineVariant,
                        )
                        val displayAddr = addr.abbreviatedID()
                        CopyableDetailRow("Address", displayAddr, addr)
                    }

                    if (payment.showsConfirmations || payment.confirmations > 0) {
                        HorizontalDivider(
                            modifier = Modifier.padding(vertical = 8.dp),
                            color = MaterialTheme.colorScheme.outlineVariant,
                        )
                        DetailRow(
                            "Confirmations",
                            ConfirmationLabels.details(
                                payment.paymentType,
                                payment.status,
                                payment.confirmations,
                            ),
                        )
                    }
                }
            }

            Spacer(Modifier.height(24.dp))

            // Action Button (Item 33: button should be below and center where thumb is)
            DoneButton(onClick = onDismiss)
        }
    }
}
