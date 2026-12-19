package com.stablechannels.app.ui.home

import android.Manifest
import android.os.Build
import androidx.compose.animation.*
import androidx.compose.animation.core.*
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.OpenInNew
import androidx.compose.material.icons.filled.ChevronRight
import androidx.compose.material3.*
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.material3.pulltorefresh.PullToRefreshDefaults
import androidx.compose.material3.pulltorefresh.rememberPullToRefreshState
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.rotate
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.content.ContextCompat
import androidx.core.content.PermissionChecker
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.stablechannels.app.AppState
import com.stablechannels.app.domain.EmailPromptPolicy
import com.stablechannels.app.domain.EmailPromptStoring
import com.stablechannels.app.domain.balance.ChannelAllocation
import com.stablechannels.app.domain.onboarding.BuildFeatures
import com.stablechannels.app.models.PaymentRecord
import com.stablechannels.app.models.TradeRecord
import com.stablechannels.app.services.ChannelOpenMessages
import com.stablechannels.app.services.ChannelOpenOffer
import com.stablechannels.app.services.EmailPromptStore
import com.stablechannels.app.services.SellLimit
import com.stablechannels.app.services.StabilizationPolicy
import com.stablechannels.app.services.StanStore
import com.stablechannels.app.ui.ConfirmationLabels
import com.stablechannels.app.ui.Tab
import com.stablechannels.app.ui.components.NeutralTextButton
import com.stablechannels.app.ui.components.StatusCapsule
import com.stablechannels.app.ui.email.rememberEmailSettingsModel
import com.stablechannels.app.ui.history.OrderDetailBottomSheet
import com.stablechannels.app.ui.history.PaymentDetailBottomSheet
import com.stablechannels.app.ui.home.balancebar.BalanceBar
import com.stablechannels.app.ui.home.balancebar.TradeDirection
import com.stablechannels.app.ui.stan.StanBar
import com.stablechannels.app.ui.stan.StanReply
import com.stablechannels.app.ui.stan.StanSession
import com.stablechannels.app.ui.stan.StanSheet
import com.stablechannels.app.ui.theme.LocalDarkTheme
import com.stablechannels.app.ui.trade.BuyScreen
import com.stablechannels.app.ui.trade.SellScreen
import com.stablechannels.app.ui.transfer.ReceiveScreen
import com.stablechannels.app.ui.transfer.SendScreen
import com.stablechannels.app.util.Constants
import com.stablechannels.app.util.openInAppBrowser
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun HomeScreen(
    appState: AppState,
    modifier: Modifier = Modifier,
    onSelectTab: (Tab) -> Unit,
    emailPromptStore: EmailPromptStoring = EmailPromptStore.get(LocalContext.current),
) {
    val totalSats by appState.totalBalanceSats.collectAsState()
    val lightningSats by appState.lightningBalanceSats.collectAsState()
    val btcPrice by appState.priceService.currentPrice.collectAsState()
    val sc by appState.stableChannel.collectAsState()
    val hasAuthoritativeBacking by appState.hasAuthoritativeBacking.collectAsState()
    val lastRxTxid by appState.lastReceiveTxid.collectAsState()
    val lastCloseTxid by appState.lastCloseTxid.collectAsState()
    val statusMessage by appState.statusMessage.collectAsState()
    val onchainSats by appState.onchainBalanceSats.collectAsState()
    val hasReadyChannel by appState.hasReadyChannel.collectAsState()
    val canMoveToChannel by appState.canMoveToChannel.collectAsState()
    val spendableOnchainSats by appState.spendableOnchainSats.collectAsState()
    val newestDepositConfirmations by appState.newestDepositConfirmations.collectAsState()
    val isSyncing by appState.isSyncing.collectAsState()
    val isFlashing by appState.paymentFlash.collectAsState()
    val confirmationUpdateEpoch by appState.confirmationUpdateEpoch.collectAsState()
    val isChannelClosing by appState.isChannelClosingFlow.collectAsState()
    val isOnline by appState.isOnline.collectAsState()
    val isOpeningChannel by appState.isOpeningChannelFlow.collectAsState()
    val channelOpenProgress by appState.channelOpenProgress.collectAsState()
    val isNodeRunning by appState.nodeService.isRunningFlow.collectAsState()
    val closedChannelFunds by appState.closedChannelFunds.collectAsState()
    val ownForceClose by appState.ownForceCloseState.collectAsState()

    var showStan by remember { mutableStateOf(false) }
    var draft by remember { mutableStateOf<StanReply?>(null) }
    var showSend by remember { mutableStateOf(false) }
    var selectedTrade by remember { mutableStateOf<TradeRecord?>(null) }
    var selectedPayment by remember { mutableStateOf<PaymentRecord?>(null) }
    var showReceive by remember { mutableStateOf(false) }
    var showBuy by remember { mutableStateOf(false) }
    var showSell by remember { mutableStateOf(false) }
    var showChannelOpen by remember { mutableStateOf(false) }
    var showChannelOpenCancel by remember { mutableStateOf(false) }
    var isCancellingChannelOpen by remember { mutableStateOf(false) }
    var showEmailPrompt by remember { mutableStateOf(false) }
    var prefillTradeAmount by remember { mutableDoubleStateOf(0.0) }
    var showBTC by remember { mutableStateOf(false) }
    var pendingOnchainReceives by remember { mutableStateOf<List<PaymentRecord>>(emptyList()) }
    var pendingOnchainSends by remember { mutableStateOf<List<PaymentRecord>>(emptyList()) }
    val isSweeping by appState.isSpliceInFlightFlow.collectAsState()
    // A live first-payment invoice holds the open back; read again as it runs out.
    val firstPaymentInvoiceAt by appState.firstPaymentInvoiceAtMs.collectAsState()
    val invoiceSecsLeft by
        produceState(appState.firstPaymentInvoiceSecsLeft(), firstPaymentInvoiceAt) {
            while (true) {
                value = appState.firstPaymentInvoiceSecsLeft()
                if (value <= 0L) break
                kotlinx.coroutines.delay(minOf(value, 30L) * 1000L)
            }
        }
    // Whether the on-chain balance can open a channel (#283); the keys are what the rule reads.
    val channelOpenOffer =
        remember(
            invoiceSecsLeft,
            onchainSats,
            spendableOnchainSats,
            newestDepositConfirmations,
            lightningSats,
            pendingOnchainSends,
            isChannelClosing,
            closedChannelFunds,
            isSweeping,
            hasReadyChannel,
            isOpeningChannel,
            isNodeRunning,
            confirmationUpdateEpoch,
        ) {
            appState.channelOpenOffer(pendingOnchainSends.size)
        }

    LaunchedEffect(Unit) {
        emailPromptStore.recordLaunchOnce()
        // Wait so the prompt never covers the first look at the balance.
        kotlinx.coroutines.delay(Constants.EMAIL_PROMPT_SHOW_DELAY_MS)
        // Read after the wait, right before opening, so a sheet opened meanwhile holds it back.
        val otherSheetShowing =
            showStan ||
                showSend ||
                showReceive ||
                showBuy ||
                showSell ||
                selectedTrade != null ||
                selectedPayment != null
        if (EmailPromptPolicy.shouldShowOnHome(emailPromptStore, otherSheetShowing)) {
            emailPromptStore.recordShown()
            showEmailPrompt = true
        }
    }

    LaunchedEffect(isFlashing, confirmationUpdateEpoch, onchainSats, spendableOnchainSats) {
        withContext(Dispatchers.IO) {
            val db = appState.databaseService
            pendingOnchainReceives = db?.getPendingOnchainReceives() ?: emptyList()
            pendingOnchainSends = db?.getPendingOnchainSends() ?: emptyList()
        }
    }

    // Auto-dismiss receive sheet when payment arrives
    val scrollState = rememberScrollState()
    LaunchedEffect(isFlashing) {
        if (isFlashing && showReceive) {
            showReceive = false
            scrollState.animateScrollTo(0)
        }
    }

    val context = LocalContext.current
    var notificationsEnabled by remember { mutableStateOf(true) }
    val lifecycleOwner = LocalLifecycleOwner.current
    DisposableEffect(lifecycleOwner) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_RESUME) {
                notificationsEnabled =
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                        ContextCompat.checkSelfPermission(
                            context,
                            Manifest.permission.POST_NOTIFICATIONS,
                        ) == PermissionChecker.PERMISSION_GRANTED
                    } else true
                // Run blocking LDK calls off main thread
                kotlinx.coroutines.CoroutineScope(kotlinx.coroutines.Dispatchers.IO).launch {
                    // Pick up backing increments committed by the background stability
                    // service while this process was cached, before any save can clobber them.
                    appState.onForegroundResume()
                    appState.refreshBalances()
                    appState.detectOnchainDeposit()
                    appState.ensureLSPConnected()
                }
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
    }

    val totalUSD = (totalSats.toDouble() / Constants.SATS_IN_BTC) * btcPrice
    // How much BTC can move to USD now, and whether the LSP's side of the channel limits it.
    val sellLimit =
        appState.tradeService?.sellLimit(sc, appState.priceService.accountingPrice.value)
            ?: SellLimit(0L, false)
    val isDark = LocalDarkTheme.current
    val scope = rememberCoroutineScope()
    val stan =
        remember(appState) {
            val store = StanStore(context)
            if (store.enabled) StanSession(appState, store, scope) else null
        }

    var isRefreshing by remember { mutableStateOf(false) }
    val pullRefreshState = rememberPullToRefreshState()

    PullToRefreshBox(
        isRefreshing = isRefreshing,
        onRefresh = {
            scope.launch {
                isRefreshing = true
                val startTime = System.currentTimeMillis()
                appState.refreshBalances()
                if (isOnline) {
                    appState.priceService.fetchPrice()
                    appState.recordCurrentPrice()
                }
                // Prevent spinner from flashing on instant fetches
                val elapsed = System.currentTimeMillis() - startTime
                if (elapsed < 500) kotlinx.coroutines.delay(500 - elapsed)
                isRefreshing = false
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
        modifier = modifier.fillMaxSize(),
    ) {
        Column(
            modifier =
                Modifier.fillMaxSize()
                    .verticalScroll(scrollState)
                    .padding(horizontal = 16.dp, vertical = 8.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            // Notification warning
            if (!notificationsEnabled) {
                HomeNotificationBanner()
                Spacer(Modifier.height(8.dp))
            }

            Spacer(Modifier.height(24.dp))

            // Balance (tap to toggle USD/BTC)
            HomeBalanceSection(
                totalSats = totalSats,
                totalUSD = totalUSD,
                btcPrice = btcPrice,
                showBTC = showBTC,
                isFlashing = isFlashing,
                onToggleShowBTC = { showBTC = !showBTC },
            )

            Spacer(Modifier.height(8.dp))

            // Balance bar
            val allocation =
                ChannelAllocation.forChannel(
                    stableUSD = sc.expectedUSD.amount,
                    lightningBalanceSats = lightningSats,
                    btcPrice = btcPrice,
                    backingSats = sc.backingSats,
                    hasBackingSats = hasAuthoritativeBacking,
                )
            BalanceBar(
                stableUSD = sc.expectedUSD.amount,
                nativeSats = allocation.nativeSats,
                totalSats = lightningSats,
                btcPrice = btcPrice,
                maxSellUSD = sellLimit.maxCents / 100.0,
                sellLimitNote = StabilizationPolicy.limitNote(sellLimit.lspLimited),
                isTrading = showBuy || showSell,
                isOnline = isOnline,
                showBtcFormat = showBTC,
                modifier = Modifier.padding(horizontal = 18.dp),
                stableSats = allocation.stableSats,
                onDragStarted = { appState.ensureLSPConnected() },
                onTradeRequest =
                    if (hasReadyChannel && isOnline)
                        { request ->
                            prefillTradeAmount = request.amountUSD
                            if (request.direction == TradeDirection.BUY) showBuy = true
                            else showSell = true
                        }
                    else null,
                onEmptyInteraction = { if (isOnline) showReceive = true },
            )
            Spacer(Modifier.height(12.dp))

            // Syncing indicator
            if (isSyncing) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.Center,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    CircularProgressIndicator(
                        modifier = Modifier.size(14.dp),
                        strokeWidth = 2.dp,
                        color = MaterialTheme.colorScheme.primary,
                    )
                    Spacer(Modifier.width(8.dp))
                    Text(
                        "Syncing...",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                Spacer(Modifier.height(8.dp))
            }

            // Funds of a closed channel the total leaves out, until they reach the wallet
            closedChannelFunds?.let { funds ->
                ClosedChannelFundsCard(funds, btcPrice)
                Spacer(Modifier.height(12.dp))
            }

            // The app's own close of a channel, while it is slow to confirm (#456)
            ownForceClose
                ?.takeIf { it.isSlow(System.currentTimeMillis()) }
                ?.closeTxid
                ?.let {
                    OwnForceCloseCard(it)
                    Spacer(Modifier.height(12.dp))
                }

            // On-chain section
            // Stays visible after the balance hits zero while a send, a splice or a channel open is
            // still confirming
            if (
                onchainSats > 0 ||
                    pendingOnchainSends.isNotEmpty() ||
                    isSweeping ||
                    isOpeningChannel
            ) {
                val onchainHeaderText =
                    PendingAmountFormatter.onchainHeaderText(onchainSats, btcPrice, showBTC)
                val pendingSends = pendingOnchainSends
                val hasPendingOnchainSend = pendingSends.isNotEmpty()
                val spliceIsOut = appState.pendingSplice?.direction == "out"
                val spliceLabel = if (spliceIsOut) "Sending onchain..." else "Move pending..."
                val spliceSummary = if (spliceIsOut) "Send pending" else "Move pending"
                val spliceSign = if (spliceIsOut) "-" else ""

                val pendingReceives = pendingOnchainReceives
                val hasPendingOnchainReceive = pendingReceives.isNotEmpty()
                val firstPendingReceive = pendingReceives.firstOrNull()
                val pendingReceiveTxid = firstPendingReceive?.txid
                val receiveConfirmations = firstPendingReceive?.confirmations
                val receiveRequiredConfirmations = firstPendingReceive?.let {
                    AppState.requiredConfirmationsForType(it.paymentType)
                }
                // Suffix for the collapsed card header: shows progress for one deposit, or just
                // a count once there's more than one.
                val pendingReceiveSummary =
                    when {
                        pendingReceives.isEmpty() -> ""
                        pendingReceives.size == 1 &&
                            receiveConfirmations != null &&
                            receiveRequiredConfirmations != null ->
                            " (" +
                                ConfirmationLabels.count(
                                    receiveConfirmations,
                                    receiveRequiredConfirmations,
                                ) +
                                ")"
                        pendingReceives.size > 1 -> " \u00b7 ${pendingReceives.size} deposits"
                        else -> ""
                    }
                // Only the "Move" + incoming-deposit combo is busy enough (3 rows) to warrant
                // collapsing; every other state is already a single compact row like iOS.
                val isBusyOnchainState =
                    (canMoveToChannel && spendableOnchainSats > 0 && hasPendingOnchainReceive) ||
                        (isSweeping && hasPendingOnchainReceive)
                var onchainExpanded by remember { mutableStateOf(false) }
                val chevronRotation by
                    animateFloatAsState(if (onchainExpanded) 90f else 0f, label = "onchainChevron")

                Card(
                    modifier = Modifier.fillMaxWidth(),
                    colors =
                        CardDefaults.cardColors(
                            containerColor = MaterialTheme.colorScheme.surfaceVariant
                        ),
                    elevation = CardDefaults.cardElevation(defaultElevation = 0.dp),
                ) {
                    Column(
                        (if (isBusyOnchainState)
                                Modifier.clickable { onchainExpanded = !onchainExpanded }
                            else Modifier)
                            .padding(horizontal = 16.dp, vertical = 12.dp)
                    ) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Text(
                                "Onchain Account",
                                style = MaterialTheme.typography.labelMedium,
                                fontWeight = FontWeight.SemiBold,
                            )
                            Row(verticalAlignment = Alignment.CenterVertically) {
                                Text(
                                    onchainHeaderText,
                                    style = MaterialTheme.typography.labelMedium,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                                if (isBusyOnchainState) {
                                    Icon(
                                        Icons.Filled.ChevronRight,
                                        contentDescription =
                                            if (onchainExpanded) "Collapse" else "Expand",
                                        tint = MaterialTheme.colorScheme.onSurfaceVariant,
                                        modifier =
                                            Modifier.padding(start = 2.dp)
                                                .size(18.dp)
                                                .rotate(chevronRotation),
                                    )
                                }
                            }
                        }
                        if (isOpeningChannel) {
                            // The on-chain balance is on its way into a new channel (#283). A
                            // deposit that arrives meanwhile keeps its own row.
                            Spacer(Modifier.height(10.dp))
                            PendingRow(
                                ChannelOpenMessages.OPENING,
                                channelOpenProgress?.fundingTxid,
                                context,
                                amountSats = channelOpenProgress?.amountSats,
                                confirmations = channelOpenProgress?.confirmations,
                                requiredConfirmations = channelOpenProgress?.requiredConfirmations,
                                btcPrice = btcPrice,
                                showBTC = showBTC,
                            )
                            if (channelOpenProgress?.canCancel == true) {
                                // The funding never reached the network: the open can be given up.
                                Spacer(Modifier.height(10.dp))
                                OnchainActionRow(
                                    label = ChannelOpenMessages.UNSEEN_ROW_LABEL,
                                    button = ChannelOpenMessages.CANCEL_BUTTON,
                                    enabled = !isCancellingChannelOpen,
                                    onClick = { showChannelOpenCancel = true },
                                )
                            }
                            PendingReceiveRows(pendingReceives, context, btcPrice, showBTC)
                        } else if (isSweeping && hasPendingOnchainReceive) {
                            // Move (splice-in) and a new deposit both in flight — show both
                            // instead of swallowing the deposit under the "Move pending" row.
                            if (!onchainExpanded) {
                                Spacer(Modifier.height(4.dp))
                                Text(
                                    "$spliceSummary \u00b7 Receiving onchain$pendingReceiveSummary",
                                    style = MaterialTheme.typography.labelSmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    maxLines = 1,
                                    overflow = androidx.compose.ui.text.style.TextOverflow.Ellipsis,
                                )
                            }
                            AnimatedVisibility(
                                visible = onchainExpanded,
                                enter =
                                    expandVertically(animationSpec = tween(200)) +
                                        fadeIn(animationSpec = tween(200)),
                                exit =
                                    shrinkVertically(animationSpec = tween(200)) +
                                        fadeOut(animationSpec = tween(150)),
                            ) {
                                Column {
                                    Spacer(Modifier.height(10.dp))
                                    PendingRow(
                                        spliceLabel,
                                        appState.spliceTxid,
                                        context,
                                        amountSats = appState.pendingSplice?.amountSats,
                                        confirmations = 0,
                                        requiredConfirmations =
                                            AppState.requiredConfirmationsForType("splice_out"),
                                        btcPrice = btcPrice,
                                        showBTC = showBTC,
                                        sign = spliceSign,
                                    )
                                    pendingReceives.forEach { receive ->
                                        Spacer(Modifier.height(8.dp))
                                        PendingRow(
                                            "Receiving onchain...",
                                            receive.txid,
                                            context,
                                            amountSats = receive.amountSats,
                                            confirmations = receive.confirmations,
                                            requiredConfirmations =
                                                AppState.requiredConfirmationsForType(
                                                    receive.paymentType
                                                ),
                                            btcPrice = btcPrice,
                                            showBTC = showBTC,
                                            sign = "+",
                                        )
                                    }
                                }
                            }
                        } else if (isSweeping) {
                            // 1. Splice-in in progress
                            Spacer(Modifier.height(10.dp))
                            PendingRow(
                                spliceLabel,
                                appState.spliceTxid,
                                context,
                                amountSats = appState.pendingSplice?.amountSats,
                                confirmations = 0,
                                requiredConfirmations =
                                    AppState.requiredConfirmationsForType("splice_out"),
                                btcPrice = btcPrice,
                                showBTC = showBTC,
                                sign = spliceSign,
                            )
                        } else if (isChannelClosing) {
                            // 2. Channel closing
                            Spacer(Modifier.height(10.dp))
                            PendingRow("Channel closing\u2026", lastCloseTxid, context)
                            PendingReceiveRows(pendingReceives, context, btcPrice, showBTC)
                        } else if (canMoveToChannel && spendableOnchainSats > 0) {
                            // Has channel + confirmed funds — offer to sweep
                            if (hasPendingOnchainReceive) {
                                // Busy state — both "Move" and an incoming deposit at once.
                                // Collapsed: a one-line gist. Expanded: Move button + the full
                                // receiving-deposit detail (progress ring + explorer link).
                                if (!onchainExpanded) {
                                    Spacer(Modifier.height(4.dp))
                                    Text(
                                        "Ready to move \u00b7 Receiving onchain$pendingReceiveSummary",
                                        style = MaterialTheme.typography.labelSmall,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                        maxLines = 1,
                                        overflow =
                                            androidx.compose.ui.text.style.TextOverflow.Ellipsis,
                                    )
                                }
                                AnimatedVisibility(
                                    visible = onchainExpanded,
                                    enter =
                                        expandVertically(animationSpec = tween(200)) +
                                            fadeIn(animationSpec = tween(200)),
                                    exit =
                                        shrinkVertically(animationSpec = tween(200)) +
                                            fadeOut(animationSpec = tween(150)),
                                ) {
                                    Column {
                                        Spacer(Modifier.height(10.dp))
                                        Row(
                                            modifier = Modifier.fillMaxWidth(),
                                            horizontalArrangement = Arrangement.SpaceBetween,
                                            verticalAlignment = Alignment.CenterVertically,
                                        ) {
                                            Text(
                                                // Shows exactly what "Move" sweeps, so it's
                                                // unambiguous when a separate deposit is pending.
                                                PendingAmountFormatter.moveToLightningLabel(
                                                    spendableOnchainSats,
                                                    btcPrice,
                                                    showBTC,
                                                ),
                                                style = MaterialTheme.typography.labelSmall,
                                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                            )
                                            FilledTonalButton(
                                                onClick = {
                                                    scope.launch(Dispatchers.IO) {
                                                        appState.sweepToChannel()
                                                    }
                                                },
                                                shape = RoundedCornerShape(12.dp),
                                                colors =
                                                    ButtonDefaults.filledTonalButtonColors(
                                                        containerColor =
                                                            MaterialTheme.colorScheme.secondary
                                                                .copy(alpha = 0.15f),
                                                        contentColor =
                                                            MaterialTheme.colorScheme.secondary,
                                                    ),
                                                contentPadding =
                                                    PaddingValues(
                                                        horizontal = 12.dp,
                                                        vertical = 0.dp,
                                                    ),
                                                modifier = Modifier.height(32.dp),
                                            ) {
                                                Text("Move", fontSize = 13.sp)
                                            }
                                        }
                                        pendingReceives.forEach { receive ->
                                            Spacer(Modifier.height(8.dp))
                                            PendingRow(
                                                "Receiving onchain...",
                                                receive.txid,
                                                context,
                                                amountSats = receive.amountSats,
                                                confirmations = receive.confirmations,
                                                requiredConfirmations =
                                                    AppState.requiredConfirmationsForType(
                                                        receive.paymentType
                                                    ),
                                                btcPrice = btcPrice,
                                                showBTC = showBTC,
                                                sign = "+",
                                            )
                                        }
                                    }
                                }
                            } else {
                                // Simple case — nothing else pending, match iOS's plain layout.
                                Spacer(Modifier.height(10.dp))
                                Row(
                                    modifier = Modifier.fillMaxWidth(),
                                    horizontalArrangement = Arrangement.SpaceBetween,
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    Text(
                                        "Move to Lightning Account",
                                        style = MaterialTheme.typography.labelSmall,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    )
                                    FilledTonalButton(
                                        onClick = {
                                            scope.launch(Dispatchers.IO) {
                                                appState.sweepToChannel()
                                            }
                                        },
                                        shape = RoundedCornerShape(12.dp),
                                        colors =
                                            ButtonDefaults.filledTonalButtonColors(
                                                // Same tonal treatment as the Send/Receive buttons
                                                // below
                                                // (ActionButton), just tinted with the app's amber
                                                // "native
                                                // BTC" accent so this on-chain action still reads
                                                // as distinct.
                                                containerColor =
                                                    MaterialTheme.colorScheme.secondary.copy(
                                                        alpha = 0.15f
                                                    ),
                                                contentColor = MaterialTheme.colorScheme.secondary,
                                            ),
                                        contentPadding =
                                            PaddingValues(horizontal = 12.dp, vertical = 0.dp),
                                        modifier = Modifier.height(32.dp),
                                    ) {
                                        Text("Move", fontSize = 13.sp)
                                    }
                                }
                            }
                        } else if (onchainSats == 0L) {
                            // A pending send keeps the box up; show any deposit still confirming.
                            PendingReceiveRows(pendingReceives, context, btcPrice, showBTC)
                        } else if (spendableOnchainSats == 0L) {
                            // 3. Unconfirmed deposit (with or without channel)
                            Spacer(Modifier.height(10.dp))
                            val pendingCloseId = appState.pendingClosePaymentId
                            // Prefer close txid if known — pendingClosePaymentId may already be
                            // cleared by detectOnchainDeposit even while funds are still
                            // unconfirmed.
                            // lastCloseTxid clears once its funds are spendable, so treating it as
                            // "still relevant" while non-null won't shadow a later receive (#316).
                            val effectiveTxid =
                                if (lastCloseTxid != null) {
                                    lastCloseTxid
                                } else {
                                    pendingReceiveTxid ?: lastRxTxid
                                }
                            val isClosePending = pendingCloseId != null || lastCloseTxid != null
                            if (isClosePending) {
                                val text =
                                    if (effectiveTxid != null) "Channel closing\u2026"
                                    else "Channel closed"
                                PendingRow(text, effectiveTxid, context)
                                PendingReceiveRows(pendingReceives, context, btcPrice, showBTC)
                            } else if (hasPendingOnchainReceive) {
                                // One row per pending deposit — more than one can be confirming.
                                pendingReceives.forEachIndexed { index, receive ->
                                    if (index > 0) Spacer(Modifier.height(8.dp))
                                    PendingRow(
                                        "Receiving onchain...",
                                        receive.txid,
                                        context,
                                        amountSats = receive.amountSats,
                                        confirmations = receive.confirmations,
                                        requiredConfirmations =
                                            AppState.requiredConfirmationsForType(
                                                receive.paymentType
                                            ),
                                        btcPrice = btcPrice,
                                        showBTC = showBTC,
                                        sign = "+",
                                    )
                                }
                            } else if (!hasPendingOnchainSend) {
                                // Unconfirmed change from our own send is not a deposit.
                                PendingRow("Deposit confirming...", effectiveTxid, context)
                            }
                            if (!hasReadyChannel) {
                                // Why these funds cannot open an account yet, when the user can
                                // do something about it. The card is up with onchain funds, or
                                // while a send, a sweep or an open is in flight, so it does not
                                // ask to receive funds here.
                                channelOpenBlockedNote(channelOpenOffer, invoiceSecsLeft)?.let {
                                    note ->
                                    Spacer(Modifier.height(4.dp))
                                    Text(
                                        note,
                                        style = MaterialTheme.typography.labelSmall,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    )
                                }
                            }
                        } else {
                            // 4. Confirmed deposit and no channel to move it into yet: none, or
                            // one whose funding is still confirming (#467). A newer deposit can
                            // still be confirming alongside it.
                            PendingReceiveRows(pendingReceives, context, btcPrice, showBTC)
                            if (channelOpenOffer is ChannelOpenOffer.Available) {
                                // No channel: the balance can open one itself (#283).
                                Spacer(Modifier.height(10.dp))
                                OnchainActionRow(
                                    label = ChannelOpenMessages.ROW_LABEL,
                                    button = ChannelOpenMessages.BUTTON,
                                    onClick = { showChannelOpen = true },
                                )
                            } else if (!hasReadyChannel) {
                                channelOpenBlockedNote(channelOpenOffer, invoiceSecsLeft)?.let {
                                    note ->
                                    Spacer(Modifier.height(8.dp))
                                    Text(
                                        note,
                                        style = MaterialTheme.typography.labelSmall,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    )
                                }
                            }
                        }
                        pendingSends.forEach { send ->
                            Spacer(Modifier.height(10.dp))
                            PendingRow(
                                "Sending onchain...",
                                send.txid,
                                context,
                                amountSats = send.amountSats,
                                confirmations = send.confirmations,
                                requiredConfirmations =
                                    AppState.requiredConfirmationsForType(send.paymentType),
                                btcPrice = btcPrice,
                                showBTC = showBTC,
                                sign = "-",
                            )
                        }
                    }
                }
            }

            Spacer(Modifier.height(16.dp))

            // Price chart
            PriceChart(
                appState = appState,
                databaseService = appState.databaseService,
                currentPrice = btcPrice,
            )

            Spacer(Modifier.height(16.dp))

            // Hint text when no channel and no funds
            if (!hasReadyChannel && totalSats == 0L && !isOpeningChannel) {
                Text(
                    ChannelOpenMessages.ACTIVATE,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Spacer(Modifier.height(8.dp))
            }

            // A channel whose LSP side is still empty cannot be stabilized yet
            if (hasReadyChannel && sellLimit.waitingForLsp) {
                Text(
                    StabilizationPolicy.WAITING_FOR_LSP_FUNDING,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    textAlign = TextAlign.Center,
                )
                Spacer(Modifier.height(8.dp))
            }

            // Action buttons
            HomeActionButtons(
                hasReadyChannel = hasReadyChannel,
                sellEnabled = !sellLimit.waitingForLsp,
                isOffline = !isOnline,
                pulseReceive = !hasReadyChannel && totalSats == 0L && !isOpeningChannel,
                onSend = { showSend = true },
                onReceive = { showReceive = true },
                onBuy = { showBuy = true },
                onSell = { showSell = true },
            )
            if (stan != null) StanBar { showStan = true }
            // Status capsule
            if (statusMessage.isNotEmpty()) {
                StatusCapsule(
                    message = statusMessage,
                    onClick = {
                        val msg = statusMessage.lowercase()
                        val isTrade =
                            msg.contains("buy") ||
                                msg.contains("sell") ||
                                msg.contains("trade") ||
                                msg.contains("order")
                        val isPayment =
                            msg.contains("payment") ||
                                msg.contains("swap") ||
                                msg.contains("channel") ||
                                msg.contains("moving")

                        if (isTrade || isPayment) {
                            scope.launch(kotlinx.coroutines.Dispatchers.IO) {
                                if (isTrade) {
                                    val trades = appState.databaseService?.getRecentTrades(1)
                                    if (!trades.isNullOrEmpty()) {
                                        selectedTrade = trades.first()
                                    }
                                } else {
                                    val payments = appState.databaseService?.getRecentPayments(1)
                                    if (!payments.isNullOrEmpty()) {
                                        selectedPayment = payments.first()
                                    }
                                }
                            }
                        } else {
                            appState.setStatus("")
                        }
                    },
                )
            }
            // Bottom padding for nav bar
            Spacer(Modifier.height(80.dp))
        }
    }

    if (showStan && stan != null) {
        StanSheet(
            session = stan,
            online = isOnline,
            canBuy = BuildFeatures.STABILITY && hasReadyChannel,
            canSell = BuildFeatures.STABILITY && hasReadyChannel && !sellLimit.waitingForLsp,
            onDismiss = { showStan = false },
            onAction = { reply ->
                stan.openedAction()
                showStan = false
                when (reply.action) {
                    "settings" -> onSelectTab(Tab.SETTINGS)
                    "history" -> onSelectTab(Tab.HISTORY)
                    "send" -> {
                        draft = reply
                        showSend = true
                    }
                    "receive",
                    "address",
                    "anyInvoice" -> {
                        draft = reply
                        showReceive = true
                    }
                    "buy",
                    "sell" -> {
                        prefillTradeAmount = reply.amount.toDoubleOrNull() ?: 0.0
                        if (reply.action == "buy") showBuy = true else showSell = true
                    }
                }
            },
        )
    }
    LaunchedEffect(showSend, showReceive) {
        if (!showSend && !showReceive) draft = null
    }

    // Bottom sheets
    if (showSend) {
        ModalBottomSheet(
            onDismissRequest = { showSend = false },
            sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
            containerColor = if (isDark) Color.Black else Color.White,
            contentWindowInsets = @Composable { WindowInsets(0, 0, 0, 0) },
        ) {
            Box(modifier = Modifier.fillMaxHeight(0.9f)) {
                SendScreen(
                    appState,
                    initialDestination = draft?.destination.orEmpty(),
                    initialAmount = draft?.amount.orEmpty(),
                ) {
                    showSend = false
                }
            }
        }
    }
    if (showReceive) {
        ModalBottomSheet(
            onDismissRequest = { showReceive = false },
            sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
            containerColor = if (isDark) Color.Black else Color.White,
            contentWindowInsets = @Composable { WindowInsets(0, 0, 0, 0) },
        ) {
            Box(modifier = Modifier.fillMaxHeight(0.9f)) {
                ReceiveScreen(
                    appState,
                    initialAmount = draft?.amount.orEmpty(),
                    startOnchain = draft?.action == "address",
                    anyAmount = draft?.action == "anyInvoice",
                ) {
                    showReceive = false
                }
            }
        }
    }
    if (showBuy) {
        ModalBottomSheet(
            onDismissRequest = {
                showBuy = false
                prefillTradeAmount = 0.0
            },
            sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
            containerColor = if (isDark) Color.Black else Color.White,
            contentWindowInsets = @Composable { WindowInsets(0, 0, 0, 0) },
        ) {
            Box(modifier = Modifier.fillMaxHeight(0.9f)) {
                BuyScreen(appState, prefillAmountUSD = prefillTradeAmount) {
                    showBuy = false
                    prefillTradeAmount = 0.0
                }
            }
        }
    }
    if (showSell) {
        ModalBottomSheet(
            onDismissRequest = {
                showSell = false
                prefillTradeAmount = 0.0
            },
            sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
            containerColor = if (isDark) Color.Black else Color.White,
            contentWindowInsets = @Composable { WindowInsets(0, 0, 0, 0) },
        ) {
            Box(modifier = Modifier.fillMaxHeight(0.9f)) {
                SellScreen(appState, prefillAmountUSD = prefillTradeAmount) {
                    showSell = false
                    prefillTradeAmount = 0.0
                }
            }
        }
    }

    if (showChannelOpen) {
        ChannelOpenSheet(appState, btcPrice) { showChannelOpen = false }
    }

    if (showChannelOpenCancel) {
        AlertDialog(
            onDismissRequest = { showChannelOpenCancel = false },
            containerColor = MaterialTheme.colorScheme.surface,
            tonalElevation = 3.dp,
            title = { Text(ChannelOpenMessages.CANCEL_TITLE) },
            text = { Text(ChannelOpenMessages.CANCEL_TEXT) },
            confirmButton = {
                NeutralTextButton(
                    onClick = {
                        showChannelOpenCancel = false
                        isCancellingChannelOpen = true
                        scope.launch(Dispatchers.IO) {
                            // The open ends when the node reports the close; a failure is shown.
                            appState.cancelChannelOpen()?.let { appState.setStatus(it) }
                            isCancellingChannelOpen = false
                        }
                    }
                ) {
                    Text(ChannelOpenMessages.CANCEL_CONFIRM)
                }
            },
            dismissButton = {
                NeutralTextButton(onClick = { showChannelOpenCancel = false }) {
                    Text(ChannelOpenMessages.CANCEL_DISMISS)
                }
            },
        )
    }

    if (showEmailPrompt) {
        EmailPromptSheet(
            model = rememberEmailSettingsModel(appState.nodeService),
            onClose = { showEmailPrompt = false },
        )
    }

    selectedTrade?.let { trade ->
        OrderDetailBottomSheet(trade = trade, onDismiss = { selectedTrade = null })
    }
    selectedPayment?.let { payment ->
        PaymentDetailBottomSheet(
            payment = payment,
            currentPrice = btcPrice,
            onDismiss = { selectedPayment = null },
        )
    }
}

/** Why the on-chain balance cannot open a channel yet, when the user can do something about it. */
private fun channelOpenBlockedNote(offer: ChannelOpenOffer, invoiceSecsLeft: Long): String? =
    when ((offer as? ChannelOpenOffer.Blocked)?.reason) {
        ChannelOpenOffer.Reason.DEPOSIT_CONFIRMING -> ChannelOpenMessages.depositConfirming()
        ChannelOpenOffer.Reason.BELOW_MINIMUM -> ChannelOpenMessages.belowMinimum()
        ChannelOpenOffer.Reason.INVOICE_OPEN -> ChannelOpenMessages.invoiceOpen(invoiceSecsLeft)
        else -> null
    }

/** A label with a small tonal button, like the Move row of the Onchain Account card. */
@Composable
private fun OnchainActionRow(
    label: String,
    button: String,
    enabled: Boolean = true,
    onClick: () -> Unit,
) {
    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            label,
            style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        FilledTonalButton(
            onClick = onClick,
            enabled = enabled,
            shape = RoundedCornerShape(12.dp),
            colors =
                ButtonDefaults.filledTonalButtonColors(
                    containerColor = MaterialTheme.colorScheme.secondary.copy(alpha = 0.15f),
                    contentColor = MaterialTheme.colorScheme.secondary,
                ),
            contentPadding = PaddingValues(horizontal = 12.dp, vertical = 0.dp),
            modifier = Modifier.height(32.dp),
        ) {
            Text(button, fontSize = 13.sp)
        }
    }
}

/** One "+" row per pending onchain deposit. */
@Composable
private fun PendingReceiveRows(
    receives: List<PaymentRecord>,
    context: android.content.Context,
    btcPrice: Double,
    showBTC: Boolean,
) {
    receives.forEach { receive ->
        Spacer(Modifier.height(10.dp))
        PendingRow(
            "Receiving onchain...",
            receive.txid,
            context,
            amountSats = receive.amountSats,
            confirmations = receive.confirmations,
            requiredConfirmations = AppState.requiredConfirmationsForType(receive.paymentType),
            btcPrice = btcPrice,
            showBTC = showBTC,
            sign = "+",
        )
    }
}

@Composable
private fun PendingRow(
    text: String,
    txid: String?,
    context: android.content.Context,
    amountSats: Long? = null,
    confirmations: Int? = null,
    requiredConfirmations: Int? = null,
    btcPrice: Double = 0.0,
    showBTC: Boolean = false,
    sign: String = "",
) {
    // A real confirmation count gives concrete progress ("2/3 confirmations") instead of
    // a static hourglass that never changes for up to an hour on a fresh onchain deposit.
    // Only show progress once a txid is known — before that the confirmation tracker has
    // nothing to count yet, and an empty ring next to "0/3" would read as stalled rather
    // than as not-yet-detected.
    val progress =
        if (
            txid != null &&
                confirmations != null &&
                requiredConfirmations != null &&
                requiredConfirmations > 0
        ) {
            (confirmations.toFloat() / requiredConfirmations.toFloat()).coerceIn(0f, 1f)
        } else null

    Row(
        verticalAlignment = Alignment.CenterVertically,
        modifier = Modifier.fillMaxWidth(),
    ) {
        if (progress != null) {
            CircularProgressIndicator(
                progress = { progress },
                modifier = Modifier.size(14.dp),
                strokeWidth = 2.dp,
                color = MaterialTheme.colorScheme.primary,
                trackColor = MaterialTheme.colorScheme.primary.copy(alpha = 0.15f),
            )
        } else {
            Text("\u231B", fontSize = 14.sp)
        }
        Spacer(Modifier.width(8.dp))
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text,
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            val amountText = PendingAmountFormatter.amountText(amountSats, btcPrice, sign, showBTC)
            val amountPrefix = if (amountText != null) "$amountText \u00b7 " else ""
            val caption =
                when {
                    progress != null -> {
                        val count =
                            ConfirmationLabels.count(confirmations ?: 0, requiredConfirmations ?: 0)
                        "$amountPrefix$count confirmations"
                    }
                    txid == null -> "${amountPrefix}pending confirmation"
                    amountText != null -> amountPrefix.removeSuffix(" \u00b7 ")
                    else -> null
                }
            if (caption != null) {
                Text(
                    caption,
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.6f),
                )
            }
        }
        if (txid != null) {
            IconButton(
                onClick = {
                    context.openInAppBrowser(
                        "https://mempool.space/tx/${txid.substringBefore(":")}"
                    )
                },
                modifier = Modifier.size(28.dp),
            ) {
                Icon(
                    Icons.AutoMirrored.Filled.OpenInNew,
                    contentDescription = "View on explorer",
                    modifier = Modifier.size(16.dp),
                    tint = MaterialTheme.colorScheme.primary,
                )
            }
        }
    }
}
