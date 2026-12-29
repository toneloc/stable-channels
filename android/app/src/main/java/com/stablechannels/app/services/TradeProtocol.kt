package com.stablechannels.app.services

import com.stablechannels.app.domain.stability.StabilityAllocation
import com.stablechannels.app.domain.trade.TradeBacking
import com.stablechannels.app.models.StableChannel
import com.stablechannels.app.util.BitcoinUnits
import com.stablechannels.app.util.Constants
import com.stablechannels.app.util.toHex
import java.security.MessageDigest
import java.security.SecureRandom
import kotlin.math.abs
import kotlin.math.floor
import org.json.JSONObject

/** The outcome of [TradeProtocol.prepareOrFailure]: a ready trade, or why there isn't one. */
sealed interface TradePreparation {
    data class Success(val trade: PreparedTrade) : TradePreparation

    data class Failure(val reason: TradeFailure) : TradePreparation
}

data class PreparedTrade(
    val channelId: String,
    val userChannelId: String,
    val tradeId: String,
    val requestHash: String,
    val requestPayload: String,
    val action: String,
    val amountUsd: Double,
    val amountBtc: Double,
    val feeUsd: Double,
    val feeMsat: Long,
    val oldExpectedUsd: Double,
    val newExpectedUsd: Double,
    /** The backing [newBackingSats] was computed from. */
    val oldBackingSats: Long,
    val newBackingSats: Long,
    val quotePrice: Double,
    val createdAt: Long,
    val expiresAt: Long,
)

object TradeProtocol {
    const val RESULT_CONTROL_AMOUNT_MSAT = 1L
    const val RESULT_TIMEOUT_SECS = 15L * 60L
    const val RESPONSE_RETRY_WINDOW_SECS = 14L * 24L * 60L * 60L

    fun requestHash(payload: ByteArray): String =
        MessageDigest.getInstance("SHA-256").digest(payload).toHex()

    fun expectedTradeFeeMsat(
        oldExpectedUsd: Double,
        newExpectedUsd: Double,
        quotePrice: Double,
    ): Long? {
        val feeRate = Constants.STABLE_CHANNEL_TRADE_FEE_RATE
        if (
            !oldExpectedUsd.isFinite() ||
                oldExpectedUsd < 0.0 ||
                !newExpectedUsd.isFinite() ||
                newExpectedUsd < 0.0 ||
                !quotePrice.isFinite() ||
                quotePrice <= 0.0 ||
                !feeRate.isFinite() ||
                feeRate < 0.0 ||
                feeRate >= 1.0
        )
            return null

        val targetDelta = abs(newExpectedUsd - oldExpectedUsd)
        val grossUsd =
            if (newExpectedUsd > oldExpectedUsd) {
                targetDelta / (1.0 - feeRate)
            } else {
                targetDelta
            }
        val feeSats = BitcoinUnits.satsFromUsd(grossUsd * feeRate, quotePrice)
        if (!feeSats.isFinite() || feeSats < 0.0 || feeSats > Long.MAX_VALUE / 1000.0) {
            return null
        }
        return (feeSats.toLong() * 1000L).coerceAtLeast(1L)
    }

    /** Nullable form, for callers that only need to know whether a trade could be built. */
    fun prepare(
        sc: StableChannel,
        spendableSats: Long,
        action: String,
        amountUsd: Double,
        amountBtc: Double,
        feeUsd: Double,
        newExpectedUsd: Double,
        quotePrice: Double,
        now: Long = System.currentTimeMillis() / 1000L,
        tradeId: String = randomIdentifier(),
    ): PreparedTrade? =
        (prepareOrFailure(
                sc,
                spendableSats,
                action,
                amountUsd,
                amountBtc,
                feeUsd,
                newExpectedUsd,
                quotePrice,
                now,
                tradeId,
            )
                as? TradePreparation.Success)
            ?.trade

    /**
     * Builds a trade, or names the check that refused it. The stabilization cap still throws
     * [TradeValidationException] directly: it is the one refusal that already carries a computed
     * maximum in its message, and that number cannot be reconstructed from an enum.
     */
    fun prepareOrFailure(
        sc: StableChannel,
        spendableSats: Long,
        action: String,
        amountUsd: Double,
        amountBtc: Double,
        feeUsd: Double,
        newExpectedUsd: Double,
        quotePrice: Double,
        now: Long = System.currentTimeMillis() / 1000L,
        tradeId: String = randomIdentifier(),
    ): TradePreparation {
        val normalizedExpected = StabilityAllocation.normalizeExpectedUsd(newExpectedUsd)
        if (
            !isCanonicalIdentifier(sc.channelId) ||
                sc.userChannelId.isBlank() ||
                !isCanonicalIdentifier(tradeId)
        )
            return TradePreparation.Failure(TradeFailure.INVALID_CHANNEL)
        if (
            !amountUsd.isFinite() ||
                amountUsd <= 0.0 ||
                !amountBtc.isFinite() ||
                amountBtc < 0.0 ||
                !feeUsd.isFinite() ||
                feeUsd < 0.0
        )
            return TradePreparation.Failure(TradeFailure.INVALID_AMOUNT)
        val feeMsat =
            expectedTradeFeeMsat(sc.expectedUSD.amount, normalizedExpected, quotePrice)
                ?: return TradePreparation.Failure(TradeFailure.FEE_UNAVAILABLE)
        val feeSats = feeMsat / 1000L
        val postFeeReceiver = sc.stableReceiverBTC.sats - feeSats
        if (postFeeReceiver < 0L) return TradePreparation.Failure(TradeFailure.FEE_EXCEEDS_BALANCE)
        val backing =
            TradeBacking.tradeBackingAfterDelta(
                receiverSats = postFeeReceiver,
                currentBackingSats = sc.backingSats,
                currentExpectedUsd = sc.expectedUSD.amount,
                newExpectedUsd = normalizedExpected,
                price = quotePrice,
            ) ?: return TradePreparation.Failure(TradeFailure.ALLOCATION_UNAVAILABLE)

        // Trade-entry only. Accepted syncs and settlements may legitimately exceed this cap.
        if (action == "sell" || normalizedExpected > sc.expectedUSD.amount) {
            val snapshot =
                StabilizationSnapshot(
                    sc.stableReceiverBTC.sats,
                    spendableSats,
                    sc.backingSats,
                    sc.expectedUSD.amount,
                    quotePrice,
                )
            val limit =
                if (spendableSats >= feeSats)
                    StabilizationPolicy.clientLimit(spendableSats - feeSats)
                else null
            if (
                limit == null ||
                    backing > limit ||
                    !snapshot.accepts(floor(amountUsd * 100 + 1e-7).toLong())
            ) {
                throw TradeValidationException(
                    StabilizationPolicy.limitExceededMessage(snapshot.maxOrderCents())
                )
            }
        }

        val payload =
            JSONObject()
                .apply {
                    put("type", Constants.TRADE_MESSAGE_TYPE)
                    put("channel_id", sc.channelId)
                    put("user_channel_id", sc.userChannelId)
                    put("trade_id", tradeId)
                    put("expected_usd", normalizedExpected)
                    put("quote_price", quotePrice)
                    put("ts", now)
                }
                .toString()
        return TradePreparation.Success(
            PreparedTrade(
                channelId = sc.channelId,
                userChannelId = sc.userChannelId,
                tradeId = tradeId,
                requestHash = requestHash(payload.toByteArray(Charsets.UTF_8)),
                requestPayload = payload,
                action = action,
                amountUsd = amountUsd,
                amountBtc = amountBtc,
                feeUsd = feeUsd,
                feeMsat = feeMsat,
                oldExpectedUsd = sc.expectedUSD.amount,
                newExpectedUsd = normalizedExpected,
                oldBackingSats = sc.backingSats,
                newBackingSats = backing,
                quotePrice = quotePrice,
                createdAt = now,
                expiresAt = now + RESULT_TIMEOUT_SECS,
            )
        )
    }

    fun isCanonicalIdentifier(value: String): Boolean =
        value.length == 64 && value.all { it in '0'..'9' || it in 'a'..'f' }

    /** 32 random bytes in hex, for a trade or a settlement. */
    fun randomIdentifier(): String = ByteArray(32).also { SecureRandom().nextBytes(it) }.toHex()
}
