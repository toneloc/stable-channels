package com.stablechannels.app.ui.transfer

import com.stablechannels.app.domain.send.BitcoinNetwork
import com.stablechannels.app.domain.send.DestinationClassification
import com.stablechannels.app.domain.send.DestinationRejection
import com.stablechannels.app.domain.send.PaymentDestinationClassifier
import com.stablechannels.app.domain.send.SendDestination
import com.stablechannels.app.util.QRCodeUtils

/** What the Send screen makes of the text in its To field. */
internal sealed interface SendInputState {
    data object Empty : SendInputState

    /** A destination valid for the wallet's network. [key] identifies it across edits. */
    data class Recognised(val type: InputType, val payload: String, val key: String) :
        SendInputState

    data class Rejected(val message: String) : SendInputState
}

internal object SendInputMessages {
    const val INVALID_ONCHAIN = "Invalid onchain address"
    const val INVALID_INVOICE = "Invalid Lightning invoice"
    const val INVALID_OFFER = "Invalid Lightning offer"
    const val WRONG_NETWORK = "This is for a different network"
    const val UNSUPPORTED = "This kind of destination is not supported"
    const val UNRECOGNIZED = "Not an invoice, offer, or onchain address"
    const val CANT_PAY = "This wallet can't pay this address"
}

/**
 * Classifies the To field for [network]. A bitcoin: or lightning: URI is cut down to its payload by
 * the same [QRCodeUtils.stripUriPrefix] a scanned QR code goes through, so typed and scanned text
 * give the same result.
 */
internal fun sendInputState(
    raw: String,
    network: BitcoinNetwork,
    classifier: PaymentDestinationClassifier,
): SendInputState {
    if (raw.isBlank()) return SendInputState.Empty
    val payload = QRCodeUtils.stripUriPrefix(raw)
    if (payload.isEmpty()) return SendInputState.Rejected(SendInputMessages.CANT_PAY)
    return when (val result = classifier.classify(payload, network)) {
        DestinationClassification.Empty -> SendInputState.Empty
        is DestinationClassification.Invalid ->
            SendInputState.Rejected(rejectionMessage(result.reason))
        is DestinationClassification.Valid ->
            when (val destination = result.destination) {
                is SendDestination.Bolt11 ->
                    SendInputState.Recognised(InputType.BOLT11, payload, destination.raw)
                is SendDestination.Bolt12 ->
                    SendInputState.Recognised(InputType.BOLT12, payload, destination.raw)
                is SendDestination.Onchain ->
                    SendInputState.Recognised(InputType.ONCHAIN, payload, destination.raw)
                is SendDestination.LightningAddress,
                is SendDestination.LnurlPay ->
                    SendInputState.Rejected(SendInputMessages.UNSUPPORTED)
            }
    }
}

private fun rejectionMessage(reason: DestinationRejection): String =
    when (reason) {
        DestinationRejection.WRONG_NETWORK -> SendInputMessages.WRONG_NETWORK
        DestinationRejection.INVALID_ONCHAIN_ADDRESS -> SendInputMessages.INVALID_ONCHAIN
        DestinationRejection.INVALID_BOLT11 -> SendInputMessages.INVALID_INVOICE
        DestinationRejection.INVALID_BOLT12 -> SendInputMessages.INVALID_OFFER
        else -> SendInputMessages.UNRECOGNIZED
    }

/** The amount typed belongs to one destination; [key] is that destination, or null for none. */
internal data class AmountOwner(val key: String?, val clearAmount: Boolean)

/**
 * Who owns the typed amount after the To field became [state]. The amount is cleared when the field
 * empties or a different destination is recognised. A half-edited, unrecognised value keeps it, so
 * fixing a typo in the same destination does not lose the amount.
 */
internal fun amountOwnerAfter(previousKey: String?, state: SendInputState): AmountOwner =
    when (state) {
        SendInputState.Empty -> AmountOwner(null, clearAmount = true)
        is SendInputState.Recognised ->
            AmountOwner(state.key, clearAmount = state.key != previousKey)
        is SendInputState.Rejected -> AmountOwner(previousKey, clearAmount = false)
    }
