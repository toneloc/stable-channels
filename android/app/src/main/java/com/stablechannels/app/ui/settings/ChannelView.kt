package com.stablechannels.app.ui.settings

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.dp
import androidx.lifecycle.viewModelScope
import com.stablechannels.app.AppState
import com.stablechannels.app.domain.ChannelSides
import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.services.AuditService
import com.stablechannels.app.services.ChannelOpenMessages
import com.stablechannels.app.services.EmergencyClose
import com.stablechannels.app.services.toSnapshot
import com.stablechannels.app.ui.components.NeutralOutlinedButton
import com.stablechannels.app.ui.components.NeutralTextButton
import com.stablechannels.app.ui.components.OfflineBadge
import com.stablechannels.app.util.OfflineMessages
import com.stablechannels.app.util.abbreviatedID
import com.stablechannels.app.util.openInAppBrowser
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch

@Composable
fun ChannelView(appState: AppState) {
    val sc by appState.stableChannel.collectAsState()
    val scope = rememberCoroutineScope()
    var showCloseConfirm by remember { mutableStateOf(false) }
    var showForceClose by remember { mutableStateOf(false) }
    var forceCloseInput by remember { mutableStateOf("") }

    // Observe the closing flag and channel readiness as Compose state. This screen used to read
    // the plain appState.isChannelClosing getter and derive readiness from nodeService.channels,
    // neither of which is observable — so when a close confirmed while this screen was open, the
    // flag cleared but nothing recomposed and "Closing channel..." spun until the screen was left
    // and reopened (e2e flow 09). Both flows flip at close; reading them re-reads the list.
    val isClosing by appState.isChannelClosingFlow.collectAsState()
    val hasReadyChannel by appState.hasReadyChannel.collectAsState()
    val channels = appState.nodeService.channels
    val isOnline by appState.isOnline.collectAsState()
    val lightningSats by appState.lightningBalanceSats.collectAsState()
    val hasCachedChannel = hasReadyChannel || sc.userChannelId.isNotEmpty()
    // A move spends the funding output the app's own close follows, until LDK reports the
    // splice's output (#456). The flow redraws this screen when a move starts or confirms.
    val spliceInFlight by appState.isSpliceInFlightFlow.collectAsState()
    val movePending =
        spliceInFlight || channels.firstOrNull()?.let(appState::emergencyCloseWaitsForMove) == true

    Column(modifier = Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(16.dp)) {
        if (channels.isNotEmpty() && !isClosing) {
            val ch = channels.first()
            val sides = ChannelSides.of(ch.toSnapshot())

            ChannelStatusRow(isReady = ch.isChannelReady, isOnline = isOnline)

            Spacer(Modifier.height(20.dp))

            // Capacity
            ChannelDetailRow("Capacity", Bitcoin(ch.channelValueSats.toLong()).formatted)
            Spacer(Modifier.height(16.dp))

            // Outbound
            ChannelDetailRow(
                "Outbound",
                Bitcoin(sides.userSats).formatted,
            )
            Spacer(Modifier.height(16.dp))

            // Inbound
            ChannelDetailRow(
                "Inbound",
                Bitcoin(sides.providerSats).formatted,
            )

            val reserveSats = ch.unspendablePunishmentReserve?.toLong() ?: 0L
            ChannelReserveSection(reserveSats)

            FundingTxCard(appState.fundingTxid)

            if (hasReadyChannel) {
                Spacer(Modifier.height(32.dp))
                CloseChannelButton(enabled = isOnline, onClick = { showCloseConfirm = true })
            }

            Spacer(Modifier.height(12.dp))
            ForceCloseButton(enabled = isOnline, movePending = movePending) {
                forceCloseInput = ""
                showForceClose = true
            }
        } else if (isClosing) {
            // Channel is closing — show status
            Spacer(Modifier.height(32.dp))
            Column(
                modifier = Modifier.fillMaxWidth(),
                horizontalAlignment = Alignment.CenterHorizontally,
            ) {
                CircularProgressIndicator(
                    modifier = Modifier.size(48.dp),
                    color = Color(0xFFF59E0B),
                )
                Spacer(Modifier.height(16.dp))
                Text(
                    text = "Closing channel...",
                    style = MaterialTheme.typography.titleMedium,
                    fontWeight = FontWeight.Medium,
                )
                Spacer(Modifier.height(8.dp))
                Text(
                    text = "Funds will be swept to your onchain wallet",
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            // A close that started but never finished still lists the channel.
            if (channels.isNotEmpty()) {
                Spacer(Modifier.height(32.dp))
                ForceCloseButton(enabled = isOnline, movePending = movePending) {
                    forceCloseInput = ""
                    showForceClose = true
                }
            }
        } else if (hasCachedChannel) {
            ChannelStatusRow(isReady = hasReadyChannel, isOnline = isOnline)
            Spacer(Modifier.height(20.dp))
            ChannelDetailRow("Capacity", Bitcoin(lightningSats).formatted)
            FundingTxCard(appState.fundingTxid)
            if (!isOnline) {
                Spacer(Modifier.height(32.dp))
                CloseChannelButton(enabled = false, onClick = {})
            }
        } else {
            Text(
                text = "No channel open yet",
                style = MaterialTheme.typography.bodyLarge,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Spacer(Modifier.height(8.dp))
            Text(
                text = ChannelOpenMessages.ACTIVATE,
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }

    if (showCloseConfirm) {
        AlertDialog(
            onDismissRequest = { showCloseConfirm = false },
            containerColor = MaterialTheme.colorScheme.surface,
            tonalElevation = 3.dp,
            title = { Text("Close channel") },
            text = {
                Text(
                    "This will cooperatively close the channel and return your funds to your onchain wallet after confirmation."
                )
            },
            confirmButton = {
                NeutralTextButton(
                    onClick = {
                        showCloseConfirm = false
                        appState.isChannelClosing = true
                        appState.setStatus("Closing channel...")
                        appState.prepareChannelCloseTracking(sc.userChannelId)
                        scope.launch(Dispatchers.IO) {
                            try {
                                appState.nodeService.closeChannel(sc.userChannelId, sc.counterparty)
                                appState.refreshBalances()
                            } catch (e: Exception) {
                                appState.setStatus("Close failed: ${e.message}")
                                appState.isChannelClosing = false
                            }
                        }
                    }
                ) {
                    Text("Close channel", color = MaterialTheme.colorScheme.error)
                }
            },
            dismissButton = {
                NeutralTextButton(onClick = { showCloseConfirm = false }) { Text("Cancel") }
            },
        )
    }

    val forceCloseChannel = channels.firstOrNull()
    if (showForceClose && forceCloseChannel != null) {
        AlertDialog(
            onDismissRequest = { showForceClose = false },
            containerColor = MaterialTheme.colorScheme.surface,
            tonalElevation = 3.dp,
            title = { Text("Emergency force close") },
            text = {
                Column {
                    ForceCloseWarning(
                        before = "The app first tries a normal close. ",
                        red = "If the provider is offline or the close is stuck, it force closes.",
                    )
                    Spacer(Modifier.height(8.dp))
                    ForceCloseWarning(
                        before = "After a force close, your funds move to your onchain wallet. ",
                        red = "This can take about a day.",
                    )
                    Spacer(Modifier.height(8.dp))
                    ForceCloseWarning(
                        red = "Do not uninstall the app or clear its data until the funds arrive.",
                        after = " The app needs its channel data to claim them.",
                    )
                    Spacer(Modifier.height(12.dp))
                    OutlinedTextField(
                        value = forceCloseInput,
                        onValueChange = { forceCloseInput = it },
                        label = { Text("Type ${ForceCloseConfirmation.PHRASE} to confirm") },
                        singleLine = true,
                        keyboardOptions =
                            KeyboardOptions(
                                capitalization = KeyboardCapitalization.Characters,
                                autoCorrectEnabled = false,
                            ),
                        modifier = Modifier.fillMaxWidth(),
                    )
                }
            },
            confirmButton = {
                NeutralTextButton(
                    // Coming back to the app can restore a pending move while this is open.
                    enabled =
                        isOnline &&
                            !movePending &&
                            ForceCloseConfirmation.isConfirmed(forceCloseInput),
                    onClick = {
                        showForceClose = false
                        // Read again before the close is tracked.
                        if (appState.emergencyCloseWaitsForMove(forceCloseChannel)) {
                            appState.setStatus(EmergencyClose.MOVE_PENDING)
                            return@NeutralTextButton
                        }
                        val closeStarted = appState.isChannelClosing
                        appState.isChannelClosing = true
                        appState.prepareChannelCloseTracking(forceCloseChannel.userChannelId)
                        // Not the screen's scope: leaving it must not stop a close that stops and
                        // restarts the node.
                        appState.viewModelScope.launch(Dispatchers.IO) {
                            try {
                                appState.emergencyCloseChannel(forceCloseChannel, closeStarted)
                                appState.refreshBalances()
                            } catch (e: Exception) {
                                AuditService.log(
                                    "CHANNEL_CLOSE_REQUEST_FAILED",
                                    mapOf(
                                        "user_channel_id" to forceCloseChannel.userChannelId,
                                        "error" to (e.message ?: e.javaClass.simpleName),
                                    ),
                                )
                                appState.setStatus("Close failed: ${e.message}")
                                appState.isChannelClosing = false
                            }
                        }
                    },
                ) {
                    Text("Force close")
                }
            },
            dismissButton = {
                NeutralTextButton(onClick = { showForceClose = false }) { Text("Cancel") }
            },
        )
    }
}

@Composable
private fun ChannelDetailRow(label: String, value: String) {
    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(text = label, style = MaterialTheme.typography.bodyLarge)
        Text(
            text = value,
            style = MaterialTheme.typography.bodyLarge,
            fontWeight = FontWeight.Medium,
        )
    }
}

@Composable
private fun ChannelStatusRow(isReady: Boolean, isOnline: Boolean) {
    val (label, color) =
        when {
            !isOnline -> "Offline" to Color(0xFFF59E0B)
            isReady -> "Ready" to Color(0xFF10B981)
            else -> "Pending" to Color(0xFFF59E0B)
        }
    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text("Status", style = MaterialTheme.typography.bodyLarge)
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            Surface(
                shape = MaterialTheme.shapes.small,
                color = color,
                modifier = Modifier.size(8.dp),
            ) {}
            Text(
                text = label,
                style = MaterialTheme.typography.bodyLarge,
                fontWeight = FontWeight.Medium,
                color = color,
            )
        }
    }
}

@Composable
private fun FundingTxCard(fundingTxid: String?) {
    val context = LocalContext.current
    fundingTxid?.let { txid ->
        if (txid.isNotEmpty()) {
            Spacer(Modifier.height(20.dp))
            Surface(
                shape = MaterialTheme.shapes.medium,
                tonalElevation = 1.dp,
                modifier = Modifier.fillMaxWidth(),
            ) {
                Column(modifier = Modifier.padding(16.dp)) {
                    Text(
                        text = "Funding Transaction",
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    Spacer(Modifier.height(4.dp))
                    Text(
                        text = txid.abbreviatedID(),
                        style = MaterialTheme.typography.bodyMedium,
                        fontFamily = FontFamily.Monospace,
                    )
                    Spacer(Modifier.height(8.dp))
                    NeutralTextButton(
                        onClick = {
                            context.openInAppBrowser(
                                "https://mempool.space/tx/${txid.substringBefore(":")}"
                            )
                        },
                        contentPadding = PaddingValues(0.dp),
                    ) {
                        Text("View on explorer ↗")
                    }
                }
            }
        }
    }
}

@Composable
private fun CloseChannelButton(enabled: Boolean, onClick: () -> Unit) {
    val red = Color(0xFFEF4444)
    if (!enabled) {
        Box(Modifier.fillMaxWidth(), contentAlignment = Alignment.Center) {
            OfflineBadge(info = OfflineMessages.CLOSE_CHANNEL)
        }
        Spacer(Modifier.height(12.dp))
    }
    NeutralOutlinedButton(
        onClick = onClick,
        enabled = enabled,
        modifier = Modifier.fillMaxWidth(),
        colors = ButtonDefaults.outlinedButtonColors(contentColor = red),
        border = BorderStroke(1.dp, if (enabled) red else red.copy(alpha = 0.38f)),
    ) {
        Text("Close channel")
    }
}

/** A paragraph of the force close warning with its key sentence in red. */
@Composable
private fun ForceCloseWarning(red: String, before: String = "", after: String = "") {
    val color = MaterialTheme.colorScheme.error
    Text(
        buildAnnotatedString {
            append(before)
            withStyle(SpanStyle(color = color)) { append(red) }
            append(after)
        }
    )
}

/** Shown while a channel is listed, even when it is not usable or its close is stuck (#363). */
@Composable
private fun ForceCloseButton(enabled: Boolean, movePending: Boolean, onClick: () -> Unit) {
    NeutralTextButton(
        onClick = onClick,
        enabled = enabled && !movePending,
        colors = ButtonDefaults.textButtonColors(contentColor = MaterialTheme.colorScheme.error),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Text("Emergency force close")
    }
    if (movePending) {
        Text(
            text = EmergencyClose.MOVE_PENDING,
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            textAlign = TextAlign.Center,
            modifier = Modifier.fillMaxWidth(),
        )
    }
}

@Composable
internal fun ChannelReserveSection(reserveSats: Long) {
    if (reserveSats > 0L) {
        Spacer(Modifier.height(16.dp))
        ChannelDetailRow("Channel Reserve", Bitcoin(reserveSats).formatted)
    }

    Spacer(Modifier.height(12.dp))
    Text(
        text =
            "Outbound is your spendable Lightning balance. The channel reserve and onchain commitment and anchor reserves are held in the channel until it closes.",
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
}
