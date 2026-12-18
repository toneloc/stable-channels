package com.stablechannels.app.services

import java.io.IOException
import java.util.concurrent.TimeUnit
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import org.json.JSONException
import org.json.JSONObject

/**
 * Client for the LSP's stablecoin onboarding swap API (#391): a user without a channel pays USDT or
 * USDC to a swap provider, which pays the wallet's LSPS2 JIT invoice. The wire contract lives in
 * server/stable-channels-lsp/src/handlers/onboarding_swap.rs. Onboarding itself still completes
 * only on LDK's PaymentReceived/ChannelReady, never on a provider state.
 *
 * Calls are blocking (like AppState.lspChannelExists); run them on Dispatchers.IO.
 */
interface OnboardingSwapService {
    fun options(): SwapOptions

    fun create(nodeId: String, bolt11: String, paymentHash: String, payInAsset: String): SwapAttempt

    fun status(nodeId: String, paymentHash: String): SwapAttempt

    fun settled(paymentHash: String, preimage: String)

    fun refund(nodeId: String, paymentHash: String, refundAddress: String): SwapAttempt
}

/** Swap state names exactly as the LSP sends them (server swap::SwapState). */
enum class SwapState(val wire: String) {
    AWAITING_DEPOSIT("awaiting_deposit"),
    CONFIRMING("confirming"),
    EXCHANGING("exchanging"),
    PAYING_INVOICE("paying_invoice"),
    /** Provider says it paid. Not settlement: only LDK's PaymentReceived completes onboarding. */
    COMPLETED("completed"),
    EXPIRED("expired"),
    REFUND_REQUIRED("refund_required"),
    REFUND_PENDING("refund_pending"),
    REFUNDED("refunded"),
    ATTENTION("attention"),
    FAILED("failed"),
    /** A state this app version does not know; shown like attention, never guessed. */
    UNKNOWN("unknown");

    val isTerminal: Boolean
        get() = this == EXPIRED || this == REFUNDED || this == ATTENTION || this == FAILED

    companion object {
        fun fromWire(value: String?): SwapState =
            entries.firstOrNull { it.wire == value && it != UNKNOWN } ?: UNKNOWN
    }
}

/** How a deposit can be lost on a rail (server DepositRisk); both get a warning card. */
enum class DepositRisk(val wire: String) {
    /** A 0x address is the same on every EVM chain: wrong network or wrong token loses funds. */
    CHAIN_AMBIGUOUS("chain_ambiguous"),
    /** The address pins the chain, but any other token sent to it is lost. */
    ASSET_ONLY("asset_only");

    companion object {
        fun fromWire(value: String?): DepositRisk =
            entries.firstOrNull { it.wire == value } ?: CHAIN_AMBIGUOUS
    }
}

data class SwapRail(
    val asset: String,
    val coin: String,
    val network: String,
    val depositRisk: DepositRisk,
    val minMsat: Long,
    val maxMsat: Long,
)

data class SwapOptions(val enabled: Boolean, val rails: List<SwapRail>)

/** USD valuations of both sides; their gap is the swap fee. Never an amount to send. */
data class SwapFee(val payInUsd: String, val payoutUsd: String)

data class SwapAttempt(
    val paymentHash: String,
    val payInAsset: String,
    val coin: String,
    val network: String,
    val amountMsat: Long,
    val providerOrderId: String,
    val depositAddress: String,
    /** Exact decimal string to send, e.g. "9.81"; never parsed into a float. */
    val depositAmount: String,
    val depositMemo: String?,
    val depositRisk: DepositRisk,
    val networkWarningTitle: String,
    val networkWarning: String,
    val state: SwapState,
    /** Refund reason (underpaid, overpaid, late_deposit, …) or attention reason. */
    val stateReason: String?,
    /** Provider deposit deadline, unix seconds. */
    val expiresAt: Long,
    val settled: Boolean,
    val refundAddress: String?,
    val fee: SwapFee?,
)

/** Typed failures with a user-facing message; the server's own text is kept in [detail]. */
sealed class OnboardingSwapError(message: String, val detail: String? = null) : Exception(message) {
    /** 401. Almost always a phone clock more than 5 minutes off (signed timestamps expire). */
    class BadSignature(detail: String?) :
        OnboardingSwapError(
            "Check that your phone's date and time are set automatically, then try again.",
            detail,
        )

    /** 404 "onboarding swaps disabled". */
    class Disabled(detail: String?) :
        OnboardingSwapError("Paying with stablecoins is not available right now.", detail)

    /** 404 for a swap the LSP does not know (or that belongs to another wallet). */
    class NotFound(detail: String?) :
        OnboardingSwapError("This payment could not be found. Start again.", detail)

    /** 409: wrong state, already settled, or a refund already requested (maybe elsewhere). */
    class Conflict(detail: String?, val refundAddress: String?) :
        OnboardingSwapError(
            when {
                refundAddress != null -> "A refund was already requested to $refundAddress."
                detail?.contains("contact support") == true ->
                    "A refund was already requested. Please contact support with your order ID."
                else -> "This payment changed state. Refresh and try again."
            },
            detail,
        )

    /** 429: the LSP or the exchange is limiting new payments. */
    class RateLimited(detail: String?) :
        OnboardingSwapError("Too many requests right now. Wait a minute and try again.", detail)

    /** 502/503: the exchange or the LSP's node is unreachable. */
    class ProviderUnavailable(detail: String?) :
        OnboardingSwapError(
            "The exchange is temporarily unavailable. Try again in a few minutes.",
            detail,
        )

    /** 400 and anything unexpected; the server message is user-readable for 400s. */
    class Invalid(detail: String?) :
        OnboardingSwapError(detail?.takeIf { it.isNotBlank() } ?: "Something went wrong.", detail)

    class Network(cause: IOException) :
        OnboardingSwapError(
            "Couldn't reach Stable Channels. Check your connection and try again."
        ) {
        init {
            initCause(cause)
        }
    }
}

/** What to do with a pending swap found at startup. Pure, so the rules are unit-tested. */
object OnboardingSwapResume {
    /** The LSP keeps polling an unsettled attempt for 7 days (server swap_poller). */
    const val REFUND_WINDOW_SECS = 7 * 86_400L

    enum class Action {
        /** A channel exists: onboarding finished. Report settlement if we can, then forget. */
        SETTLE_AND_FORGET,
        /** The invoice can still be paid: reopen the deposit screen and refresh status. */
        SHOW,
        /**
         * The invoice expired, but the deposit may still need a refund: ask the LSP once and keep
         * the swap only if it is on the refund path.
         */
        CHECK_REFUND,
        FORGET,
    }

    fun decide(
        createdAt: Long,
        invoiceExpirySecs: Long,
        hasChannel: Boolean,
        nowSecs: Long,
    ): Action =
        when {
            hasChannel -> Action.SETTLE_AND_FORGET
            nowSecs < createdAt + invoiceExpirySecs -> Action.SHOW
            nowSecs < createdAt + REFUND_WINDOW_SECS -> Action.CHECK_REFUND
            else -> Action.FORGET
        }

    fun isRefundPath(state: SwapState): Boolean =
        state == SwapState.REFUND_REQUIRED || state == SwapState.REFUND_PENDING
}

/** Wire format, kept pure so it is unit-tested without a server. */
object OnboardingSwapProtocol {
    const val MESSAGE_TYPE = "ONBOARDING_SWAP_V1"

    /**
     * Canonical ONBOARDING_SWAP_V1 bytes, byte-identical to the Rust `OnboardingSwapSigned`
     * serialization: field order is fixed and strings are escaped exactly as serde_json does.
     */
    fun signedPayload(
        action: String,
        nodeId: String,
        paymentHash: String,
        payInAsset: String,
        refundAddress: String,
        ts: Long,
    ): String =
        "{\"type\":${quote(MESSAGE_TYPE)},\"action\":${quote(action)},\"node_id\":${quote(nodeId)}," +
            "\"payment_hash\":${quote(paymentHash)},\"pay_in_asset\":${quote(payInAsset)}," +
            "\"refund_address\":${quote(refundAddress)},\"ts\":$ts}"

    /** serde_json string escaping: `"` `\` and control characters only; lowercase \u00xx. */
    internal fun quote(value: String): String {
        val out = StringBuilder(value.length + 2).append('"')
        for (c in value) {
            when (c) {
                '"' -> out.append("\\\"")
                '\\' -> out.append("\\\\")
                '\n' -> out.append("\\n")
                '\r' -> out.append("\\r")
                '\t' -> out.append("\\t")
                '\b' -> out.append("\\b")
                '\u000C' -> out.append("\\f")
                else -> if (c < ' ') out.append("\\u%04x".format(c.code)) else out.append(c)
            }
        }
        return out.append('"').toString()
    }

    fun parseOptions(json: JSONObject): SwapOptions {
        val rails = json.optJSONArray("rails")
        return SwapOptions(
            enabled = json.optBoolean("enabled", false),
            rails =
                (0 until (rails?.length() ?: 0)).map { i ->
                    val r = rails!!.getJSONObject(i)
                    SwapRail(
                        asset = r.getString("asset"),
                        coin = r.getString("coin"),
                        network = r.getString("network"),
                        depositRisk = DepositRisk.fromWire(r.optString("deposit_risk")),
                        minMsat = r.getLong("min_msat"),
                        maxMsat = r.getLong("max_msat"),
                    )
                },
        )
    }

    fun parseAttempt(json: JSONObject): SwapAttempt =
        SwapAttempt(
            paymentHash = json.getString("payment_hash"),
            payInAsset = json.getString("pay_in_asset"),
            coin = json.getString("coin"),
            network = json.getString("network"),
            amountMsat = json.getLong("amount_msat"),
            providerOrderId = json.getString("provider_order_id"),
            depositAddress = json.getString("deposit_address"),
            // Kept as the server's string: "9.81" must copy as "9.81", not 9.8100000001.
            depositAmount = json.get("deposit_amount").toString(),
            depositMemo = json.nullableString("deposit_memo"),
            depositRisk = DepositRisk.fromWire(json.optString("deposit_risk")),
            networkWarningTitle = json.optString("network_warning_title"),
            networkWarning = json.optString("network_warning"),
            state = SwapState.fromWire(json.optString("provider_state")),
            stateReason = json.nullableString("state_reason"),
            expiresAt = json.optLong("expires_at"),
            settled = json.optBoolean("settled", false),
            refundAddress = json.nullableString("refund_address"),
            fee =
                json.optJSONObject("fee")?.let {
                    SwapFee(it.optString("pay_in_usd"), it.optString("payout_usd"))
                },
        )

    /** Map an HTTP error status and `{"error": …}` body to a typed error. */
    fun errorFor(code: Int, body: String?): OnboardingSwapError {
        val json = body?.let { runCatching { JSONObject(it) }.getOrNull() }
        val detail = json?.nullableString("error") ?: body?.takeIf { it.isNotBlank() }
        return when (code) {
            401 -> OnboardingSwapError.BadSignature(detail)
            404 ->
                if (detail?.contains("disabled") == true) OnboardingSwapError.Disabled(detail)
                else OnboardingSwapError.NotFound(detail)
            409 -> OnboardingSwapError.Conflict(detail, json?.nullableString("refund_address"))
            429 -> OnboardingSwapError.RateLimited(detail)
            502,
            503,
            504 -> OnboardingSwapError.ProviderUnavailable(detail)
            else -> OnboardingSwapError.Invalid(detail)
        }
    }

    private fun JSONObject.nullableString(key: String): String? =
        if (isNull(key)) null else optString(key).takeIf { it.isNotEmpty() }
}

/**
 * OkHttp implementation. [sign] is NodeService.signMessage. Signatures and bodies are never logged:
 * request bodies carry signatures and responses carry deposit details.
 */
class HttpOnboardingSwapService(
    private val baseUrl: String,
    client: OkHttpClient,
    private val sign: (ByteArray) -> String,
    private val nowSecs: () -> Long = { System.currentTimeMillis() / 1000 },
) : OnboardingSwapService {
    // create asks the exchange for an order (and a fee quote) before answering: allow for it.
    private val client =
        client
            .newBuilder()
            .readTimeout(25, TimeUnit.SECONDS)
            .callTimeout(30, TimeUnit.SECONDS)
            .build()

    override fun options(): SwapOptions =
        OnboardingSwapProtocol.parseOptions(post("options", JSONObject()))

    override fun create(
        nodeId: String,
        bolt11: String,
        paymentHash: String,
        payInAsset: String,
    ): SwapAttempt {
        val body =
            signed("create", nodeId, paymentHash, payInAsset, "")
                .put("bolt11", bolt11)
                .put("pay_in_asset", payInAsset)
        return OnboardingSwapProtocol.parseAttempt(post("create", body))
    }

    override fun status(nodeId: String, paymentHash: String): SwapAttempt =
        OnboardingSwapProtocol.parseAttempt(
            post(
                "status",
                signed("status", nodeId, paymentHash, "", "").put("payment_hash", paymentHash),
            )
        )

    override fun settled(paymentHash: String, preimage: String) {
        post("settled", JSONObject().put("payment_hash", paymentHash).put("preimage", preimage))
    }

    override fun refund(nodeId: String, paymentHash: String, refundAddress: String): SwapAttempt {
        val body =
            signed("refund", nodeId, paymentHash, "", refundAddress)
                .put("payment_hash", paymentHash)
                .put("refund_address", refundAddress)
        return OnboardingSwapProtocol.parseAttempt(post("refund", body))
    }

    /** `{node_id, ts, signature}`; the signature covers the canonical bytes for this action. */
    private fun signed(
        action: String,
        nodeId: String,
        paymentHash: String,
        payInAsset: String,
        refundAddress: String,
    ): JSONObject {
        val ts = nowSecs()
        val payload =
            OnboardingSwapProtocol.signedPayload(
                action,
                nodeId,
                paymentHash,
                payInAsset,
                refundAddress,
                ts,
            )
        return JSONObject()
            .put("node_id", nodeId)
            .put("ts", ts)
            .put("signature", sign(payload.toByteArray(Charsets.UTF_8)))
    }

    private fun post(path: String, body: JSONObject): JSONObject {
        val request =
            Request.Builder()
                .url("${baseUrl.trimEnd('/')}/$path")
                .post(body.toString().toRequestBody("application/json".toMediaType()))
                .build()
        try {
            client.newCall(request).execute().use { response ->
                val text = response.body?.string().orEmpty()
                if (!response.isSuccessful)
                    throw OnboardingSwapProtocol.errorFor(response.code, text)
                return JSONObject(text)
            }
        } catch (e: IOException) {
            throw OnboardingSwapError.Network(e)
        } catch (e: JSONException) {
            throw OnboardingSwapError.Invalid("Unexpected response from Stable Channels.")
        }
    }
}
