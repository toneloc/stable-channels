package com.stablechannels.app.util

import android.content.Context
import com.stablechannels.app.BuildConfig
import java.io.File

object Constants {
    // Trade-entry only; never enforce these limits during settlement or reconciliation.
    const val MAX_STABLE_ALLOCATION_PERCENT = 99L
    const val CLIENT_SAFETY_MARGIN_SATS = 50L
    /**
     * A BTC -> USD trade is refused while the LSP's side of the channel is under this share of the
     * USD balance the trade would give.
     */
    const val MIN_LSP_FUNDING_PERCENT = 10L
    const val SATS_IN_BTC: Long = 100_000_000L
    const val STABLE_CHANNEL_TLV_TYPE: Long = 13_377_331L
    const val SIGNED_STABILITY_TLV_TYPE: Long = 13_377_333L
    /** Maximum signed stability metadata accepted before parsing (src/constants.rs). */
    const val MAX_SIGNED_STABILITY_TLV_VALUE_BYTES: Int = 8 * 1024
    const val STABILITY_PAYMENT_MESSAGE_TYPE = "STABILITY_PAYMENT_V1"
    const val STABILITY_PAYMENT_TTL_SECS: Long = 1_209_600L
    const val STABILITY_PAYMENT_CLOCK_SKEW_SECS: Long = 60L
    const val TRADE_MESSAGE_TYPE = "TRADE_V1"
    const val SYNC_MESSAGE_TYPE = "SYNC_V1"
    const val TRADE_REJECTED_MESSAGE_TYPE = "TRADE_REJECTED_V1"

    const val DEFAULT_NETWORK = "bitcoin"
    const val DEFAULT_USER_ALIAS = "user"
    const val DEFAULT_USER_PORT = 9736
    const val DEFAULT_LSP_ALIAS = "lsp"
    const val DEFAULT_LSP_PORT = 9735

    /**
     * The LSP's HTTP API: https://stablechannels.com/api in release (fixed in
     * app/build.gradle.kts). A debug build can point all of it at another LSP with
     * `-PlspApiBaseUrl=https://<host>/api`, and only the onboarding swap API with
     * `-PonboardingSwapUrl=<url>`.
     */
    private val LSP_API_BASE_URL: String = BuildConfig.LSP_API_BASE_URL
    val LSP_PUSH_REGISTER_URL = "$LSP_API_BASE_URL/register-push"
    val LSP_CHANNEL_EXISTS_URL = "$LSP_API_BASE_URL/channel-exists"
    /** Stablecoin onboarding swap API (#391). */
    val LSP_ONBOARDING_SWAP_BASE_URL: String = BuildConfig.ONBOARDING_SWAP_BASE_URL
    const val PRIVACY_POLICY_URL = "https://stablechannels.com/privacy.html"
    const val SUPPORT_EMAIL = "support@stablechannels.com"
    /** Optional email the user chooses to share, signed with the node key (REGISTER_EMAIL_V1). */
    const val EMAIL_SUBMIT_URL = "https://stablechannels.com/api/register-email"
    const val EMAIL_SUBMIT_TIMEOUT_SECS: Long = 15
    /** The Home email prompt waits this long so it never covers the first look at the balance. */
    const val EMAIL_PROMPT_SHOW_DELAY_MS: Long = 2_000
    const val EMAIL_PROMPT_SAVED_DISMISS_DELAY_MS: Long = 1_400
    const val EMAIL_FIELD_HEIGHT_DP = 52
    const val EMAIL_FIELD_CORNER_RADIUS_DP = 14
    const val EMAIL_FIELD_FOCUS_BORDER_DP = 1.5f
    const val EMAIL_HERO_ICON_CIRCLE_DP = 56
    const val EMAIL_HERO_ICON_CIRCLE_ALPHA = 0.12f
    const val EMAIL_PRIMARY_BUTTON_HEIGHT_DP = 52
    const val EMAIL_DISABLED_ALPHA = 0.4f
    const val MIN_TOUCH_TARGET_DP = 44

    const val PRIMARY_CHAIN_URL = "https://blockstream.info/api"
    const val FALLBACK_CHAIN_URL = "https://mempool.space/api"
    /**
     * Most explorer lookups one batch keeps in flight: public Esplora endpoints rate-limit bursts.
     */
    const val ESPLORA_MAX_CONCURRENT_LOOKUPS = 4
    const val DEFAULT_LSP_PUBKEY =
        "0388948c5c7775a5eda3ee4a96434a270f20f5beeed7e9c99f242f21b87d658850"
    const val DEFAULT_LSP_ADDRESS = "stablechannels.com:9735"

    const val PRICE_CACHE_REFRESH_SECS: Long = 15
    const val PRICE_FETCH_TIMEOUT_SECS: Long = 3
    /**
     * Longer budget for the ~30-day hourly OHLC chart backfill, which is a much larger download
     * than a single-price ticker and must not share the short per-feed ticker timeout.
     */
    const val CHART_FETCH_TIMEOUT_SECS: Long = 30

    const val ONCHAIN_WALLET_SYNC_INTERVAL_SECS: Long = 120
    const val LIGHTNING_WALLET_SYNC_INTERVAL_SECS: Long = 60
    const val FEE_RATE_CACHE_UPDATE_INTERVAL_SECS: Long = 1200

    const val INVOICE_EXPIRY_SECS: Int = 3600
    const val BALANCE_UPDATE_INTERVAL_SECS: Long = 30
    const val STABILITY_CHECK_INTERVAL_SECS: Long = 60
    /** How recently a trade failure must have resolved to be worth resurfacing on launch. */
    const val TRADE_FAILURE_RESURFACE_WINDOW_SECS: Long = 3600

    const val MAX_RISK_LEVEL = 100
    const val STABILITY_THRESHOLD_PERCENT: Double = 0.1
    const val STABILITY_THRESHOLD_USD: Double = 0.25
    const val STABILITY_PAYMENT_COOLDOWN_SECS: Long = 120

    /**
     * How long a payment to the LSP waits for the LSP's books of a send whose deduction waited for
     * a trusted price. The LSP syncs a send it forwards within seconds; an hour leaves room for its
     * retries.
     */
    const val AWAIT_LSP_BOOKS_MAX_SECS: Long = 3_600

    // A stability payment may only be sent when the Lightning wallet synced to chain within
    // this window (two 60s background sync intervals, so one missed tick is tolerated).
    // Keep in sync with STABILITY_MAX_LIGHTNING_SYNC_AGE_SECS in src/constants.rs.
    const val STABILITY_MAX_LIGHTNING_SYNC_AGE_SECS: Long = 120
    const val MIN_DISPLAY_USD: Double = 2.0
    const val MAX_CHANNEL_USD: Double = 100.0
    /** Smallest channel the app opens from on-chain funds: the balance less the network fee. */
    const val MIN_CHANNEL_OPEN_SATS: Long = 10_000L
    /** Confirmations after which a plain on-chain payment, received or sent, counts as final. */
    const val ONCHAIN_PAYMENT_CONFIRMATIONS: Int = 3
    /** A channel close keeps the longer wait. */
    const val CHANNEL_CLOSE_CONFIRMATIONS: Int = 6
    /** Confirmations the newest on-chain deposit needs before the balance can open a channel. */
    const val MIN_CHANNEL_OPEN_DEPOSIT_CONFIRMATIONS: Int = 3
    /** Above this share of the amount, the estimated network fee of an open counts as high. */
    const val HIGH_CHANNEL_OPEN_FEE_PERCENT: Long = 2L
    /** Stable-channel trade fee paid to the LSP as the TRADE_V1 keysend amount. */
    const val STABLE_CHANNEL_TRADE_FEE_RATE: Double = 0.01
    const val LIGHTNING_DEFAULT_FORWARDING_FEE_BASE_MSAT: Long = 1_000L
    const val LIGHTNING_DEFAULT_FORWARDING_FEE_PROPORTIONAL_MILLIONTHS: Long = 0L
    const val ESTIMATED_ONCHAIN_SEND_VBYTES: Long = 140L
    const val ESTIMATED_ONCHAIN_SEND_ALL_VBYTES: Long = 250L
    const val ESTIMATED_CHANNEL_CLOSE_VBYTES: Long = 180L
    /** LDK splice-out spend of the 2-of-2 funding output with channel and destination outputs. */
    const val ESTIMATED_SPLICE_OUT_VBYTES: Long = 180L
    const val MIN_FEE_RATE_SAT_VB: Double = 1.0
    const val MAX_FEE_RATE_SAT_VB: Double = 10_000.0
    /** Rate for estimates before a real rate loads; sends wait for a real rate. */
    const val PLACEHOLDER_FEE_RATE_SAT_VB: Double = 10.0
    const val DEFAULT_CHANNEL_LIFETIME: Int = 2016
    const val MAX_PAYMENT_SIZE_MSAT: Long = 100_000_000_000L
    const val CHANNEL_OVER_PROVISIONING_PPM: Int = 1_000_000

    val DEFAULT_PRICE_FEEDS = PriceOracle.DIRECT_USD_FEEDS
    val FALLBACK_USDT_PRICE_FEEDS = PriceOracle.BITCOIN_USDT_FEEDS
    val USDT_USD_PRICE_FEEDS = PriceOracle.USDT_USD_FEEDS

    object RGSServer {
        const val BITCOIN = "https://rapidsync.lightningdevkit.org/snapshot/"
        const val SIGNET = "https://mutinynet-flow.eldamar.icu/v1/rgs/snapshot/"
        const val TESTNET = "https://rapidsync.lightningdevkit.org/testnet/snapshot/"
    }

    fun userDataDir(context: Context): File {
        val dir = File(context.filesDir, "stablechannels/user")
        if (!dir.exists()) dir.mkdirs()
        return dir
    }
}

data class PriceFeedConfig(
    val name: String,
    val urlFormat: String,
    val jsonPath: List<String>,
)
