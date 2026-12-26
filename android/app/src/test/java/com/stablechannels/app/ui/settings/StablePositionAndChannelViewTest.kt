package com.stablechannels.app.ui.settings

import androidx.activity.ComponentActivity
import androidx.compose.foundation.layout.Column
import androidx.compose.ui.test.assertCountEquals
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithText
import com.stablechannels.app.domain.balance.ChannelAllocation
import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.models.StableChannel
import com.stablechannels.app.models.USD
import com.stablechannels.app.ui.home.balancebar.BalanceBar
import com.stablechannels.app.util.btcSpacedFormatted
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class StablePositionAndChannelViewTest {

    @get:Rule val compose = createAndroidComposeRule<ComponentActivity>()

    @Test
    fun `stable position displays clamped backing sats matching home claimable total`() {
        val sc =
            StableChannel(
                expectedUSD = USD(150.0),
                backingSats = 150_000L,
                stableReceiverBTC = Bitcoin(150_000L),
            )
        val claimableSats = 149_056L
        val allocation =
            ChannelAllocation.forChannel(
                stableUSD = sc.expectedUSD.amount,
                lightningBalanceSats = claimableSats,
                btcPrice = 100_000.0,
                backingSats = sc.backingSats,
            )

        compose.setContent {
            Column {
                StablePositionContent(sc = sc, lightningSats = claimableSats, btcPrice = 100_000.0)
                BalanceBar(
                    stableUSD = sc.expectedUSD.amount,
                    nativeSats = allocation.nativeSats,
                    totalSats = claimableSats,
                    btcPrice = 100_000.0,
                    showBtcFormat = true,
                    stableSats = allocation.stableSats,
                )
            }
        }

        // Clamped backing is shown in both StablePositionContent and BalanceBar instead of raw
        // 150,000 sats.
        compose.onNodeWithText("Stabilized").assertIsDisplayed()
        compose.onNodeWithText("\u00B7 ${149_056L.btcSpacedFormatted()} BTC").assertExists()
        compose.onNodeWithText("${149_056L.btcSpacedFormatted()} BTC").assertExists()
        compose.onAllNodesWithText("${0L.btcSpacedFormatted()} BTC").assertCountEquals(2)
        compose.onAllNodesWithText("${150_000L.btcSpacedFormatted()} BTC").assertCountEquals(0)
    }

    @Test
    fun `recorded zero backing renders zero backing even when expected usd is positive`() {
        val sc =
            StableChannel(
                expectedUSD = USD(50.0),
                backingSats = 0L,
                stableReceiverBTC = Bitcoin(150_000L),
            )

        compose.setContent {
            StablePositionContent(
                sc = sc,
                lightningSats = 149_056L,
                btcPrice = 100_000.0,
                hasBackingSats = true,
            )
        }

        // Zero backing shows no BTC beside the stabilized dollars; all of it is native.
        compose.onNodeWithText("\u00B7 ${0L.btcSpacedFormatted()} BTC").assertDoesNotExist()
        compose.onNodeWithText("${149_056L.btcSpacedFormatted()} BTC").assertIsDisplayed()
    }

    @Test
    fun `channel reserve section shows reserve row only when positive and always shows note`() {
        compose.setContent { ChannelReserveSection(reserveSats = 1_498L) }

        compose.onNodeWithText("Channel Reserve").assertIsDisplayed()
        compose.onNodeWithText("${1_498L.btcSpacedFormatted()} BTC").assertIsDisplayed()
        compose
            .onNodeWithText(
                "Outbound is your spendable Lightning balance. The channel reserve and onchain commitment and anchor reserves are held in the channel until it closes."
            )
            .assertIsDisplayed()
    }

    @Test
    fun `channel reserve section hides reserve row when zero`() {
        compose.setContent { ChannelReserveSection(reserveSats = 0L) }

        compose.onNodeWithText("Channel Reserve").assertDoesNotExist()
        compose
            .onNodeWithText(
                "Outbound is your spendable Lightning balance. The channel reserve and onchain commitment and anchor reserves are held in the channel until it closes."
            )
            .assertIsDisplayed()
    }
}
