package com.stablechannels.app.services

import com.stablechannels.app.domain.stability.StabilityAllocation
import com.stablechannels.app.util.Constants
import com.stablechannels.app.util.integerOrNull
import org.json.JSONObject

data class TradeCorrelation(
    val tradeId: String,
    val tradePaymentId: String,
    val requestHash: String,
)

sealed interface TradeControlMessage {
    data class Sync(
        val channelId: String,
        val userChannelId: String,
        val expectedUsd: Double,
        val backingSats: Long,
        val syncVersion: Long,
        val correlation: TradeCorrelation?,
    ) : TradeControlMessage

    data class Rejected(
        val channelId: String,
        val correlation: TradeCorrelation,
        val reasonCode: String,
        val decidedAt: Long,
    ) : TradeControlMessage
}

/** Reads the LSP's signed answers: a SYNC, or a trade it rejected. */
object TradeControl {
    const val MAX_CONTROL_TLV_BYTES = 8 * 1024
    private val rejectionReasons =
        setOf(
            "invalid_amount",
            "stale_request",
            "invalid_fee",
            "invalid_quote",
            "quote_deviation",
            "insufficient_capacity",
            "settlement_required",
            "unsafe_allocation",
            "internal_failure",
        )

    fun parseSignedControl(
        data: ByteArray,
        expectedCounterparty: String,
        verifySignature: (ByteArray, String, String) -> Boolean,
    ): TradeControlMessage? {
        if (data.size > MAX_CONTROL_TLV_BYTES) return null
        return try {
            val raw = data.decodeToString(throwOnInvalidSequence = true)
            val envelope = JSONObject(raw)
            val payloadStr = envelope.opt("payload") as? String ?: return null
            val signature = envelope.opt("signature") as? String ?: return null
            val payload = JSONObject(payloadStr)
            val message =
                when (payload.optString("type")) {
                    Constants.SYNC_MESSAGE_TYPE -> parseSync(payload)
                    Constants.TRADE_REJECTED_MESSAGE_TYPE -> parseRejection(payload)
                    else -> null
                } ?: return null
            if (
                !verifySignature(
                    payloadStr.toByteArray(Charsets.UTF_8),
                    signature,
                    expectedCounterparty,
                )
            )
                return null
            message
        } catch (_: Exception) {
            null
        }
    }

    private fun parseSync(payload: JSONObject): TradeControlMessage.Sync? {
        val channelId = payload.optString("channel_id")
        val userChannelId = payload.optString("user_channel_id")
        val expectedUsd =
            jsonDouble(payload, "expected_usd")?.let(StabilityAllocation::normalizeExpectedUsd)
                ?: return null
        val backingSats = payload.integerOrNull("backing_sats") ?: return null
        val syncVersion = payload.integerOrNull("sync_version") ?: return null
        if (
            !TradeProtocol.isCanonicalIdentifier(channelId) ||
                userChannelId.isBlank() ||
                !expectedUsd.isFinite() ||
                expectedUsd < 0.0 ||
                backingSats < 0L ||
                syncVersion <= 0L
        )
            return null

        val correlationKeys = listOf("trade_id", "trade_payment_id", "request_hash")
        val present = correlationKeys.count { payload.has(it) && !payload.isNull(it) }
        val correlation =
            when (present) {
                0 -> null
                3 -> parseCorrelation(payload) ?: return null
                else -> return null
            }
        return TradeControlMessage.Sync(
            channelId,
            userChannelId,
            expectedUsd,
            backingSats,
            syncVersion,
            correlation,
        )
    }

    /** The three ids that tie a result to its trade, or null when one is malformed. */
    private fun parseCorrelation(payload: JSONObject): TradeCorrelation? =
        TradeCorrelation(
                payload.getString("trade_id"),
                payload.getString("trade_payment_id"),
                payload.getString("request_hash"),
            )
            .takeIf {
                TradeProtocol.isCanonicalIdentifier(it.tradeId) &&
                    TradeProtocol.isCanonicalIdentifier(it.tradePaymentId) &&
                    TradeProtocol.isCanonicalIdentifier(it.requestHash)
            }

    private fun parseRejection(payload: JSONObject): TradeControlMessage.Rejected? {
        val allowed =
            setOf(
                "type",
                "channel_id",
                "trade_id",
                "trade_payment_id",
                "request_hash",
                "reason_code",
                "decided_at",
            )
        if (payload.keys().asSequence().any { it !in allowed }) return null
        val channelId = payload.getString("channel_id")
        val correlation = parseCorrelation(payload) ?: return null
        val reason = payload.getString("reason_code")
        val decidedAt = payload.integerOrNull("decided_at") ?: return null
        if (
            !TradeProtocol.isCanonicalIdentifier(channelId) ||
                reason !in rejectionReasons ||
                decidedAt < 0L
        )
            return null
        return TradeControlMessage.Rejected(channelId, correlation, reason, decidedAt)
    }

    fun rejectionMessage(reason: String): String =
        when (reason) {
            "invalid_amount" -> "The amount is invalid. Review the amount and retry."
            "stale_request" -> "The quote expired before it could be accepted. Refresh and retry."
            "invalid_fee" -> "The fee was invalid. Refresh the quote before retrying."
            "invalid_quote" -> "A valid market quote is required. Refresh and retry."
            "quote_deviation" -> "The market moved outside the quote range. Refresh and retry."
            "insufficient_capacity" ->
                "The channel does not have enough capacity. Reduce the amount."
            "settlement_required" -> "Settle the current stability adjustment before retrying."
            "unsafe_allocation" -> "Cannot preserve the current channel allocation safely."
            else -> "The provider could not process. Try again later."
        }

    private fun jsonDouble(payload: JSONObject, key: String): Double? =
        (payload.opt(key) as? Number)?.toDouble()?.takeIf { it.isFinite() }
}
