package com.stablechannels.app.ui.history

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ElectricBolt
import androidx.compose.material.icons.filled.SwapHoriz
import androidx.compose.material3.*
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.material3.pulltorefresh.PullToRefreshDefaults
import androidx.compose.material3.pulltorefresh.rememberPullToRefreshState
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.stablechannels.app.AppState
import com.stablechannels.app.models.PaymentRecord
import com.stablechannels.app.models.TradeRecord
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun HistoryScreen(appState: AppState, modifier: Modifier = Modifier) {
    var selectedSegment by remember { mutableIntStateOf(0) }
    var trades by remember { mutableStateOf<List<TradeRecord>>(emptyList()) }
    var payments by remember { mutableStateOf<List<PaymentRecord>>(emptyList()) }
    var selectedTrade by remember { mutableStateOf<TradeRecord?>(null) }
    var selectedPayment by remember { mutableStateOf<PaymentRecord?>(null) }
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
        // Title — same position as Settings and Home
        Text(
            text = "History",
            style = MaterialTheme.typography.titleMedium,
            fontWeight = FontWeight.SemiBold,
            textAlign = TextAlign.Center,
            modifier = Modifier.fillMaxWidth(),
        )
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
}
