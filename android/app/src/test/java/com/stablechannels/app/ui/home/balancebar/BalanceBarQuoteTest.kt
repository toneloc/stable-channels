package com.stablechannels.app.ui.home.balancebar

import android.app.Application
import android.graphics.Bitmap
import android.graphics.Canvas
import android.view.View
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.mutableDoubleStateOf
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.toPixelMap
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.test.assertCountEquals
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.onNodeWithText
import com.stablechannels.app.domain.balance.ChannelAllocation
import com.stablechannels.app.util.btcSpacedFormatted
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class BalanceBarQuoteTest {
    @get:Rule val compose = createComposeRule()

    private lateinit var view: View
    private val price = mutableDoubleStateOf(0.0)

    private fun showBar(backing: Long?, showBTC: Boolean) {
        compose.setContent {
            MaterialTheme {
                view = LocalView.current
                val quote = price.doubleValue
                val allocation =
                    ChannelAllocation.forChannel(
                        40.0,
                        100_000L,
                        quote,
                        backing ?: 0L,
                        hasBackingSats = backing != null,
                    )
                BalanceBar(
                    stableUSD = allocation.stableUSD,
                    nativeSats = allocation.nativeSats,
                    totalSats = allocation.lightningBalanceSats,
                    btcPrice = quote,
                    stableSats = allocation.stableSats,
                    hasBackingSats = backing != null,
                    showBtcFormat = showBTC,
                    modifier = Modifier.testTag("bar"),
                )
            }
        }
    }

    // Sample inside each segment, away from the rounded ends, divider and labels.
    private fun trackColors(vararg positions: Float): List<Color> {
        val bounds = compose.onNodeWithTag("bar").fetchSemanticsNode().boundsInRoot
        val pixels = compose.runOnIdle {
            val bitmap =
                Bitmap.createBitmap(
                    bounds.width.toInt(),
                    bounds.height.toInt(),
                    Bitmap.Config.ARGB_8888,
                )
            val canvas = Canvas(bitmap)
            canvas.translate(-bounds.left, -bounds.top)
            view.draw(canvas)
            bitmap.asImageBitmap().toPixelMap()
        }
        return positions.map { pixels[(pixels.width * it).toInt(), pixels.height / 8] }
    }

    private fun assertTrack(stableAt: Float, nativeAt: Float) {
        val (left, right) = trackColors(stableAt, nativeAt)
        assertTrue("Expected green at $stableAt, saw $left", left.green > left.red)
        assertTrue("Expected orange at $nativeAt, saw $right", right.red > right.green)
    }

    @Test
    fun missingBackingAndQuoteShowANeutralTrackUntilThePriceArrives() {
        showBar(backing = null, showBTC = true)
        compose.onAllNodesWithText("...").assertCountEquals(2)
        val (left, right) = trackColors(0.2f, 0.8f)
        assertTrue(left == right)
        compose.runOnIdle { price.doubleValue = 100_000.0 }
        assertTrack(stableAt = 0.35f, nativeAt = 0.45f)
    }

    @Test
    fun recordedZeroBackingIsDifferentFromMissingBacking() {
        showBar(backing = 0L, showBTC = true)
        compose.onNodeWithText("${100_000L.btcSpacedFormatted()} BTC").assertExists()
        assertTrue(trackColors(0.1f, 0.9f).all { it.red > it.green })
    }

    @Test
    fun missingQuoteUsesKnownSatsAndThePricedSplitReturnsWithTheQuote() {
        showBar(backing = 40_000L, showBTC = true)
        compose.onNodeWithText("${40_000L.btcSpacedFormatted()} BTC").assertExists()
        compose.onNodeWithText("${60_000L.btcSpacedFormatted()} BTC").assertExists()
        assertTrack(stableAt = 0.35f, nativeAt = 0.45f)

        // With $120 of native BTC, $40 is now one quarter of the priced total.
        compose.runOnIdle { price.doubleValue = 200_000.0 }
        assertTrack(stableAt = 0.20f, nativeAt = 0.30f)
    }

    @Test
    fun missingQuoteDoesNotTurnTheWholeTrackGreenInUsdMode() {
        showBar(backing = 40_000L, showBTC = false)
        compose.onNodeWithText("$40.00").assertExists()
        compose.onNodeWithText("...").assertExists()
        assertTrack(stableAt = 0.35f, nativeAt = 0.45f)
    }
}
