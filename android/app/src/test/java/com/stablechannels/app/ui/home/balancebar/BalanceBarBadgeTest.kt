package com.stablechannels.app.ui.home.balancebar

import android.app.Application
import android.graphics.Bitmap
import android.graphics.Canvas
import android.view.View
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.material3.MaterialTheme
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.toArgb
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.unit.dp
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
class BalanceBarBadgeTest {
    @get:Rule val compose = createComposeRule()

    @Test fun `the margin badge is drawn online`() = assertBadgeDrawn(isOnline = true)

    @Test fun `the margin badge is still drawn offline`() = assertBadgeDrawn(isOnline = false)

    private fun assertBadgeDrawn(isOnline: Boolean) {
        lateinit var view: View
        compose.setContent {
            view = LocalView.current
            MaterialTheme {
                BalanceBar(
                    stableUSD = 50.0,
                    nativeSats = 10_000,
                    totalSats = 60_000,
                    btcPrice = 100_000.0,
                    stableSats = 50_000,
                    isOnline = isOnline,
                    modifier = Modifier.fillMaxWidth().padding(horizontal = 34.dp),
                    labelsBadge = { Box(Modifier.size(24.dp).background(Color.Red)) },
                )
            }
        }

        // captureToImage waits for a redraw that never comes under Robolectric.
        val pixels = compose.runOnIdle {
            val bitmap = Bitmap.createBitmap(view.width, view.height, Bitmap.Config.ARGB_8888)
            view.draw(Canvas(bitmap))
            IntArray(bitmap.width * bitmap.height).also {
                bitmap.getPixels(it, 0, bitmap.width, 0, 0, bitmap.width, bitmap.height)
            }
        }
        assertTrue("badge missing, online=$isOnline", pixels.any { it == Color.Red.toArgb() })
    }
}
