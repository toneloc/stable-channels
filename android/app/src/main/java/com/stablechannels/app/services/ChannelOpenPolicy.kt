package com.stablechannels.app.services

import com.stablechannels.app.util.Constants
import java.util.Locale
import kotlin.math.ceil

/** What Home offers for on-chain funds while the wallet has no channel (#283). */
sealed interface ChannelOpenOffer {
    /** Not this wallet's case: it has a channel, an open is under way, or nothing is on-chain. */
    data object None : ChannelOpenOffer

    data class Blocked(val reason: Reason) : ChannelOpenOffer

    /** The whole on-chain balance, [amountSats], can open a channel now. */
    data class Available(val amountSats: Long) : ChannelOpenOffer

    enum class Reason {
        /** The node is down, or a close, a move or an on-chain send is still under way. */
        BUSY,
        /** Some on-chain funds are unconfirmed; the funding transaction would spend them too. */
        DEPOSIT_CONFIRMING,
        /** The balance is under the smallest channel, so it is under it after the fee too. */
        BELOW_MINIMUM,
        /** A payment to an unexpired first-payment invoice would open a second channel. */
        INVOICE_OPEN,
    }
}

data class ChannelOpenInputs(
    val nodeRunning: Boolean,
    val channelCount: Int,
    val openInProgress: Boolean,
    val totalOnchainSats: Long,
    val spendableOnchainSats: Long,
    val pendingOnchainSends: Int,
    val isChannelClosing: Boolean,
    val hasClosedChannelFunds: Boolean,
    val isSpliceInFlight: Boolean,
    val openInvoiceSecsLeft: Long,
)

/** What the on-chain wallet knows of an open's funding transaction once it was sent. */
enum class FundingSight {
    /** The wallet has a record of it, or it has a confirmation. */
    SEEN,
    /** Too early to say: the wallet has not synced long enough after it was sent. */
    WAIT,
    /** A sync well after it was sent did not find it, so it has not reached the network. */
    UNSEEN,
}

object ChannelOpenPolicy {
    /** A wallet sync that ends this long after a transaction was sent would list it. */
    const val FUNDING_SIGHT_GRACE_MS = 60_000L

    fun fundingSight(
        walletListsFunding: Boolean,
        confirmations: Int,
        fundedAtMs: Long,
        lastWalletSyncAtMs: Long?,
    ): FundingSight =
        when {
            walletListsFunding || confirmations > 0 -> FundingSight.SEEN
            lastWalletSyncAtMs != null &&
                lastWalletSyncAtMs >= fundedAtMs + FUNDING_SIGHT_GRACE_MS -> FundingSight.UNSEEN
            else -> FundingSight.WAIT
        }

    fun offer(inputs: ChannelOpenInputs): ChannelOpenOffer =
        with(inputs) {
            when {
                channelCount > 0 || openInProgress || totalOnchainSats <= 0L ->
                    ChannelOpenOffer.None
                !nodeRunning ||
                    isChannelClosing ||
                    hasClosedChannelFunds ||
                    isSpliceInFlight ||
                    pendingOnchainSends > 0 -> blocked(ChannelOpenOffer.Reason.BUSY)
                spendableOnchainSats != totalOnchainSats ->
                    blocked(ChannelOpenOffer.Reason.DEPOSIT_CONFIRMING)
                spendableOnchainSats < Constants.MIN_CHANNEL_OPEN_SATS ->
                    blocked(ChannelOpenOffer.Reason.BELOW_MINIMUM)
                openInvoiceSecsLeft > 0L -> blocked(ChannelOpenOffer.Reason.INVOICE_OPEN)
                else -> ChannelOpenOffer.Available(spendableOnchainSats)
            }
        }

    private fun blocked(reason: ChannelOpenOffer.Reason) = ChannelOpenOffer.Blocked(reason)

    /**
     * Seconds until a first-payment invoice made at [createdAtMs] expires; 0 when there is none.
     */
    fun openInvoiceSecsLeft(createdAtMs: Long, nowMs: Long): Long {
        if (createdAtMs <= 0L || nowMs < createdAtMs) return 0L
        val leftMs = createdAtMs + Constants.INVOICE_EXPIRY_SECS * 1000L - nowMs
        return if (leftMs > 0L) (leftMs + 999L) / 1000L else 0L
    }
}

/** The network fee of the funding transaction, estimated the way ldk-node will choose it. */
object ChannelOpenFee {
    /** P2WPKH inputs and one channel output; an open with the whole balance has no change. */
    fun fundingVbytes(inputs: Int): Long = 54L + 68L * inputs.coerceAtLeast(1)

    /**
     * The rate ldk-node funds a channel at, from an esplora `/fee-estimates` body: the estimate for
     * the largest target of at most 12 blocks, and never under 1 sat/vB.
     */
    fun fundingRateSatVb(estimates: Map<Int, Double>): Double? =
        estimates
            .filter { (target, rate) -> target in 1..12 && rate.isFinite() && rate > 0.0 }
            .maxByOrNull { it.key }
            ?.value
            ?.coerceAtLeast(Constants.MIN_FEE_RATE_SAT_VB)

    fun estimateSats(feeRateSatVb: Double, inputs: Int): Long =
        ceil(feeRateSatVb * fundingVbytes(inputs)).toLong()

    /**
     * How many coins make up [balanceSats]. The node does not list its coins, so the newest
     * deposits are counted until they cover the balance.
     */
    fun estimateInputs(balanceSats: Long, depositSatsNewestFirst: List<Long>): Int {
        var covered = 0L
        var inputs = 0
        for (deposit in depositSatsNewestFirst) {
            if (covered >= balanceSats) break
            if (deposit <= 0L) continue
            covered += deposit
            inputs++
        }
        return inputs.coerceAtLeast(1)
    }

    /** Whether the fee is a large share of the amount. It is a warning, the user decides. */
    fun isHigh(feeSats: Long, amountSats: Long): Boolean =
        amountSats <= 0L || feeSats > amountSats / 100L * Constants.HIGH_CHANNEL_OPEN_FEE_PERCENT
}

/** What the confirm sheet shows before the open is sent. */
data class ChannelOpenQuote(val amountSats: Long, val feeSats: Long) {
    /** What the channel would hold: the balance less the estimated network fee. */
    val channelSats: Long
        get() = amountSats - feeSats

    val belowMinimum: Boolean
        get() = channelSats < Constants.MIN_CHANNEL_OPEN_SATS

    val feeHigh: Boolean
        get() = ChannelOpenFee.isHigh(feeSats, amountSats)
}

/** The open as Home shows it while the funding transaction confirms. */
data class ChannelOpenProgress(
    val amountSats: Long,
    val fundingTxid: String?,
    val confirmations: Int?,
    val requiredConfirmations: Int?,
)

object ChannelOpenMessages {
    const val ROW_LABEL = "No Lightning channel yet"
    const val BUTTON = "Create channel"
    const val SHEET_TITLE = "Create channel"
    const val OPENING = "Opening account onchain..."
    val SHEET_NOTES =
        listOf(
            "This uses all of your on-chain bitcoin. It can't be cancelled or sped up once sent.",
            "You can close the app. Your channel is ready the next time you open it after the " +
                "confirmations.",
            "At first you can send over Lightning but not receive. Receiving and BTC \u2192 USD " +
                "turn on once Stable Channels adds its side of your account.",
        )
    const val READY = "Your channel is ready"
    const val ALREADY_OPENING = "A channel is already being created."
    const val BALANCE_CHANGED = "Your on-chain balance changed. Check the amount and try again."
    const val NOT_AVAILABLE = "Creating a channel is not available right now."
    const val NO_FEE_ESTIMATE = "The network fee could not be estimated. Try again later."
    const val REFUSED =
        "The provider can't create a new channel right now. Your bitcoin is still on-chain."
    const val UNREACHABLE = "Couldn't reach the provider. Nothing was moved."
    const val NOT_CREATED = "The channel was not created. Your bitcoin is still on-chain."
    /** What Home shows after an open that did not start. */
    val FAILURES = setOf(REFUSED, UNREACHABLE, NOT_CREATED)
    const val FUNDING_UNSEEN =
        "The channel's transaction has not reached the network. Your bitcoin is still on-chain."
    const val SPEND_LOCKED = "Your channel is being created. Try again in a few minutes."
    const val RECEIVE_WHILE_OPENING =
        "Your channel is being created. Receiving over Lightning turns on once Stable " +
            "Channels adds its side of your account."

    fun invoiceOpen(secsLeft: Long): String {
        val minutes = ((secsLeft + 59L) / 60L).coerceAtLeast(1L)
        return "Creating a channel from on-chain funds is available in about $minutes min, " +
            "once your open Lightning invoice has expired."
    }

    /** Shown with the fee when it is high; the open is still allowed. */
    const val FEE_HIGH =
        "Network fees are currently high relative to your balance. You may want to wait for " +
            "lower fees."

    fun belowMinimum(): String =
        "Creating a channel from on-chain funds needs at least " +
            "${sats(Constants.MIN_CHANNEL_OPEN_SATS)} after the network fee."

    private fun sats(amount: Long): String = String.format(Locale.US, "%,d sats", amount)
}
