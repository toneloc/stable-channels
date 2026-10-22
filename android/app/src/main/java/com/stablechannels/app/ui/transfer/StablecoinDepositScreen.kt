package com.stablechannels.app.ui.transfer

import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Check
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.stablechannels.app.AppState
import com.stablechannels.app.services.OnboardingSwapError
import com.stablechannels.app.services.SwapAttempt
import com.stablechannels.app.services.SwapState
import com.stablechannels.app.services.WalletErrorMessages
import com.stablechannels.app.ui.home.generateQRCode
import com.stablechannels.app.ui.theme.LocalSemanticColors
import com.stablechannels.app.util.usdFormatted
import kotlin.coroutines.cancellation.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

private const val STATUS_POLL_MS = 10_000L

/**
 * Stateful host for a stablecoin swap in progress: polls status while visible and shows the screen
 * for the current state. Success needs nothing here: LDK's PaymentReceived flashes the balance and
 * HomeScreen closes the Receive sheet, exactly as for a Lightning payment.
 */
@Composable
fun StablecoinSwapScreen(appState: AppState, onClose: () -> Unit, onStartAgain: () -> Unit) {
    val session by appState.onboardingSwap.collectAsState()
    val attempt = session?.attempt
    val scope = rememberCoroutineScope()
    var pollError by remember { mutableStateOf<String?>(null) }
    var now by remember { mutableLongStateOf(System.currentTimeMillis() / 1000) }
    var refundAddress by remember { mutableStateOf("") }
    var refundSubmitting by remember { mutableStateOf(false) }
    var refundError by remember { mutableStateOf<String?>(null) }

    LaunchedEffect(Unit) {
        while (true) {
            now = System.currentTimeMillis() / 1000
            delay(1000)
        }
    }
    LaunchedEffect(session?.pending?.paymentHash) {
        while (appState.onboardingSwap.value?.attempt?.state?.isTerminal != true) {
            pollError =
                try {
                    withContext(Dispatchers.IO) { appState.refreshOnboardingSwap() }
                    null
                } catch (e: CancellationException) {
                    throw e
                } catch (e: OnboardingSwapError) {
                    e.message
                } catch (e: Exception) {
                    WalletErrorMessages.operation(e, "Couldn't refresh the payment status.")
                }
            delay(STATUS_POLL_MS)
        }
    }

    val forgetAnd: (() -> Unit) -> () -> Unit = { next ->
        {
            session?.pending?.paymentHash?.let { hash ->
                scope.launch(Dispatchers.IO) { appState.forgetOnboardingSwap(hash) }
            }
            next()
        }
    }

    when {
        attempt == null -> StablecoinLoadingView(error = pollError, onClose = onClose)
        attempt.state == SwapState.EXPIRED ->
            StablecoinExpiredView(
                onStartAgain = forgetAnd(onStartAgain),
                onClose = forgetAnd(onClose),
            )
        attempt.state in REFUND_STATES ->
            StablecoinRefundView(
                attempt = attempt,
                address = refundAddress,
                onAddressChange = {
                    refundAddress = it
                    refundError = null
                },
                isSubmitting = refundSubmitting,
                error = refundError,
                onSubmit = {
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
                onClose = if (attempt.state == SwapState.REFUNDED) forgetAnd(onClose) else onClose,
            )
        attempt.state == SwapState.ATTENTION ||
            attempt.state == SwapState.FAILED ||
            attempt.state == SwapState.UNKNOWN ->
            StablecoinAttentionView(attempt, onClose = onClose)
        else -> {
            KeepScreenOn()
            StablecoinDepositScreen(
                attempt = attempt,
                nowSecs = now,
                statusError = pollError,
                onClose = onClose,
            )
        }
    }
}

internal val REFUND_STATES =
    setOf(SwapState.REFUND_REQUIRED, SwapState.REFUND_PENDING, SwapState.REFUNDED)

/**
 * Deposit instructions and live progress. Once the exchange has seen the deposit, the address and
 * QR are removed so nobody sends twice.
 */
@Composable
fun StablecoinDepositScreen(
    attempt: SwapAttempt,
    nowSecs: Long,
    statusError: String?,
    onClose: () -> Unit,
) {
    val waiting = attempt.state == SwapState.AWAITING_DEPOSIT
    val secondsLeft = attempt.expiresAt - nowSecs

    Column(
        modifier =
            Modifier.fillMaxWidth()
                .navigationBarsPadding()
                .verticalScroll(rememberScrollState())
                .padding(24.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        StablecoinToolbar(title = "Send ${attempt.coin}", onDone = onClose)
        Spacer(Modifier.height(8.dp))

        if (waiting) {
            Text(
                "Send exactly",
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Row(verticalAlignment = Alignment.Bottom) {
                Text(attempt.depositAmount, fontSize = 40.sp, fontWeight = FontWeight.Bold)
                Spacer(Modifier.width(6.dp))
                Text(
                    attempt.coin,
                    fontSize = 22.sp,
                    fontWeight = FontWeight.SemiBold,
                    modifier = Modifier.padding(bottom = 6.dp),
                )
            }
            Row(verticalAlignment = Alignment.CenterVertically) {
                CoinBadge(attempt.coin, size = 18)
                Spacer(Modifier.width(6.dp))
                Text(
                    "on the ${attempt.network} network",
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            exchangeFeeUsd(attempt.fee)?.let { fee ->
                Spacer(Modifier.height(4.dp))
                Text(
                    "Exchange fee ≈ ${fee.usdFormatted()}",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            Spacer(Modifier.height(20.dp))

            // QR stays dark-on-white in both themes so every scanner reads it.
            val qr = remember(attempt.depositAddress) { generateQRCode(attempt.depositAddress) }
            if (qr != null) {
                Box(
                    modifier =
                        Modifier.background(Color.White, RoundedCornerShape(16.dp))
                            .border(
                                1.dp,
                                MaterialTheme.colorScheme.outlineVariant,
                                RoundedCornerShape(16.dp),
                            )
                            .padding(12.dp)
                ) {
                    Image(
                        bitmap = qr.asImageBitmap(),
                        contentDescription = "Deposit address QR code",
                        modifier = Modifier.size(196.dp),
                    )
                }
            }
            Spacer(Modifier.height(20.dp))

            GroupedCard {
                CopyRow(
                    label = "Amount",
                    display = attempt.depositAmount,
                    copyValue = attempt.depositAmount,
                    trailing = attempt.coin,
                )
                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                CopyRow(
                    label = "${attempt.network} address",
                    display = attempt.depositAddress,
                    monospace = true,
                )
                attempt.depositMemo?.let { memo ->
                    HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                    CopyRow(label = "Memo (required)", display = memo)
                }
            }
            Spacer(Modifier.height(12.dp))
            NetworkWarningCard(
                attempt.networkWarningTitle,
                attempt.networkWarning,
                attempt.depositRisk,
            )
            Spacer(Modifier.height(16.dp))
            Text(
                if (secondsLeft > 0) "Send within ${countdownText(secondsLeft)}"
                else "Waiting for the exchange to confirm…",
                style = MaterialTheme.typography.titleSmall,
                fontWeight = FontWeight.SemiBold,
            )
            Spacer(Modifier.height(20.dp))
        } else {
            Spacer(Modifier.height(8.dp))
            Text(
                "${attempt.depositAmount} ${attempt.coin}",
                fontSize = 32.sp,
                fontWeight = FontWeight.Bold,
            )
            Text(
                "received on ${attempt.network}",
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Spacer(Modifier.height(24.dp))
        }

        SwapStepper(attempt.state)

        Spacer(Modifier.height(20.dp))
        InfoNote(
            "Keep Stable Channels open until this finishes. Your account opens the moment the bitcoin arrives."
        )
        statusError?.let {
            Spacer(Modifier.height(8.dp))
            Text(
                it,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.error,
            )
        }
    }
}

private val STEPS =
    listOf("Waiting for deposit", "Confirming", "Converting", "Sending to your wallet", "Done")

private fun stepIndex(state: SwapState): Int =
    when (state) {
        SwapState.AWAITING_DEPOSIT -> 0
        SwapState.CONFIRMING -> 1
        SwapState.EXCHANGING -> 2
        SwapState.PAYING_INVOICE -> 3
        // "completed" is the exchange's word; the last step stays in progress until this wallet
        // receives the bitcoin, which closes the sheet.
        else -> 4
    }

/** Vertical progress list: completed steps checked, the current one spinning, the rest dimmed. */
@Composable
internal fun SwapStepper(state: SwapState) {
    val current = stepIndex(state)
    val success = LocalSemanticColors.current.success
    val muted = MaterialTheme.colorScheme.outline
    GroupedCard {
        Column(modifier = Modifier.padding(horizontal = 16.dp, vertical = 8.dp)) {
            STEPS.forEachIndexed { i, label ->
                Row(
                    modifier = Modifier.fillMaxWidth().padding(vertical = 8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Box(Modifier.size(22.dp), contentAlignment = Alignment.Center) {
                        when {
                            i < current ->
                                Box(
                                    Modifier.size(22.dp).background(success, CircleShape),
                                    contentAlignment = Alignment.Center,
                                ) {
                                    Icon(
                                        Icons.Default.Check,
                                        contentDescription = null,
                                        tint = Color.White,
                                        modifier = Modifier.size(14.dp),
                                    )
                                }
                            i == current ->
                                CircularProgressIndicator(
                                    modifier = Modifier.size(20.dp),
                                    strokeWidth = 2.dp,
                                    color = MaterialTheme.colorScheme.primary,
                                )
                            else -> Box(Modifier.size(12.dp).border(2.dp, muted, CircleShape))
                        }
                    }
                    Spacer(Modifier.width(14.dp))
                    Text(
                        label,
                        style = MaterialTheme.typography.bodyMedium,
                        fontWeight = if (i == current) FontWeight.SemiBold else FontWeight.Normal,
                        color =
                            if (i > current)
                                MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.6f)
                            else MaterialTheme.colorScheme.onSurface,
                    )
                }
            }
        }
    }
}

@Composable
private fun StablecoinLoadingView(error: String?, onClose: () -> Unit) {
    Column(
        modifier = Modifier.fillMaxWidth().padding(24.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        StablecoinToolbar(title = "Pay with Stablecoins", onDone = onClose)
        Spacer(Modifier.height(80.dp))
        CircularProgressIndicator()
        Spacer(Modifier.height(16.dp))
        Text(
            error ?: "Loading your payment…",
            style = MaterialTheme.typography.bodyMedium,
            color =
                if (error != null) MaterialTheme.colorScheme.error
                else MaterialTheme.colorScheme.onSurfaceVariant,
            textAlign = TextAlign.Center,
        )
    }
}

// ─── Previews ────────────────────────────────────────────────────────────────

@StablecoinPreviews
@Composable
private fun DepositTronPreview() {
    StablecoinPreviewSurface {
        StablecoinDepositScreen(
            attempt = StablecoinSamples.attempt(SwapState.AWAITING_DEPOSIT),
            nowSecs = StablecoinSamples.NOW,
            statusError = null,
            onClose = {},
        )
    }
}

@StablecoinPreviews
@Composable
private fun DepositEthereumPreview() {
    StablecoinPreviewSurface {
        StablecoinDepositScreen(
            attempt = StablecoinSamples.attempt(SwapState.AWAITING_DEPOSIT, ethereum = true),
            nowSecs = StablecoinSamples.NOW,
            statusError = null,
            onClose = {},
        )
    }
}

@StablecoinPreviews
@Composable
private fun DepositConvertingPreview() {
    StablecoinPreviewSurface {
        StablecoinDepositScreen(
            attempt = StablecoinSamples.attempt(SwapState.EXCHANGING),
            nowSecs = StablecoinSamples.NOW,
            statusError = null,
            onClose = {},
        )
    }
}

@StablecoinPreviews
@Composable
private fun DepositSendingPreview() {
    StablecoinPreviewSurface {
        StablecoinDepositScreen(
            attempt = StablecoinSamples.attempt(SwapState.PAYING_INVOICE),
            nowSecs = StablecoinSamples.NOW,
            statusError = null,
            onClose = {},
        )
    }
}
