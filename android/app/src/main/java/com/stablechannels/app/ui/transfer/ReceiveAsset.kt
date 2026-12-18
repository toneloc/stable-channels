package com.stablechannels.app.ui.transfer

import com.stablechannels.app.services.SwapRail
import com.stablechannels.app.util.Constants
import com.stablechannels.app.util.InputSanitizer
import com.stablechannels.app.util.usdFormatted
import java.math.BigDecimal
import java.math.RoundingMode
import kotlin.math.ceil
import kotlin.math.floor

/** What a wallet without a channel receives with: BTC over Lightning (default) or a stablecoin. */
sealed interface ReceiveAsset {
    /** Ticker shown in the amount field and the selector: BTC, USDT, USDC. */
    val unit: String

    data object Lightning : ReceiveAsset {
        override val unit = "BTC"
    }

    data class Stablecoin(val rail: SwapRail) : ReceiveAsset {
        override val unit: String
            get() = rail.coin
    }
}

/** The amount field's unit: dollars, or the asset's own unit (BTC, USDT, USDC). */
enum class AmountUnit {
    USD,
    NATIVE,
}

/**
 * Token standard of a stablecoin network, shown so users pick the matching option in their wallet.
 */
internal fun tokenStandard(network: String): String? =
    when (network) {
        "Tron" -> "TRC-20"
        "Ethereum" -> "ERC-20"
        "Solana" -> "SPL"
        else -> null
    }

/** "Tron (TRC-20)" */
internal fun networkLabel(network: String): String =
    tokenStandard(network)?.let { "$network ($it)" } ?: network

/** Allowed receive range in USD. */
internal data class UsdRange(val min: Double, val max: Double) {
    fun contains(usd: Double) = usd > 0 && usd >= min && usd <= max

    /** "Up to $100.00" or "$8.81 – $100.00". */
    fun label(): String =
        if (min <= 0.0) "Up to ${max.usdFormatted()}"
        else "${min.usdFormatted()} – ${max.usdFormatted()}"
}

/**
 * The range an asset accepts: Lightning onboarding is capped by the channel limit; a stablecoin
 * rail by the exchange's limits *and* the channel limit. Null for a rail before a price is known.
 */
internal fun rangeFor(asset: ReceiveAsset, btcPrice: Double): UsdRange? =
    when (asset) {
        ReceiveAsset.Lightning -> UsdRange(0.0, Constants.MAX_CHANNEL_USD)
        is ReceiveAsset.Stablecoin -> {
            val min = msatToUsd(asset.rail.minMsat, btcPrice)
            val max = msatToUsd(asset.rail.maxMsat, btcPrice)
            if (min == null || max == null) null
            else
                UsdRange(
                    min = ceil(min * 100) / 100,
                    max = minOf(floor(max * 100) / 100, Constants.MAX_CHANNEL_USD),
                )
        }
    }

/** Decimals the field accepts for a unit: cents for dollars/stablecoins, sats for BTC. */
internal fun maxDecimals(unit: AmountUnit, asset: ReceiveAsset): Int =
    if (unit == AmountUnit.NATIVE && asset == ReceiveAsset.Lightning) 8 else 2

/**
 * The USD value of what was typed. Stablecoins are dollar-pegged, so their unit counts 1:1 (the
 * exchange's fee is shown separately once the invoice exists).
 */
internal fun typedUsd(
    text: String,
    unit: AmountUnit,
    asset: ReceiveAsset,
    btcPrice: Double,
): Double {
    val value = text.toDoubleOrNull() ?: return 0.0
    return when {
        unit == AmountUnit.USD -> value
        asset == ReceiveAsset.Lightning -> if (btcPrice > 0) value * btcPrice else 0.0
        else -> value
    }
}

internal fun usdToSats(usd: Double, btcPrice: Double): Long =
    if (btcPrice > 0 && usd > 0) (usd / btcPrice * Constants.SATS_IN_BTC).toLong() else 0L

/**
 * [usd] written in [unit] for [asset]: what the field shows after a unit or asset switch, so the
 * amount keeps its meaning. Empty for nothing typed.
 */
internal fun formatForField(
    usd: Double,
    unit: AmountUnit,
    asset: ReceiveAsset,
    btcPrice: Double,
): String {
    if (usd <= 0) return ""
    val value =
        if (unit == AmountUnit.NATIVE && asset == ReceiveAsset.Lightning) {
            if (btcPrice <= 0) return ""
            BigDecimal(usd / btcPrice).setScale(8, RoundingMode.HALF_UP)
        } else {
            BigDecimal(usd).setScale(2, RoundingMode.HALF_UP)
        }
    return InputSanitizer.decimal(
        value.stripTrailingZeros().toPlainString(),
        maxDecimals(unit, asset),
    )
}
