package com.stablechannels.app.services

/**
 * Why a trade could not be prepared locally. Distinct from a [TradeControlMessage.Rejected] reason
 * code: these are decided on this device, before anything is signed or sent, so no fee has been
 * spent and there is nothing to reconcile with the LSP.
 *
 * Issue #272: these refusals all returned a bare `null` and shared one caller-supplied string. The
 * stabilization limit already reports itself precisely via [StabilizationPolicy]; this gives the
 * remaining ones the same treatment instead of describing every one of them as a settlement
 * problem.
 */
enum class TradeFailure {
    INVALID_CHANNEL,
    INVALID_AMOUNT,
    FEE_UNAVAILABLE,
    FEE_EXCEEDS_BALANCE,
    ALLOCATION_UNAVAILABLE;

    /** Fixed local copy: what happened, and where the user can act, what to do about it. */
    fun userMessage(): String =
        when (this) {
            INVALID_CHANNEL -> "This channel is not ready to trade yet."
            INVALID_AMOUNT -> "Enter a valid amount and try again."
            FEE_UNAVAILABLE ->
                "The trade fee could not be calculated. Refresh the price and try again."
            FEE_EXCEEDS_BALANCE ->
                "Your balance cannot cover this trade and its fee. Reduce the amount."
            ALLOCATION_UNAVAILABLE ->
                "This trade cannot preserve the current channel allocation safely. " +
                    "Settle the stability adjustment and retry."
        }
}
