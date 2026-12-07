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
        /**
         * Some on-chain funds are unconfirmed, or the newest deposit has too few confirmations; the
         * funding transaction would spend them too.
         */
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
    /**
     * Confirmations of the wallet's newest confirmed deposit; null when it has none, where the
     * balance came another way (a closed channel's funds).
     */
    val newestDepositConfirmations: Int? = null,
)

/** What the on-chain wallet knows of an open's funding transaction once it was sent. */
enum class FundingSight {
    /**
     * The wallet's balance no longer counts the coins: it has a record of the funding, or the
     * funding has a confirmation and the wallet synced well after it was sent.
     */
    SEEN,
    /** It has a confirmation, but the wallet has not synced past it and still counts the coins. */
    CONFIRMED,
    /** Too early to say: the wallet has not synced long enough after it was sent. */
    WAIT,
    /** A sync well after it was sent did not find it, so it has not reached the network. */
    UNSEEN,
}

/** What a closed channel is to the wallet's open from on-chain funds. */
enum class ClosedOpen {
    /** Another channel: the close is handled as any close. */
    OTHER,
    /** The open, closed before any funding was sent: nothing moved, so no close is recorded. */
    UNFUNDED,
    /** The event of an open that already ended unfunded, delivered a second time. */
    UNFUNDED_AGAIN,
    /** The open's channel, closed after its funding was sent: a close like any other. */
    FUNDED,
    /**
     * The open's channel, closed because the user cancelled an open whose funding never reached the
     * network: nothing moved, so no close is recorded.
     */
    CANCELLED,
}

object ChannelOpenPolicy {
    /** A wallet sync that ends this long after a transaction was sent would list it. */
    const val FUNDING_SIGHT_GRACE_MS = 60_000L

    fun fundingSight(
        walletListsFunding: Boolean,
        confirmations: Int,
        fundedAtMs: Long,
        lastWalletSyncAtMs: Long?,
    ): FundingSight {
        val syncedSince =
            lastWalletSyncAtMs != null && lastWalletSyncAtMs >= fundedAtMs + FUNDING_SIGHT_GRACE_MS
        return when {
            walletListsFunding -> FundingSight.SEEN
            // A confirmation shows the funding is on the network, not that the wallet has synced.
            confirmations > 0 -> if (syncedSince) FundingSight.SEEN else FundingSight.CONFIRMED
            syncedSince -> FundingSight.UNSEEN
            else -> FundingSight.WAIT
        }
    }

    /**
     * What the close of the channel [closed] is to the saved open [open]. An open with no id yet
     * has sent no funding, and the wallet had no channel when it started, so the close of a channel
     * that can be its own is that open's. [endedUnfundedId] is the last open that ended with
     * nothing moved here.
     */
    fun closedOpen(
        open: PendingChannelOpen?,
        endedUnfundedId: String?,
        closed: OpenCandidate,
    ): ClosedOpen =
        when {
            // Before the saved open: a repeat must not end an open that started after it.
            endedUnfundedId == closed.userChannelId &&
                open?.userChannelId != closed.userChannelId -> ClosedOpen.UNFUNDED_AGAIN
            open == null || !open.matches(closed) -> ClosedOpen.OTHER
            open.fundingTxid == null -> ClosedOpen.UNFUNDED
            // Still unseen when the close arrives: a funding that showed up since is a real close.
            open.cancelStands -> ClosedOpen.CANCELLED
            else -> ClosedOpen.FUNDED
        }

    /**
     * Whether an open can be given up now. Only one whose funding never reached the network, and
     * that is asked again at the moment of the cancel: the funding has no confirmation, the wallet
     * has no record of it after a fresh sync, and no chain server knows it. A transaction that
     * spent the wallet's coins is in the wallet's own list once it syncs; the servers are asked as
     * well because the one the wallet syncs from can be behind. [walletListsFunding] and
     * [serversKnowFunding] are null when they could not be asked, which is no answer.
     */
    fun canCancel(
        open: PendingChannelOpen?,
        confirmations: Int,
        walletListsFunding: Boolean?,
        serversKnowFunding: Boolean?,
    ): Boolean =
        open != null &&
            open.fundingUnseen &&
            confirmations == 0 &&
            walletListsFunding == false &&
            serversKnowFunding == false

    /**
     * Whether Home offers Cancel for [open]: while its funding has not reached the network, and not
     * a second time once the running node was asked to close the channel. That close is under way
     * then, and a second cancel would find the channel gone and say the funding reached the
     * network. [cancelAsked] holds for one run of the node only, so an open that is still there
     * after a restart can be given up again.
     */
    fun offersCancel(open: PendingChannelOpen, cancelAsked: Boolean): Boolean =
        open.fundingUnseen && !cancelAsked

    /**
     * Whether the node's figure for the open's channel is left out of the Lightning balance. While
     * the funding has not reached the network the coins are still on-chain, and the node counts
     * them in the channel as well. Only on the wallet's own answer that it has no record of the
     * funding: [walletListsFunding] is null when it could not be asked, and then the figure stays.
     */
    fun leavesOutUnseen(open: PendingChannelOpen?, walletListsFunding: Boolean?): Boolean =
        open != null && open.fundingUnseen && walletListsFunding == false

    /**
     * Whether the saved open can be dropped when the call that starts it failed. Not once its
     * funding was sent: the coins have left the wallet then, whatever failed after that.
     */
    fun canDropAfterFailedStart(open: PendingChannelOpen?): Boolean = open?.fundingTxid == null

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
                // A deposit that is only just confirmed can still be undone by a reorg or a
                // double spend, and the funding transaction would go with it.
                newestDepositConfirmations != null &&
                    newestDepositConfirmations < Constants.MIN_CHANNEL_OPEN_DEPOSIT_CONFIRMATIONS ->
                    blocked(ChannelOpenOffer.Reason.DEPOSIT_CONFIRMING)
                openInvoiceSecsLeft > 0L -> blocked(ChannelOpenOffer.Reason.INVOICE_OPEN)
                else -> ChannelOpenOffer.Available(spendableOnchainSats)
            }
        }

    private fun blocked(reason: ChannelOpenOffer.Reason) = ChannelOpenOffer.Blocked(reason)

    /**
     * Confirmations of the newest of the deposits confirmed at [confirmedHeights], with the chain
     * tip at [tipHeight]; null without a confirmed deposit. Older deposits have more, so the newest
     * one decides. An unconfirmed deposit is not asked about here: the balance shows it.
     */
    fun newestDepositConfirmations(confirmedHeights: List<Int>, tipHeight: Int): Int? =
        confirmedHeights.maxOrNull()?.let { (tipHeight - it + 1).coerceAtLeast(0) }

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
        // Multiplied out: a division rounds the share down and would warn at exactly the limit.
        amountSats <= 0L || feeSats * 100L > amountSats * Constants.HIGH_CHANNEL_OPEN_FEE_PERCENT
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
    /** The funding has not reached the network, so the user can give the open up. */
    val canCancel: Boolean = false,
)

object ChannelOpenMessages {
    const val ROW_LABEL = "No Lightning account yet"
    const val BUTTON = "Open account"
    const val SHEET_TITLE = "Open account"
    const val OPENING = "Opening account onchain..."
    const val UNSEEN_ROW_LABEL = "Transaction not on the network"
    const val CANCEL_BUTTON = "Cancel"
    const val CANCEL_TITLE = "Cancel opening the account?"
    const val CANCEL_TEXT =
        "The account's transaction has not been broadcast yet. Your bitcoin is still " +
            "onchain, and you can open an account again."
    const val CANCEL_CONFIRM = "Cancel opening"
    const val CANCEL_DISMISS = "Not now"
    val SHEET_NOTES =
        listOf(
            "This uses all of your onchain bitcoin. It can't be cancelled or sped up once sent.",
            "You can close the app. Your account is ready the next time you open the app after the " +
                "confirmations.",
            "At first you can send over Lightning but not receive. Receiving and BTC \u2192 USD " +
                "turn on once Stable Channels adds its side of your account.",
        )
    /**
     * How a wallet without an account gets one, now that there are two ways: a first payment over
     * Lightning, or its own on-chain funds. As Home says it under the on-chain balance.
     */
    const val ACTIVATE =
        "To activate your account, receive a payment over Lightning or open it with " +
            "confirmed onchain bitcoin."
    /** The same on Receive, where the first way is the screen itself. */
    const val ACTIVATE_ON_RECEIVE =
        "Receive a payment over Lightning to activate your account. You can also deposit " +
            "onchain and open it from Home."
    /** The same on the Channel screen in Settings, in that screen's own words. */
    const val ACTIVATE_IN_SETTINGS =
        "To open your first channel, receive bitcoin over Lightning or use confirmed " +
            "onchain bitcoin from Home."
    const val READY = "Your account is ready"
    const val ALREADY_OPENING = "An account is already being opened."
    const val BALANCE_CHANGED = "Your onchain balance changed. Check the amount and try again."
    const val NOT_AVAILABLE = "Opening an account is not available right now."
    const val NO_FEE_ESTIMATE = "The network fee could not be estimated. Try again later."
    const val REFUSED =
        "The provider can't open a new account right now. Your bitcoin is still onchain."
    const val UNREACHABLE = "Couldn't reach the provider. Nothing was moved."
    const val NOT_CREATED = "The account was not opened. Your bitcoin is still onchain."
    const val CANCELLED = "Opening the account was cancelled. Your bitcoin is still onchain."
    /** What Home shows after an open that ended with nothing moved. */
    val FAILURES = setOf(REFUSED, UNREACHABLE, NOT_CREATED, CANCELLED)
    const val CANCEL_TOO_LATE =
        "The transaction has reached the network, so the account is still being opened."
    const val CANCEL_FAILED = "Opening could not be cancelled right now. Try again later."
    const val FUNDING_UNSEEN =
        "The account's transaction has not reached the network. Your bitcoin is still onchain."
    const val SPEND_LOCKED = "Your account is being opened. Try again in a few minutes."
    const val RECEIVE_WHILE_OPENING =
        "Your account is being opened. Receiving over Lightning turns on once Stable " +
            "Channels adds its side of your account."

    fun invoiceOpen(secsLeft: Long): String {
        val minutes = ((secsLeft + 59L) / 60L).coerceAtLeast(1L)
        return "Opening an account from onchain funds is available in about $minutes min, " +
            "once your open Lightning invoice has expired."
    }

    /** Shown with the fee when it is high; the open is still allowed. */
    const val FEE_HIGH =
        "Network fees are currently high relative to your balance. You may want to wait for " +
            "lower fees."

    fun depositConfirming(): String =
        "Opening an account from onchain funds needs " +
            "${Constants.MIN_CHANNEL_OPEN_DEPOSIT_CONFIRMATIONS} confirmations of your deposit."

    fun belowMinimum(): String =
        "Opening an account from onchain funds needs at least " +
            "${sats(Constants.MIN_CHANNEL_OPEN_SATS)} after the network fee."

    private fun sats(amount: Long): String = String.format(Locale.US, "%,d sats", amount)
}
