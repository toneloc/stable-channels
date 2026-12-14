package com.stablechannels.app.ui

import com.stablechannels.app.AppState

/**
 * The confirmation texts of Home's pending rows, History and the payment details, kept out of
 * Compose so they can be unit tested.
 */
object ConfirmationLabels {
    /** "2/3". A count saved under an older, higher target is shown as the target. */
    fun count(confirmations: Int, required: Int): String =
        "${minOf(confirmations, required)}/$required"

    /**
     * Whether a payment is shown as confirmed. An onchain payment also has to be completed: a
     * version that counted to 6 left rows pending at 3 to 5, and Home shows those as confirming
     * until the poller completes them. The other kinds go by the count alone; a channel close is
     * marked completed before its count is full.
     */
    fun isConfirmed(paymentType: String, status: String, confirmations: Int): Boolean =
        confirmations >= AppState.requiredConfirmationsForType(paymentType) &&
            (paymentType != "onchain" || status == "completed")

    /** The status of a payment that shows its confirmations, in History and the details. */
    fun status(paymentType: String, status: String, confirmations: Int): String {
        if (isConfirmed(paymentType, status, confirmations)) return "Confirmed"
        val required = AppState.requiredConfirmationsForType(paymentType)
        return "${minOf(confirmations, required)} of $required confirmations"
    }

    /** The Confirmations value of the payment details. */
    fun details(paymentType: String, status: String, confirmations: Int): String {
        val required = AppState.requiredConfirmationsForType(paymentType)
        return if (isConfirmed(paymentType, status, confirmations)) {
            "${minOf(confirmations, required)} (confirmed)"
        } else {
            count(confirmations, required)
        }
    }
}
