package com.stablechannels.app.ui.transfer

import com.stablechannels.app.services.SwapState
import com.stablechannels.app.ui.history.swapAmountText
import com.stablechannels.app.ui.history.swapDirectionLabel
import com.stablechannels.app.ui.history.swapStatusLabel
import java.util.Locale
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** Amount units, ranges and labels behind the redesigned Receive screen. */
class ReceiveAssetTest {
    private val price = 83_000.0
    private val tron = ReceiveAsset.Stablecoin(StablecoinSamples.rails[0]) // min 10,611 sats
    private val ethereum = ReceiveAsset.Stablecoin(StablecoinSamples.rails[2]) // min 22,401 sats

    @Test
    fun lightningRangeIsTheChannelLimit() {
        val range = rangeFor(ReceiveAsset.Lightning, price)!!
        assertEquals("Up to $100.00", range.label())
        assertTrue(range.contains(25.0))
        assertFalse(range.contains(0.0))
        assertFalse(range.contains(100.01))
    }

    @Test
    fun stablecoinRangeIsTheExchangeMinimumCappedByTheChannelLimit() {
        val range = rangeFor(tron, price)!!
        // 10,611 sats at $83,000 = $8.807… → rounded up to $8.81; exchange max is far above $100.
        assertEquals("$8.81 – $100.00", range.label())
        assertFalse(range.contains(5.0))
        assertTrue(range.contains(25.0))
        assertEquals("$18.60 – $100.00", rangeFor(ethereum, price)!!.label())
        assertNull(rangeFor(tron, 0.0))
    }

    @Test
    fun typedAmountIsReadInItsUnit() {
        assertEquals(25.0, typedUsd("25", AmountUnit.USD, ReceiveAsset.Lightning, price), 1e-9)
        assertEquals(
            24.9,
            typedUsd("0.0003", AmountUnit.NATIVE, ReceiveAsset.Lightning, price),
            1e-9,
        )
        // Stablecoins are dollar-pegged: 25 USDT counts as $25.
        assertEquals(25.0, typedUsd("25", AmountUnit.NATIVE, tron, price), 1e-9)
        assertEquals(0.0, typedUsd("", AmountUnit.USD, tron, price), 1e-9)
        assertEquals(30_120L, usdToSats(25.0, price))
    }

    @Test
    fun switchingUnitsKeepsTheAmountsMeaning() {
        assertEquals(
            "0.0003012",
            formatForField(25.0, AmountUnit.NATIVE, ReceiveAsset.Lightning, price),
        )
        assertEquals("25", formatForField(25.0, AmountUnit.USD, ReceiveAsset.Lightning, price))
        assertEquals("24.9", formatForField(24.9, AmountUnit.NATIVE, tron, price))
        assertEquals("", formatForField(0.0, AmountUnit.USD, tron, price))
        assertEquals(8, maxDecimals(AmountUnit.NATIVE, ReceiveAsset.Lightning))
        assertEquals(2, maxDecimals(AmountUnit.NATIVE, tron))
    }

    @Test
    fun networkLabelsNameTheTokenStandard() {
        assertEquals("Tron (TRC-20)", networkLabel("Tron"))
        assertEquals("Ethereum (ERC-20)", networkLabel("Ethereum"))
        assertEquals("Solana (SPL)", networkLabel("Solana"))
    }

    @Test
    fun dropdownUsesShortNetworkNames() {
        assertEquals("Tron", shortNetwork("Tron"))
        assertEquals("Eth", shortNetwork("Ethereum"))
        assertEquals("Sol", shortNetwork("Solana"))
        assertEquals("Eth", assetNetwork(ethereum))
    }

    @Test
    fun bannerIsOneShortLineNamingTheTokenStandard() {
        assertEquals("Send only USDT (TRC-20)", stablecoinBannerText(StablecoinSamples.rails[0]))
        assertEquals("Send only USDT (ERC-20)", stablecoinBannerText(StablecoinSamples.rails[2]))
        assertEquals("Send only USDC (SPL)", stablecoinBannerText(StablecoinSamples.rails[3]))
    }

    @Test
    fun invoiceExpiresSevenDaysAfterCreation() {
        // 24 Oct 2026 12:00 UTC + 7 days.
        val created = 1_792_843_200L
        assertEquals("31 Oct, 2026", expiryDate(created, Locale.US))
    }

    @Test
    fun historyRowShowsTheFullDepositSignedOnlyWhenReceived() {
        // 25.48 USDT deposit (fee included) shows as $25.48.
        assertEquals("$25.48", swapAmountText(StablecoinSamples.attempt(SwapState.EXCHANGING)))
        assertEquals("+$25.48", swapAmountText(StablecoinSamples.attempt(SwapState.COMPLETED)))
        assertEquals("$25.48", swapAmountText(StablecoinSamples.attempt(SwapState.EXPIRED)))
        assertEquals("$25.48", swapAmountText(StablecoinSamples.attempt(SwapState.REFUNDED)))
    }

    @Test
    fun directionMatchesWhereTheMoneyWent() {
        assertEquals("Receiving", swapDirectionLabel(SwapState.CONFIRMING))
        assertEquals("Received", swapDirectionLabel(SwapState.COMPLETED))
        assertEquals("Not received", swapDirectionLabel(SwapState.EXPIRED))
        assertEquals("Not received", swapDirectionLabel(SwapState.ATTENTION))
        assertEquals("Refunding", swapDirectionLabel(SwapState.REFUND_REQUIRED))
        assertEquals("Refunded", swapDirectionLabel(SwapState.REFUNDED))
    }

    @Test
    fun historyStatusLabels() {
        assertEquals("Waiting for deposit", swapStatusLabel(SwapState.AWAITING_DEPOSIT))
        assertEquals("Converting", swapStatusLabel(SwapState.EXCHANGING))
        assertEquals("Refund needed", swapStatusLabel(SwapState.REFUND_REQUIRED))
        assertEquals("Completed", swapStatusLabel(SwapState.COMPLETED))
    }
}
