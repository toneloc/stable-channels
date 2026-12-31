package com.stablechannels.app.ui.history

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ArrowCircleDown
import androidx.compose.material.icons.filled.ArrowCircleUp
import androidx.compose.material.icons.filled.ElectricBolt
import androidx.compose.material.icons.filled.IosShare
import androidx.compose.material.icons.filled.SwapHoriz
import androidx.compose.material.icons.filled.TrendingDown
import androidx.compose.material.icons.filled.TrendingUp
import androidx.compose.material3.*
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.material3.pulltorefresh.PullToRefreshDefaults
import androidx.compose.material3.pulltorefresh.rememberPullToRefreshState
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.stablechannels.app.AppState
import com.stablechannels.app.models.PaymentRecord
import com.stablechannels.app.models.TradeRecord
import com.stablechannels.app.services.DatabaseService
import com.stablechannels.app.ui.ConfirmationLabels
import com.stablechannels.app.util.Constants
import com.stablechannels.app.util.btcSpacedFormatted
import com.stablechannels.app.util.relativeString
import com.stablechannels.app.util.usdFormatted
import java.time.Instant
import java.time.LocalDate
import java.time.ZoneOffset
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext

/** Result of reading History rows from the database. */
internal sealed interface HistoryLoad {
    data class Loaded(val trades: List<TradeRecord>, val payments: List<PaymentRecord>) :
        HistoryLoad

    data class Failed(val message: String) : HistoryLoad
}

internal const val HISTORY_UNAVAILABLE_MESSAGE = "Payment history is unavailable right now."
internal const val HISTORY_LOAD_FAILED_MESSAGE = "Couldn't load history. Pull to try again."

/**
 * Reads History rows, reporting a missing database or a failed read as [HistoryLoad.Failed] so the
 * caller can keep the last good rows instead of blanking the list or crashing.
 */
internal fun readHistory(db: DatabaseService?): HistoryLoad {
    if (db == null) return HistoryLoad.Failed(HISTORY_UNAVAILABLE_MESSAGE)
    return try {
        HistoryLoad.Loaded(trades = db.getRecentTrades(), payments = db.getRecentPayments())
    } catch (_: Exception) {
        HistoryLoad.Failed(HISTORY_LOAD_FAILED_MESSAGE)
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun HistoryScreen(appState: AppState, modifier: Modifier = Modifier) {
    var selectedSegment by remember { mutableIntStateOf(0) }
    var trades by remember { mutableStateOf<List<TradeRecord>>(emptyList()) }
    var payments by remember { mutableStateOf<List<PaymentRecord>>(emptyList()) }
    var selectedTrade by remember { mutableStateOf<TradeRecord?>(null) }
    var selectedPayment by remember { mutableStateOf<PaymentRecord?>(null) }
    var showExportSheet by remember { mutableStateOf(false) }
    val currentPrice by appState.priceService.currentPrice.collectAsState()
    val confirmationUpdateEpoch by appState.confirmationUpdateEpoch.collectAsState()
    val confirmationPollUpdate by appState.confirmationPollUpdate.collectAsState()
    val isFlashing by appState.paymentFlash.collectAsState()

    var isRefreshing by remember { mutableStateOf(false) }
    // Network (manual refresh) and database (load) errors are tracked separately so a successful
    // database reload never hides a failed confirmation check.
    val errors = remember { HistoryErrorState() }
    val scope = rememberCoroutineScope()
    val pullRefreshState = rememberPullToRefreshState()
    val loadMutex = remember { Mutex() }

    // Database reads run on IO; Compose state is assigned back on Main. Loads are serialized so an
    // older read can never overwrite a newer one. A failed read keeps the last good rows.
    suspend fun loadHistory() = loadMutex.withLock {
        when (val result = withContext(Dispatchers.IO) { readHistory(appState.databaseService) }) {
            is HistoryLoad.Failed -> {
                errors.onLoadFailed(result.message)
                return@withLock
            }
            is HistoryLoad.Loaded -> {
                errors.onLoadSucceeded()
                trades = result.trades
                payments = result.payments
            }
        }
        selectedTrade = selectedTrade?.let { selected ->
            trades.firstOrNull { it.id == selected.id } ?: selected
        }
        selectedPayment = selectedPayment?.let { selected ->
            payments.firstOrNull { it.id == selected.id } ?: selected
        }
    }

    LaunchedEffect(Unit) {
        loadHistory()
        appState.triggerConfirmationRefresh()
    }
    LaunchedEffect(confirmationUpdateEpoch) { loadHistory() }
    LaunchedEffect(confirmationPollUpdate?.sequence) {
        confirmationPollUpdate?.let { errors.onConfirmationResult(it.result) }
    }
    LaunchedEffect(selectedSegment) { errors.clear() }
    LaunchedEffect(isFlashing) {
        if (isFlashing) {
            loadHistory()
        }
    }

    val listState = rememberLazyListState()
    // Only jump to top when a genuinely new item appears at the head of the currently
    // selected list — never on every reload, so scrolling through older history isn't disrupted.
    LaunchedEffect(selectedSegment, trades.firstOrNull()?.id, payments.firstOrNull()?.id) {
        listState.scrollToItem(0)
    }

    Column(modifier = modifier.fillMaxSize().padding(16.dp)) {
        // Title + Export action — preserves centered title position
        Box(modifier = Modifier.fillMaxWidth()) {
            Text(
                text = "History",
                style = MaterialTheme.typography.titleMedium,
                fontWeight = FontWeight.SemiBold,
                textAlign = TextAlign.Center,
                modifier = Modifier.align(Alignment.Center),
            )
            IconButton(
                onClick = { showExportSheet = true },
                modifier = Modifier.align(Alignment.CenterEnd).size(32.dp),
            ) {
                Icon(
                    imageVector = Icons.Default.IosShare,
                    contentDescription = "Export history",
                    tint = MaterialTheme.colorScheme.primary,
                )
            }
        }
        Spacer(Modifier.height(12.dp))

        // Segmented control (like iOS Picker .segmented)
        val isDark = MaterialTheme.colorScheme.background == Color(0xFF000000)
        val activeBg = if (isDark) Color(0xFF3A3A3C) else Color.White
        val inactiveBg = if (isDark) Color(0xFF1C1C1E) else Color(0xFFE5E5EA)
        Row(
            modifier =
                Modifier.fillMaxWidth()
                    .background(inactiveBg, shape = RoundedCornerShape(8.dp))
                    .padding(2.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Box(
                modifier =
                    Modifier.weight(1f)
                        .background(
                            color = if (selectedSegment == 0) activeBg else Color.Transparent,
                            shape = RoundedCornerShape(6.dp),
                        )
                        .clickable { selectedSegment = 0 }
                        .padding(vertical = 8.dp),
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = "Orders",
                    fontSize = 13.sp,
                    fontWeight = FontWeight.Medium,
                    color =
                        if (selectedSegment == 0) MaterialTheme.colorScheme.onSurface
                        else MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            Box(
                modifier =
                    Modifier.weight(1f)
                        .background(
                            color = if (selectedSegment == 1) activeBg else Color.Transparent,
                            shape = RoundedCornerShape(6.dp),
                        )
                        .clickable { selectedSegment = 1 }
                        .padding(vertical = 8.dp),
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = "Payments",
                    fontSize = 13.sp,
                    fontWeight = FontWeight.Medium,
                    color =
                        if (selectedSegment == 1) MaterialTheme.colorScheme.onSurface
                        else MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }

        Spacer(Modifier.height(16.dp))

        val visibleError = errors.visibleErrors
        if (visibleError.isNotEmpty()) {
            Text(
                visibleError.joinToString("\n"),
                color = MaterialTheme.colorScheme.error,
                style = MaterialTheme.typography.bodySmall,
                textAlign = TextAlign.Center,
                modifier = Modifier.fillMaxWidth().padding(bottom = 8.dp),
            )
        }

        PullToRefreshBox(
            isRefreshing = isRefreshing,
            onRefresh = {
                if (isRefreshing) return@PullToRefreshBox
                isRefreshing = true
                scope.launch {
                    try {
                        // The result reaches the banner via confirmationPollUpdate.
                        appState.refreshPaymentConfirmations()
                        loadHistory()
                    } catch (e: CancellationException) {
                        throw e
                    } catch (e: Exception) {
                        errors.onRefreshFailed()
                    } finally {
                        isRefreshing = false
                    }
                }
            },
            state = pullRefreshState,
            indicator = {
                PullToRefreshDefaults.Indicator(
                    modifier = Modifier.align(Alignment.TopCenter),
                    isRefreshing = isRefreshing,
                    state = pullRefreshState,
                    color = MaterialTheme.colorScheme.primary,
                    containerColor = MaterialTheme.colorScheme.surfaceVariant,
                )
            },
            modifier = Modifier.fillMaxSize(),
        ) {
            // A single scrollable list (empty states included) so the pull gesture works on both
            // tabs even when there is nothing to show.
            LazyColumn(state = listState, modifier = Modifier.fillMaxSize()) {
                if (selectedSegment == 0 && trades.isEmpty()) {
                    item {
                        EmptyStateView(
                            icon = Icons.Default.SwapHoriz,
                            title = "No Orders",
                            description = "Convert BTC to see orders here.",
                        )
                    }
                } else if (selectedSegment == 1 && payments.isEmpty()) {
                    item {
                        EmptyStateView(
                            icon = Icons.Default.ElectricBolt,
                            title = "No Payments",
                            description = "Send or receive payments to see history here.",
                        )
                    }
                } else if (selectedSegment == 0) {
                    itemsIndexed(trades, key = { _, trade -> trade.id }) { index, trade ->
                        TradeRow(trade) { selectedTrade = trade }
                        if (index < trades.lastIndex) {
                            HorizontalDivider(
                                modifier = Modifier.padding(start = 68.dp),
                                color = MaterialTheme.colorScheme.outlineVariant,
                                thickness = 0.5.dp,
                            )
                        }
                    }
                } else {
                    itemsIndexed(payments, key = { _, payment -> payment.id }) { index, payment ->
                        PaymentRow(payment, currentPrice) { selectedPayment = payment }
                        if (index < payments.lastIndex) {
                            HorizontalDivider(
                                modifier = Modifier.padding(start = 68.dp),
                                color = MaterialTheme.colorScheme.outlineVariant,
                                thickness = 0.5.dp,
                            )
                        }
                    }
                }
                // Bottom padding for nav bar
                item { Spacer(Modifier.height(80.dp)) }
            }
        }
    }

    // Detail bottom sheets
    selectedTrade?.let { trade ->
        OrderDetailBottomSheet(trade) { selectedTrade = null }
    }
    selectedPayment?.let { payment ->
        PaymentDetailBottomSheet(payment, currentPrice) { selectedPayment = null }
    }
    if (showExportSheet) {
        HistoryExportBottomSheet(
            databaseService = appState.databaseService,
            onDismiss = { showExportSheet = false },
        )
    }
}

@Composable
private fun TradeRow(trade: TradeRecord, onClick: () -> Unit) {
    val isBuy = trade.action == "buy"
    val icon = if (isBuy) Icons.Default.TrendingUp else Icons.Default.TrendingDown
    val iconColor = if (isBuy) Color(0xFFF59E0B) else Color(0xFF8B5CF6)

    Row(
        modifier =
            Modifier.fillMaxWidth()
                .clickable(onClick = onClick)
                .padding(vertical = 12.dp, horizontal = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        // Icon with colored background
        Surface(
            shape = RoundedCornerShape(10.dp),
            color = iconColor.copy(alpha = 0.12f),
            modifier = Modifier.size(40.dp),
        ) {
            Box(contentAlignment = Alignment.Center, modifier = Modifier.fillMaxSize()) {
                Icon(
                    icon,
                    contentDescription = null,
                    tint = iconColor,
                    modifier = Modifier.size(22.dp),
                )
            }
        }

        Spacer(Modifier.width(12.dp))

        // Title + time
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text = if (isBuy) "USD → BTC" else "BTC → USD",
                style = MaterialTheme.typography.bodyLarge,
                fontWeight = FontWeight.Medium,
            )
            Text(
                text = trade.date.relativeString(),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }

        // Amount + status
        Column(horizontalAlignment = Alignment.End) {
            Text(
                text = trade.amountUSD.usdFormatted(),
                style = MaterialTheme.typography.bodyLarge,
                fontWeight = FontWeight.Medium,
            )
            StatusBadge(trade.status)
        }
    }
}

@Composable
private fun PaymentRow(payment: PaymentRecord, currentPrice: Double, onClick: () -> Unit) {
    val isIncoming = payment.isIncoming
    val icon = if (isIncoming) Icons.Default.ArrowCircleDown else Icons.Default.ArrowCircleUp
    val iconColor = if (isIncoming) Color(0xFF10B981) else Color(0xFF3B82F6)
    val typeLabel =
        when (payment.paymentType) {
            "stability" -> "Settlement"
            "lightning" -> "Lightning"
            "splice_in" -> "Splice In"
            "splice_out" -> "Splice Out"
            "onchain" -> "Onchain"
            "channel_close" -> "Channel Close"
            "bolt12" -> "Bolt12"
            else -> payment.paymentType
        }

    Row(
        modifier =
            Modifier.fillMaxWidth()
                .clickable(onClick = onClick)
                .padding(vertical = 12.dp, horizontal = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        // Icon with colored background
        Surface(
            shape = RoundedCornerShape(10.dp),
            color = iconColor.copy(alpha = 0.12f),
            modifier = Modifier.size(40.dp),
        ) {
            Box(contentAlignment = Alignment.Center, modifier = Modifier.fillMaxSize()) {
                Icon(
                    icon,
                    contentDescription = null,
                    tint = iconColor,
                    modifier = Modifier.size(22.dp),
                )
            }
        }

        Spacer(Modifier.width(12.dp))

        // Title + type + time
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text = if (isIncoming) "Received" else "Sent",
                style = MaterialTheme.typography.bodyLarge,
                fontWeight = FontWeight.Medium,
            )
            Text(
                text = "$typeLabel · ${payment.date.relativeString()}",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }

        // Amount + status
        Column(horizontalAlignment = Alignment.End) {
            val displayUsd =
                payment.amountUSD
                    ?: run {
                        val price =
                            payment.btcPrice?.takeIf { it > 0.0 }
                                ?: currentPrice.takeIf { it > 0.0 }
                        price?.let { (payment.amountSats.toDouble() / Constants.SATS_IN_BTC) * it }
                    }
            val amountText =
                displayUsd?.usdFormatted() ?: "${payment.amountSats.btcSpacedFormatted()} BTC"
            Text(
                text = (if (isIncoming) "+" else "-") + amountText,
                style = MaterialTheme.typography.bodyLarge,
                fontWeight = FontWeight.Medium,
                color = if (isIncoming) Color(0xFF10B981) else MaterialTheme.colorScheme.onSurface,
            )
            val statusLabel = payment.historyStatusLabel()
            val statusColor = payment.historyStatusColor()
            StatusBadge(statusLabel, statusColor)
        }
    }
}

@Composable
private fun StatusBadge(status: String, color: Color? = null) {
    val resolvedColor =
        color
            ?: when (status.lowercase()) {
                "completed",
                "accepted" -> Color(0xFF10B981)
                "pending",
                "prepared",
                "sent",
                "fee_paid",
                "uncertain" -> Color(0xFFF59E0B)
                "failed",
                "send_failed",
                "rejected" -> Color(0xFFEF4444)
                else -> MaterialTheme.colorScheme.onSurfaceVariant
            }
    Text(
        text =
            when (status) {
                "send_failed" -> "Failed"
                "fee_paid" -> "Awaiting result"
                "uncertain" -> "Result delayed"
                else -> status
            },
        style = MaterialTheme.typography.labelSmall,
        fontWeight = FontWeight.Medium,
        color = resolvedColor,
    )
}

private fun PaymentRecord.shouldShowConfirmationProgress(): Boolean {
    val onchainTypes = setOf("onchain", "channel_close", "splice_in", "splice_out")
    val hasProgressSignal = status == "pending" || confirmations > 0
    return paymentType in onchainTypes && hasProgressSignal
}

private fun PaymentRecord.historyStatusLabel(): String {
    if (!shouldShowConfirmationProgress()) {
        return status.replaceFirstChar { it.uppercase() }
    }
    return ConfirmationLabels.status(paymentType, status, confirmations)
}

private fun PaymentRecord.historyStatusColor(): Color {
    if (!shouldShowConfirmationProgress()) {
        return when (status) {
            "completed" -> Color(0xFF10B981)
            "pending" -> Color(0xFFF59E0B)
            "failed" -> Color(0xFFEF4444)
            else -> Color(0xFF6B7280)
        }
    }
    return when {
        ConfirmationLabels.isConfirmed(paymentType, status, confirmations) -> Color(0xFF10B981)
        confirmations > 0 -> Color(0xFF3B82F6)
        else -> Color(0xFFF59E0B)
    }
}

@Composable
private fun EmptyStateView(
    icon: ImageVector,
    title: String,
    description: String,
) {
    Box(
        modifier = Modifier.fillMaxWidth().padding(top = 80.dp),
        contentAlignment = Alignment.Center,
    ) {
        Column(horizontalAlignment = Alignment.CenterHorizontally) {
            Surface(
                shape = RoundedCornerShape(16.dp),
                color = MaterialTheme.colorScheme.surfaceVariant,
                modifier = Modifier.size(64.dp),
            ) {
                Box(contentAlignment = Alignment.Center, modifier = Modifier.fillMaxSize()) {
                    Icon(
                        icon,
                        contentDescription = null,
                        modifier = Modifier.size(32.dp),
                        tint = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
            Spacer(Modifier.height(16.dp))
            Text(
                title,
                style = MaterialTheme.typography.titleMedium,
                fontWeight = FontWeight.SemiBold,
            )
            Spacer(Modifier.height(4.dp))
            Text(
                description,
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                textAlign = TextAlign.Center,
            )
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun HistoryExportBottomSheet(
    databaseService: DatabaseService?,
    onDismiss: () -> Unit,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var selectedFormat by remember { mutableStateOf(HistoryExportFormat.CSV) }
    var selectedFilter by remember { mutableStateOf(HistoryDateFilter.LAST_30_DAYS) }
    var customStart by remember { mutableStateOf(LocalDate.now().minusDays(30)) }
    var customEnd by remember { mutableStateOf(LocalDate.now()) }
    var pickingStart by remember { mutableStateOf(false) }
    var pickingEnd by remember { mutableStateOf(false) }
    var errorMessage by remember { mutableStateOf<String?>(null) }
    var isExporting by remember { mutableStateOf(false) }

    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
    ) {
        Column(
            modifier = Modifier.fillMaxWidth().navigationBarsPadding().padding(horizontal = 24.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(
                text = "Export History",
                style = MaterialTheme.typography.titleMedium,
                fontWeight = FontWeight.Bold,
            )

            Text("Format", style = MaterialTheme.typography.labelLarge)
            SingleChoiceSegmentedButtonRow(modifier = Modifier.fillMaxWidth()) {
                HistoryExportFormat.entries.forEachIndexed { index, fmt ->
                    SegmentedButton(
                        selected = selectedFormat == fmt,
                        onClick = {
                            selectedFormat = fmt
                            errorMessage = null
                        },
                        shape =
                            SegmentedButtonDefaults.itemShape(
                                index = index,
                                count = HistoryExportFormat.entries.size,
                            ),
                    ) {
                        Text(fmt.label)
                    }
                }
            }

            Text("Date Range", style = MaterialTheme.typography.labelLarge)
            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                HistoryDateFilter.entries.forEach { filter ->
                    Row(
                        modifier =
                            Modifier.fillMaxWidth()
                                .clickable {
                                    selectedFilter = filter
                                    errorMessage = null
                                }
                                .padding(vertical = 4.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        RadioButton(
                            selected = selectedFilter == filter,
                            onClick = {
                                selectedFilter = filter
                                errorMessage = null
                            },
                        )
                        Spacer(Modifier.width(8.dp))
                        Text(filter.label, style = MaterialTheme.typography.bodyMedium)
                    }
                }
            }

            if (selectedFilter == HistoryDateFilter.CUSTOM) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    OutlinedButton(
                        onClick = { pickingStart = true },
                        modifier = Modifier.weight(1f),
                    ) {
                        Text("From: $customStart")
                    }
                    OutlinedButton(
                        onClick = { pickingEnd = true },
                        modifier = Modifier.weight(1f),
                    ) {
                        Text("To: $customEnd")
                    }
                }
            }

            errorMessage?.let { msg ->
                Text(
                    text = msg,
                    color = MaterialTheme.colorScheme.error,
                    style = MaterialTheme.typography.bodySmall,
                )
            }

            Spacer(Modifier.height(4.dp))

            Button(
                onClick = {
                    if (isExporting) return@Button
                    if (databaseService == null) {
                        errorMessage = HISTORY_UNAVAILABLE_MESSAGE
                        return@Button
                    }
                    if (
                        selectedFilter == HistoryDateFilter.CUSTOM && customStart.isAfter(customEnd)
                    ) {
                        errorMessage = "Start date must be on or before end date."
                        return@Button
                    }
                    isExporting = true
                    errorMessage = null
                    scope.launch {
                        val entries =
                            withContext(Dispatchers.IO) {
                                HistoryExporter.loadEntries(
                                    db = databaseService,
                                    filter = selectedFilter,
                                    customStartDate = customStart,
                                    customEndDate = customEnd,
                                )
                            }
                        if (entries.isEmpty()) {
                            errorMessage = "No activity found for the selected date range."
                            isExporting = false
                            return@launch
                        }
                        val payload = HistoryExporter.format(entries, selectedFormat)
                        val shared = HistoryExporter.shareExport(context, payload, selectedFormat)
                        isExporting = false
                        if (shared) {
                            onDismiss()
                        } else {
                            errorMessage = "Couldn't open share sheet."
                        }
                    }
                },
                enabled = !isExporting,
                modifier = Modifier.fillMaxWidth(),
            ) {
                Text(if (isExporting) "Preparing..." else "Share ${selectedFormat.label}")
            }

            Spacer(Modifier.height(16.dp))
        }
    }

    if (pickingStart || pickingEnd) {
        val initialDate = if (pickingStart) customStart else customEnd
        val pickerState =
            rememberDatePickerState(
                initialSelectedDateMillis =
                    initialDate.atStartOfDay(ZoneOffset.UTC).toInstant().toEpochMilli()
            )
        DatePickerDialog(
            onDismissRequest = {
                pickingStart = false
                pickingEnd = false
            },
            confirmButton = {
                TextButton(
                    onClick = {
                        pickerState.selectedDateMillis?.let { millis ->
                            val chosen =
                                Instant.ofEpochMilli(millis).atZone(ZoneOffset.UTC).toLocalDate()
                            if (pickingStart) {
                                customStart = chosen
                            } else {
                                customEnd = chosen
                            }
                            errorMessage = null
                        }
                        pickingStart = false
                        pickingEnd = false
                    }
                ) {
                    Text("OK")
                }
            },
            dismissButton = {
                TextButton(
                    onClick = {
                        pickingStart = false
                        pickingEnd = false
                    }
                ) {
                    Text("Cancel")
                }
            },
        ) {
            DatePicker(state = pickerState)
        }
    }
}
