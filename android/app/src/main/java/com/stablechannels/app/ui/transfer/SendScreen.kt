package com.stablechannels.app.ui.transfer

import android.content.Context
import android.content.ContextWrapper
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.net.Uri
import android.util.Log
import android.widget.Toast
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material.icons.filled.Link
import androidx.compose.material.icons.filled.PhotoLibrary
import androidx.compose.material.icons.filled.QrCodeScanner
import androidx.compose.material.icons.filled.QuestionMark
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.fragment.app.FragmentActivity
import com.google.mlkit.vision.barcode.BarcodeScannerOptions
import com.google.mlkit.vision.barcode.BarcodeScanning
import com.google.mlkit.vision.barcode.common.Barcode
import com.google.mlkit.vision.common.InputImage
import com.stablechannels.app.AppState
import com.stablechannels.app.domain.send.Bip21Parser
import com.stablechannels.app.domain.send.BitcoinNetwork
import com.stablechannels.app.domain.send.PaymentDestinationClassifier
import com.stablechannels.app.services.AppAccessPreferencesManager
import com.stablechannels.app.services.BiometricService
import com.stablechannels.app.services.LdkLightningInvoiceDecoder
import com.stablechannels.app.services.WalletErrorMessages
import com.stablechannels.app.services.toDomain
import com.stablechannels.app.ui.components.DoneButton
import com.stablechannels.app.ui.components.InkButton
import com.stablechannels.app.ui.components.NeutralTextButton
import com.stablechannels.app.ui.components.PaymentResultControls
import com.stablechannels.app.ui.scanner.QRScannerScreen
import com.stablechannels.app.ui.theme.LocalDarkTheme
import com.stablechannels.app.util.Constants
import com.stablechannels.app.util.InputSanitizer
import com.stablechannels.app.util.OfflineMessages
import com.stablechannels.app.util.QRCodeUtils
import com.stablechannels.app.util.btcSpacedFormatted
import com.stablechannels.app.util.usdFormatted
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.tasks.await
import kotlinx.coroutines.withContext
import org.lightningdevkit.ldknode.Bolt11Invoice
import org.lightningdevkit.ldknode.Offer

private const val TAG = "SendScreen"

// Cap the longest side of a decoded photo-picker image to avoid OutOfMemoryError
// on very large photos before handing it to ML Kit.
private const val MAX_QR_DECODE_DIMENSION_PX = 2000

enum class InputType {
    BOLT11,
    BOLT12,
    ONCHAIN,
    UNKNOWN,
}

/**
 * Decodes a [Bitmap] from a picked image [Uri], downsampling it so its longest side does not exceed
 * [maxDimension]. Avoids OutOfMemoryError on very large photos and avoids relying on
 * [InputImage.fromFilePath], which opens the content URI stream twice (once for bounds/EXIF, once
 * for pixel data) and can throw FileNotFoundException on some OEM content providers for
 * photo-picker URIs. Returns null if the URI could not be opened or decoded.
 */
private fun decodeSampledBitmap(context: Context, uri: Uri, maxDimension: Int): Bitmap? {
    val resolver = context.contentResolver

    // inJustDecodeBounds only fills outWidth/outHeight and always returns a null bitmap, so
    // detect success from the stream opening and the resulting dimensions, not the return value.
    val boundsOptions = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    val opened =
        resolver.openInputStream(uri)?.use { stream ->
            BitmapFactory.decodeStream(stream, null, boundsOptions)
            true
        } ?: false
    if (!opened || boundsOptions.outWidth <= 0 || boundsOptions.outHeight <= 0) return null

    var sampleSize = 1
    val width = boundsOptions.outWidth
    val height = boundsOptions.outHeight
    if (width > maxDimension || height > maxDimension) {
        val halfWidth = width / 2
        val halfHeight = height / 2
        while (
            (halfWidth / sampleSize) >= maxDimension || (halfHeight / sampleSize) >= maxDimension
        ) {
            sampleSize *= 2
        }
    }

    val decodeOptions = BitmapFactory.Options().apply { inSampleSize = sampleSize }
    return resolver.openInputStream(uri)?.use { stream ->
        BitmapFactory.decodeStream(stream, null, decodeOptions)
    }
}

/** USD → sats through a trusted accounting price, with finiteness/overflow guards (iOS parity). */
internal fun accountingSatsFromUSD(usd: Double, accountingPrice: Double): Long? {
    if (accountingPrice <= 0.0 || usd <= 0.0) return null
    val sats = usd / accountingPrice * Constants.SATS_IN_BTC
    if (!sats.isFinite() || sats < 1.0 || sats >= Long.MAX_VALUE.toDouble()) return null
    return sats.toLong()
}

internal fun accountingMsatFromUSD(usd: Double, accountingPrice: Double): Long? {
    if (accountingPrice <= 0.0 || usd <= 0.0) return null
    val msat = usd / accountingPrice * Constants.SATS_IN_BTC * 1_000
    if (!msat.isFinite() || msat < 1.0 || msat >= Long.MAX_VALUE.toDouble()) return null
    return msat.toLong()
}

private const val UNTRUSTED_PRICE_MESSAGE = "A trusted BTC/USD price is required"

@Composable
fun SendScreen(
    appState: AppState,
    initialDestination: String = "",
    initialAmount: String = "",
    onDismiss: () -> Unit,
) {
    var input by remember { mutableStateOf(initialDestination) }
    var pendingAmount by remember { mutableStateOf(initialAmount) }
    val hasRequestedAmount = initialAmount.isNotBlank()
    var amountUSDStr by remember { mutableStateOf("") }
    var amountField by remember { mutableStateOf(TextFieldValue("")) }
    var isSendMax by remember { mutableStateOf(false) }
    var isSending by remember { mutableStateOf(false) }
    var result by remember { mutableStateOf<String?>(null) }
    var pendingPaymentId by remember { mutableStateOf<String?>(null) }
    var attemptStartedAtNanos by remember { mutableLongStateOf(0L) }
    var error by remember { mutableStateOf<String?>(null) }
    var showScanner by remember { mutableStateOf(false) }
    var isExtractingQR by remember { mutableStateOf(false) }
    // Bumped by each photo import and each typed or scanned To value. An import fills the field
    // only if it is still the latest, so a slow one can't overwrite a newer value.
    var photoImportId by remember { mutableIntStateOf(0) }
    var feeRateSatVb by remember { mutableStateOf<Long?>(null) }
    val scope = rememberCoroutineScope()
    val context = LocalContext.current
    val activity = context.findActivity()
    val btcPrice by appState.priceService.currentPrice.collectAsState()
    // Amount derivation and send enablement track the trusted accounting price, so an untrusted
    // oracle state is visible (blank sats, disabled button) before tapping — iOS parity.
    val accountingBtcPrice by appState.priceService.accountingPrice.collectAsState()
    val lightningSats by appState.lightningBalanceSats.collectAsState()
    val spendableOnchainSats by appState.spendableOnchainSats.collectAsState()
    val paymentOutcomes by appState.paymentOutcomes.collectAsState()
    val paymentOutcome =
        pendingPaymentId
            ?.let { paymentOutcomes[it] }
            ?.takeIf { it.belongsToAttempt(attemptStartedAtNanos) }
    val isPaymentPending =
        PaymentResultControls.isLightningPending(
            pendingPaymentId,
            paymentOutcome,
            attemptStartedAtNanos,
        )

    LaunchedEffect(pendingPaymentId, attemptStartedAtNanos) {
        val pid = pendingPaymentId ?: return@LaunchedEffect
        while (
            appState.paymentOutcomes.value[pid]?.belongsToAttempt(attemptStartedAtNanos) != true
        ) {
            appState.refreshPaymentOutcome(pid, attemptStartedAtNanos)
            kotlinx.coroutines.delay(2_000)
        }
    }

    // The event can arrive before the send call returns. Retain it by payment ID so
    // a stale result or a background settlement cannot complete this payment's UI.
    LaunchedEffect(paymentOutcome, result) {
        if (pendingPaymentId != null && paymentOutcome != null) {
            if (paymentOutcome.succeeded) {
                result = paymentOutcome.message
                error = null
            } else {
                result = null
                error = paymentOutcome.message
            }
        }
    }

    val classifier = remember { PaymentDestinationClassifier(LdkLightningInvoiceDecoder) }
    val walletNetwork = appState.nodeService.activeNetwork?.toDomain() ?: BitcoinNetwork.BITCOIN
    val inputState =
        remember(input, walletNetwork) { sendInputState(input, walletNetwork, classifier) }
    // The USD-only on-chain editor normally drops URI parameters. If the request supplies
    // its own amount, require manual entry so a draft can never silently replace that amount.
    val uriAmount =
        remember(input) {
            if (hasRequestedAmount) Bip21Parser.parse(input.trim())?.amountSats else null
        }
    val inputType = (inputState as? SendInputState.Recognised)?.type ?: InputType.UNKNOWN

    // The amount belongs to the destination it was typed for.
    var amountOwnerKey by remember { mutableStateOf<String?>(null) }
    LaunchedEffect(inputState, uriAmount) {
        val owner = amountOwnerAfter(amountOwnerKey, inputState)
        amountOwnerKey = owner.key
        if (owner.clearAmount || uriAmount != null) {
            amountUSDStr = ""
            isSendMax = false
        }
        // Bind a requested amount once, even when the user supplies the destination later by QR.
        if (pendingAmount.isNotEmpty() && inputState is SendInputState.Recognised) {
            if (uriAmount == null) amountUSDStr = pendingAmount
            pendingAmount = ""
        }
    }

    val parsedBolt11Msat =
        remember(inputState) {
            if (inputState !is SendInputState.Recognised || inputType != InputType.BOLT11) null
            else
                try {
                    Bolt11Invoice.fromStr(inputState.payload).amountMilliSatoshis()?.toLong()
                } catch (_: Exception) {
                    null
                }
        }

    val isAmountlessBolt11 =
        inputType == InputType.BOLT11 && parsedBolt11Msat == null && input.isNotBlank()

    val enteredUSD = amountUSDStr.toDoubleOrNull() ?: 0.0
    val manualAmountMsat: Long = accountingMsatFromUSD(enteredUSD, accountingBtcPrice) ?: 0L
    val manualAmountSats = manualAmountMsat / 1000

    // A fixed invoice controls the payment. Never silently substitute its value for a request.
    val fixedInvoiceWithRequest = (parsedBolt11Msat ?: 0) > 0 && hasRequestedAmount
    val ownsAmount = inputState is SendInputState.Recognised && amountOwnerKey == inputState.key
    var acceptedInvoice by remember(input) { mutableStateOf(false) }
    val needsAmount =
        when {
            inputType == InputType.BOLT11 && !isAmountlessBolt11 -> false
            else -> manualAmountMsat == 0L
        }

    val displaySats: Long =
        when (inputType) {
            InputType.BOLT11 ->
                if ((parsedBolt11Msat ?: 0) > 0) (parsedBolt11Msat ?: 0) / 1000
                else manualAmountSats
            InputType.BOLT12,
            InputType.ONCHAIN -> manualAmountSats
            InputType.UNKNOWN -> 0
        }
    fun saturatingMultiply(lhs: Long, rhs: Long): Long {
        if (lhs <= 0L || rhs <= 0L) return 0L
        return if (lhs > Long.MAX_VALUE / rhs) Long.MAX_VALUE else lhs * rhs
    }

    fun saturatingAdd(lhs: Long, rhs: Long): Long {
        if (lhs >= Long.MAX_VALUE - rhs) return Long.MAX_VALUE
        return lhs + rhs
    }

    val displayUSD =
        if (btcPrice > 0 && displaySats > 0)
            (displaySats.toDouble() / Constants.SATS_IN_BTC) * btcPrice
        else null
    val forwardingChannel = appState.nodeService.channels.firstOrNull { it.isChannelReady }
    val forwardingFeeBaseMsat =
        forwardingChannel?.counterparty?.forwardingInfo?.feeBaseMsat?.toLong()
            ?: Constants.LIGHTNING_DEFAULT_FORWARDING_FEE_BASE_MSAT
    val forwardingFeeProportionalMillionths =
        forwardingChannel?.counterparty?.forwardingInfo?.feeProportionalMillionths?.toLong()
            ?: Constants.LIGHTNING_DEFAULT_FORWARDING_FEE_PROPORTIONAL_MILLIONTHS
    val lightningFeeSats =
        if (displaySats > 0) {
            val amountMsat = saturatingMultiply(displaySats, 1_000L)
            val proportionalMsat =
                saturatingMultiply(amountMsat, forwardingFeeProportionalMillionths) / 1_000_000L
            val feeMsat = saturatingAdd(forwardingFeeBaseMsat, proportionalMsat)
            saturatingAdd(feeMsat, 999L) / 1_000L
        } else {
            0L
        }
    val lightningFeeText =
        if (lightningFeeSats == 0L) {
            "Expected fee: none"
        } else if (lightningFeeSats > 0) {
            val feeUsd =
                if (btcPrice > 0) {
                    " (${((lightningFeeSats.toDouble() / Constants.SATS_IN_BTC) * btcPrice).usdFormatted()})"
                } else {
                    ""
                }
            "Expected fee: ~${lightningFeeSats.btcSpacedFormatted()} BTC$feeUsd"
        } else {
            "Expected fee: depends on amount"
        }
    val onchainVbytes =
        if (isSendMax) Constants.ESTIMATED_ONCHAIN_SEND_ALL_VBYTES
        else Constants.ESTIMATED_ONCHAIN_SEND_VBYTES
    val onchainFeeText =
        feeRateSatVb?.let { rate ->
            val feeSats = rate * onchainVbytes
            "Expected network fee: ~${feeSats.btcSpacedFormatted()} BTC ($rate sat/vB)"
        } ?: "Estimating network fee..."

    LaunchedEffect(inputType) {
        if (inputType == InputType.ONCHAIN && feeRateSatVb == null) {
            feeRateSatVb = withContext(Dispatchers.IO) { appState.currentFeeRateSatVb() ?: 2L }
        }
    }

    // Defensive reset: if the screen is disposed while isPickingMedia is still true (e.g. the
    // picker result callback never fires), don't leave the flag stuck for the process lifetime.
    DisposableEffect(Unit) {
        onDispose { appState.isPickingMedia = false }
    }

    // Typing or scanning drops any photo import that is still running.
    fun setInputFromUser(value: String) {
        photoImportId++
        isExtractingQR = false
        input = value
    }

    // Photo picker launcher for QR extraction (Task 7.4)
    val photoPickerLauncher =
        rememberLauncherForActivityResult(contract = ActivityResultContracts.PickVisualMedia()) {
            uri ->
            appState.isPickingMedia = false
            if (uri == null) return@rememberLauncherForActivityResult

            val importId = ++photoImportId
            isExtractingQR = true
            scope.launch {
                // An import replaced while it ran shows no message.
                fun showToast(message: String) {
                    if (importId == photoImportId) {
                        Toast.makeText(context, message, Toast.LENGTH_LONG).show()
                    }
                }
                try {
                    val bitmap =
                        withContext(Dispatchers.IO) {
                            decodeSampledBitmap(context, uri, MAX_QR_DECODE_DIMENSION_PX)
                        }
                    if (bitmap == null) {
                        Log.w(TAG, "Could not decode a bitmap from picked image URI: $uri")
                        showToast("Could not read the selected image")
                        return@launch
                    }

                    val inputImage = InputImage.fromBitmap(bitmap, 0)
                    val options =
                        BarcodeScannerOptions.Builder()
                            .setBarcodeFormats(Barcode.FORMAT_QR_CODE)
                            .build()
                    val scanner = BarcodeScanning.getClient(options)

                    val barcodes =
                        try {
                            scanner.process(inputImage).await()
                        } catch (e: Exception) {
                            Log.w(TAG, "QR barcode scan failed: ${e.message}", e)
                            showToast("No QR code was found in that image")
                            return@launch
                        }
                    // The user typed, scanned or picked another photo while this one was decoding.
                    if (importId != photoImportId) return@launch

                    val rawValues = barcodes.mapNotNull { it.rawValue }.filter { it.isNotBlank() }
                    // Find first valid payment string
                    val validPayload = rawValues.firstOrNull {
                        QRCodeUtils.isValidPaymentString(QRCodeUtils.stripUriPrefix(it))
                    }

                    when {
                        validPayload != null ->
                            input =
                                if (hasRequestedAmount) validPayload
                                else QRCodeUtils.stripUriPrefix(validPayload)
                        // A bitcoin: URI with a req- condition the wallet can't meet.
                        rawValues.any { QRCodeUtils.stripUriPrefix(it).isEmpty() } ->
                            showToast("This wallet can't pay this QR code")
                        barcodes.isNotEmpty() ->
                            showToast(
                                "QR code found, but it's not a Lightning invoice or Bitcoin address"
                            )
                        else -> showToast("No QR code was found in that image")
                    }
                } catch (e: Exception) {
                    Log.w(TAG, "Failed to read image for QR extraction: ${e.message}", e)
                    showToast("Could not read the selected image")
                } finally {
                    if (importId == photoImportId) isExtractingQR = false
                }
            }
        }

    // Show full-screen scanner overlay (Task 7.5)
    if (showScanner) {
        QRScannerScreen(
            preserveRequest = hasRequestedAmount,
            onResult = { decoded ->
                setInputFromUser(decoded)
                showScanner = false
            },
            onCancel = {
                showScanner = false
            },
        )
        return
    }

    val isDark = MaterialTheme.colorScheme.background == Color.Black
    Column(
        modifier =
            Modifier.fillMaxSize()
                .navigationBarsPadding()
                .imePadding()
                .verticalScroll(rememberScrollState())
                .padding(24.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        // Header row
        Box(modifier = Modifier.fillMaxWidth().height(56.dp)) {
            if (result == null || isPaymentPending) {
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
                    Text(
                        if (result == null) "Cancel" else "Close",
                        style = MaterialTheme.typography.bodyMedium,
                    )
                }
            }
            Text(
                text = "Send",
                style = MaterialTheme.typography.titleMedium,
                fontWeight = FontWeight.Bold,
                modifier = Modifier.align(Alignment.Center),
            )
            if (result == null) {
                Row(
                    modifier =
                        Modifier.align(Alignment.CenterEnd)
                            .background(
                                color =
                                    if (isDark) {
                                        MaterialTheme.colorScheme.surfaceVariant
                                    } else {
                                        Color(0xFFE5E5EA)
                                    },
                                shape = RoundedCornerShape(20.dp),
                            )
                            .padding(horizontal = 4.dp, vertical = 2.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    // Photo library button
                    IconButton(
                        onClick = {
                            // Set the flag only after launch() returns, so a thrown exception
                            // (e.g. launcher unregistered) never leaves it stuck true.
                            photoPickerLauncher.launch(
                                PickVisualMediaRequest(
                                    ActivityResultContracts.PickVisualMedia.ImageOnly
                                )
                            )
                            appState.isPickingMedia = true
                        },
                        modifier = Modifier.size(36.dp),
                    ) {
                        Icon(
                            imageVector = Icons.Default.PhotoLibrary,
                            contentDescription = "Import from photo library",
                            tint = MaterialTheme.colorScheme.primary,
                            modifier = Modifier.size(18.dp),
                        )
                    }

                    // Divider
                    Box(
                        modifier =
                            Modifier.width(0.5.dp)
                                .height(20.dp)
                                .background(
                                    color =
                                        if (isDark) {
                                            Color(0xFF38383A)
                                        } else {
                                            Color(0xFFC7C7CC)
                                        }
                                )
                    )

                    // QR Scanner button
                    IconButton(
                        onClick = { showScanner = true },
                        modifier = Modifier.size(36.dp),
                    ) {
                        Icon(
                            imageVector = Icons.Default.QrCodeScanner,
                            contentDescription = "Scan QR code",
                            tint = MaterialTheme.colorScheme.primary,
                            modifier = Modifier.size(18.dp),
                        )
                    }
                }
            }
        }

        Spacer(Modifier.height(16.dp))

        if (result != null) {
            Spacer(Modifier.height(40.dp))
            if (isPaymentPending) {
                CircularProgressIndicator(
                    modifier = Modifier.size(64.dp),
                    color = Color(0xFFF59E0B),
                    strokeWidth = 4.dp,
                )
            } else {
                Icon(
                    imageVector = Icons.Filled.CheckCircle,
                    contentDescription = "Success",
                    tint = Color(0xFF10B981),
                    modifier = Modifier.size(64.dp),
                )
            }
            Spacer(Modifier.height(16.dp))
            Text(
                text = if (isPaymentPending) "Sending..." else "Sent!",
                style = MaterialTheme.typography.headlineMedium,
                fontWeight = FontWeight.Bold,
            )
            Spacer(Modifier.height(12.dp))
            Card(
                colors =
                    CardDefaults.cardColors(
                        containerColor =
                            if (LocalDarkTheme.current) {
                                MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.3f)
                            } else {
                                Color(0xFFF2F2F7)
                            }
                    ),
                shape = RoundedCornerShape(12.dp),
                modifier = Modifier.fillMaxWidth().padding(horizontal = 8.dp),
            ) {
                Text(
                    text = result!!,
                    style = MaterialTheme.typography.bodyMedium,
                    fontWeight = FontWeight.Medium,
                    modifier = Modifier.padding(16.dp),
                    textAlign = TextAlign.Center,
                )
            }
            Spacer(Modifier.weight(1f))
            if (!isPaymentPending) {
                DoneButton(onClick = onDismiss)
            }
        } else {
            // Loading indicator during photo QR extraction
            if (isExtractingQR) {
                Spacer(Modifier.height(8.dp))
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.Center,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp)
                    Spacer(Modifier.width(8.dp))
                    Text("Extracting QR code...", style = MaterialTheme.typography.bodySmall)
                }
                Spacer(Modifier.height(8.dp))
            }

            OutlinedTextField(
                value = input,
                onValueChange = { setInputFromUser(it) },
                label = { Text("To") },
                placeholder = { Text("Invoice or onchain address") },
                modifier = Modifier.fillMaxWidth(),
                minLines = 2,
                keyboardOptions =
                    KeyboardOptions(
                        capitalization = KeyboardCapitalization.None,
                        autoCorrectEnabled = false,
                    ),
            )

            // Color-coded input type indicator (Task 7.5)
            if (inputType != InputType.UNKNOWN) {
                Spacer(Modifier.height(4.dp))
                InputTypeIndicator(inputType)
            } else if (inputState is SendInputState.Rejected) {
                Spacer(Modifier.height(4.dp))
                Text(
                    inputState.message,
                    color = MaterialTheme.colorScheme.error,
                    style = MaterialTheme.typography.labelSmall,
                    modifier = Modifier.fillMaxWidth(),
                )
            }

            // Bolt11 with amount — show USD and BTC
            if (inputType == InputType.BOLT11 && (parsedBolt11Msat ?: 0) > 0) {
                Spacer(Modifier.height(8.dp))
                if (fixedInvoiceWithRequest) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Checkbox(acceptedInvoice, onCheckedChange = { acceptedInvoice = it })
                        val exactSats =
                            java.math.BigDecimal.valueOf(checkNotNull(parsedBolt11Msat), 3)
                                .stripTrailingZeros()
                                .toPlainString()
                        Text(
                            "You asked for $$initialAmount. Use the invoice amount of $exactSats sats?",
                            style = MaterialTheme.typography.bodyMedium,
                        )
                    }
                }
                displayUSD?.let {
                    Text(
                        it.usdFormatted(),
                        style = MaterialTheme.typography.titleMedium,
                        fontWeight = androidx.compose.ui.text.font.FontWeight.Bold,
                    )
                }
                Text(
                    displaySats.btcSpacedFormatted() + " BTC",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Spacer(Modifier.height(4.dp))
                Text(
                    lightningFeeText,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }

            if (inputType == InputType.ONCHAIN && uriAmount != null) {
                Text(
                    "The Bitcoin request specifies $uriAmount sats. You asked for $$initialAmount. Enter the USD amount and check the resulting BTC before sending.",
                    style = MaterialTheme.typography.bodyMedium,
                )
            }

            // Amount input (USD) — for amountless bolt11, bolt12, onchain
            if (
                isAmountlessBolt11 ||
                    inputType == InputType.BOLT12 ||
                    inputType == InputType.ONCHAIN
            ) {
                Spacer(Modifier.height(16.dp))
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(
                        "Amount (USD)",
                        style = MaterialTheme.typography.titleSmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    NeutralTextButton(
                        onClick = {
                            val maxUSD =
                                if (inputType == InputType.ONCHAIN) {
                                    val hasChannel =
                                        appState.nodeService.channels.any { it.isChannelReady }
                                    val maxSats =
                                        if (hasChannel) lightningSats else spendableOnchainSats
                                    (maxSats.toDouble() / Constants.SATS_IN_BTC) * btcPrice
                                } else {
                                    // The send turns USD into sats at the accounting price, so the
                                    // max uses it too, or the sats sent could go over it.
                                    val accountingPrice =
                                        appState.priceService.currentAccountingPrice()
                                    if (accountingPrice <= 0.0) {
                                        error = UNTRUSTED_PRICE_MESSAGE
                                        return@NeutralTextButton
                                    }
                                    // The whole channel balance, stable and native BTC, less the
                                    // routing fee ceiling, as on iOS.
                                    val outboundSats =
                                        appState.nodeService.channels
                                            .filter { it.isChannelReady }
                                            .takeIf { it.isNotEmpty() }
                                            ?.sumOf { it.outboundCapacityMsat.toLong() }
                                            ?.div(1000)
                                    SendMax.usd(
                                        SendMax.lightningSats(lightningSats, outboundSats),
                                        accountingPrice,
                                    )
                                }
                            amountUSDStr = String.format(java.util.Locale.US, "%.2f", maxUSD)
                            isSendMax = true
                        },
                        contentPadding = PaddingValues(horizontal = 8.dp, vertical = 4.dp),
                    ) {
                        Text("Send Max", style = MaterialTheme.typography.labelMedium)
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
                        value = InputSanitizer.fieldValue(amountUSDStr, amountField),
                        onValueChange = {
                            amountField = InputSanitizer.decimalEdit(it)
                            // A tap that only moves the cursor keeps Send Max.
                            if (amountField.text != amountUSDStr) isSendMax = false
                            amountUSDStr = amountField.text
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
                                if (amountUSDStr.isEmpty()) {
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

                if (manualAmountSats > 0) {
                    Spacer(Modifier.height(4.dp))
                    Text(
                        manualAmountSats.btcSpacedFormatted() + " BTC",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    Spacer(Modifier.height(4.dp))
                    Text(
                        if (inputType == InputType.ONCHAIN) onchainFeeText else lightningFeeText,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }

            error?.let {
                Spacer(Modifier.height(8.dp))
                Text(
                    it,
                    color = MaterialTheme.colorScheme.error,
                    style = MaterialTheme.typography.bodySmall,
                )
            }

            Spacer(Modifier.height(16.dp))
            Spacer(Modifier.weight(1f))
            InkButton(
                onClick = {
                    if (!appState.isOnline.value) {
                        error = OfflineMessages.SEND
                        return@InkButton
                    }
                    isSending = true
                    error = null
                    pendingPaymentId = null
                    attemptStartedAtNanos = System.nanoTime()
                    // Send what was on screen at the tap, even if it changes during auth.
                    val destination = input
                    val sendMax = isSendMax
                    scope.launch {
                        // Auth gate: check if authentication is required
                        val isOnChain = inputType == InputType.ONCHAIN
                        val requiresAuth =
                            AppAccessPreferencesManager.shouldRequireAuth(context, isOnChain)

                        if (requiresAuth && activity != null) {
                            val reason =
                                if (isOnChain) {
                                    "Confirm onchain withdrawal"
                                } else {
                                    "Confirm payment of ${displaySats.btcSpacedFormatted()} BTC"
                                }
                            val authResult = BiometricService.authenticate(activity, reason)
                            if (authResult != BiometricService.AuthResult.SUCCESS) {
                                error = "Authentication required to send"
                                isSending = false
                                return@launch
                            }
                        } else if (requiresAuth) {
                            // Activity not available (e.g., inside bottom sheet) — block send
                            error = "Authentication required to send"
                            isSending = false
                            return@launch
                        }

                        // Auth succeeded (or not required), proceed with send on IO thread
                        withContext(Dispatchers.IO) {
                            try {
                                appState.ensureLSPConnected()
                                val trimmed = QRCodeUtils.stripUriPrefix(destination)
                                val price = btcPrice
                                when (inputType) {
                                    InputType.BOLT11 -> {
                                        val invoice = Bolt11Invoice.fromStr(trimmed)
                                        val invoiceMsat =
                                            invoice.amountMilliSatoshis()?.toLong() ?: 0L
                                        val paymentId: String
                                        val actualMsat: Long
                                        val recordPrice: Double
                                        if (invoiceMsat > 0) {
                                            appState.ensureNoUnsettledSurplus(invoiceMsat)
                                            paymentId = appState.nodeService.sendPayment(invoice)
                                            actualMsat = invoiceMsat
                                            recordPrice = price
                                        } else {
                                            // Money movement converts USD at the trusted accounting
                                            // price, never the raw display price (iOS parity). The
                                            // same captured price is recorded so payment history
                                            // reflects the rate actually used.
                                            if (enteredUSD <= 0) throw Exception("Enter amount")
                                            val accountingPrice =
                                                appState.priceService.currentAccountingPrice()
                                            actualMsat =
                                                accountingMsatFromUSD(enteredUSD, accountingPrice)
                                                    ?: throw Exception(UNTRUSTED_PRICE_MESSAGE)
                                            recordPrice = accountingPrice
                                            appState.ensureNoUnsettledSurplus(actualMsat)
                                            paymentId =
                                                appState.nodeService.sendPaymentUsingAmount(
                                                    invoice,
                                                    actualMsat,
                                                )
                                        }
                                        pendingPaymentId = paymentId
                                        appState.recordOutgoingLightningPayment(
                                            paymentId,
                                            "lightning",
                                            actualMsat,
                                            recordPrice,
                                        )
                                        result = "Sending payment..."
                                    }
                                    InputType.BOLT12 -> {
                                        if (enteredUSD <= 0) throw Exception("Enter amount")
                                        val accountingPrice =
                                            appState.priceService.currentAccountingPrice()
                                        val sats =
                                            accountingSatsFromUSD(enteredUSD, accountingPrice)
                                                ?: throw Exception(UNTRUSTED_PRICE_MESSAGE)
                                        val offer = Offer.fromStr(trimmed)
                                        appState.ensureNoUnsettledSurplus(sats * 1000)
                                        val paymentId =
                                            appState.nodeService.sendBolt12UsingAmount(
                                                offer,
                                                sats * 1000,
                                            )
                                        pendingPaymentId = paymentId
                                        appState.recordOutgoingLightningPayment(
                                            paymentId,
                                            "bolt12",
                                            sats * 1000,
                                            accountingPrice,
                                        )
                                        result = "Sending payment..."
                                    }
                                    InputType.ONCHAIN -> {
                                        if (enteredUSD <= 0) throw Exception("Enter amount")
                                        val accountingPrice =
                                            appState.priceService.currentAccountingPrice()
                                        val sats =
                                            accountingSatsFromUSD(enteredUSD, accountingPrice)
                                                ?: throw Exception(UNTRUSTED_PRICE_MESSAGE)
                                        val hasChannel =
                                            appState.nodeService.channels.any { it.isChannelReady }
                                        if (hasChannel) {
                                            val sc = appState.stableChannel.value
                                            appState.beginSpliceOut(sats, trimmed, accountingPrice)
                                            try {
                                                appState.nodeService.spliceOut(
                                                    sc.userChannelId,
                                                    sc.counterparty,
                                                    trimmed,
                                                    sats,
                                                )
                                            } catch (e: Exception) {
                                                appState.cancelPendingSpliceStart()
                                                throw e
                                            }
                                            result = "Splice-out initiated"
                                        } else {
                                            val txid =
                                                if (sendMax) {
                                                    appState.nodeService.sendAllOnchain(trimmed)
                                                } else {
                                                    appState.nodeService.sendOnchain(trimmed, sats)
                                                }
                                            appState.onchainSendBroadcasted(
                                                sats,
                                                isSendAll = sendMax,
                                                txid = txid,
                                            )
                                            appState.recordPendingOnchainSend(
                                                txid,
                                                sats * 1000,
                                                accountingPrice,
                                                trimmed,
                                            )
                                            result = "Onchain tx sent: $txid"
                                        }
                                    }
                                    InputType.UNKNOWN ->
                                        throw Exception("Enter a valid invoice, offer, or address")
                                }
                            } catch (e: Exception) {
                                Log.w("SendScreen", "Send operation failed", e)
                                error =
                                    WalletErrorMessages.operation(
                                        e,
                                        "The payment could not be sent. Check History before trying again.",
                                    )
                            }
                            isSending = false
                        }
                    }
                },
                // Wait for a photo import, so the field can't change right after the tap.
                enabled =
                    !isSending &&
                        !isExtractingQR &&
                        ownsAmount &&
                        !needsAmount &&
                        (!fixedInvoiceWithRequest || acceptedInvoice),
                modifier = Modifier.fillMaxWidth(),
            ) {
                if (isSending) CircularProgressIndicator(Modifier.size(20.dp)) else Text("Send")
            }
        }
    }
}

/**
 * Displays a color-coded icon + label for the detected input type.
 * - Blue ⚡ + "Lightning Invoice" for Bolt11
 * - Purple ⚡ + "Lightning Offer" for Bolt12
 * - Orange 🔗 + "Bitcoin Address" for on-chain
 * - Gray ? + "Unrecognized format" for unknown
 */
@Composable
private fun InputTypeIndicator(inputType: InputType) {
    val (icon, label, tint) =
        when (inputType) {
            InputType.BOLT11 ->
                Triple(
                    Icons.Default.Link,
                    "Lightning Invoice",
                    Color(0xFF2196F3), // Blue
                )
            InputType.BOLT12 ->
                Triple(
                    Icons.Default.Link,
                    "Lightning Offer",
                    Color(0xFF9C27B0), // Purple
                )
            InputType.ONCHAIN ->
                Triple(
                    Icons.Default.Link,
                    "Bitcoin Address",
                    Color(0xFFFF9800), // Orange
                )
            InputType.UNKNOWN ->
                Triple(
                    Icons.Default.QuestionMark,
                    "Unrecognized format",
                    Color.Gray,
                )
        }

    Row(
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.Start,
        modifier = Modifier.fillMaxWidth(),
    ) {
        Icon(
            imageVector = icon,
            contentDescription = null,
            tint = tint,
            modifier = Modifier.size(16.dp),
        )
        Spacer(Modifier.width(4.dp))
        Text(
            text = label,
            style = MaterialTheme.typography.labelSmall,
            color = tint,
        )
    }
}

/**
 * Walks up the Context wrapper chain to find the hosting FragmentActivity. Works even inside
 * ModalBottomSheet where LocalContext is a ContextThemeWrapper. Internal (not private) so other
 * send screens, e.g. OnChainScreen, can reuse it for their own biometric auth gate instead of
 * duplicating this walk.
 */
internal fun android.content.Context.findActivity(): FragmentActivity? {
    var ctx = this
    while (ctx is ContextWrapper) {
        if (ctx is FragmentActivity) return ctx
        ctx = ctx.baseContext
    }
    return null
}
