package com.stablechannels.app.ui.collateral

import android.app.Application
import androidx.test.core.app.ApplicationProvider
import com.stablechannels.app.domain.collateral.CollateralCoverage
import com.stablechannels.app.domain.collateral.LspCollateralHealth
import com.stablechannels.app.domain.collateral.LspCollateralPolicy
import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.services.StabilityService.StabilityAction
import com.stablechannels.app.services.StabilityService.StabilityCheckResult
import com.stablechannels.app.util.abbreviatedID
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class CollateralTextTest {
    private val context = ApplicationProvider.getApplicationContext<Application>()

    @Test
    fun `each health tier and peg action has its own label`() {
        assertEquals(
            listOf("Healthy", "Caution", "Low"),
            LspCollateralHealth.entries.map { context.getString(it.labelRes) },
        )
        assertEquals(
            listOf("On peg", "Settling", "Checking", "Paused"),
            listOf(
                    StabilityAction.STABLE,
                    StabilityAction.PAY,
                    StabilityAction.CHECK_ONLY,
                    StabilityAction.HIGH_RISK_NO_ACTION,
                )
                .map { context.getString(it.pegLabelRes) },
        )
    }

    @Test
    fun `peg text shows the label and two decimal distance from par`() {
        val peg = StabilityCheckResult(StabilityAction.PAY, 1.236, 0.0, 0.0, 0.0)
        assertEquals(
            "Settling \u00B7 1.24%",
            peg.pegText(context.getString(peg.action.pegLabelRes)),
        )
    }

    @Test
    fun `coverage texts name the dollars and never promise full coverage when healthy`() {
        val status = LspCollateralPolicy.evaluate(1_000.0, 800_000, 100_000.0)!!
        val coverage = CollateralCoverage.of(status, 1_000.0)
        assertEquals("Healthy", context.getString(coverage.headlineRes))
        assertEquals(
            "Provider liquidity covers most or all of your stabilized balance at the current price.",
            context.getString(coverage.footerRes),
        )
        assertEquals(
            "$800.00 provider backing for $1,000.00 stabilized",
            status.coverageText(context),
        )
        assertEquals(
            "No stabilized USD balance yet",
            context.getString(CollateralCoverage.NotStabilized.headlineRes),
        )
    }

    @Test
    fun `long ids keep the first and last eight`() {
        assertEquals("01234567\u2026cdef0123", "0123456789abcdef0123".abbreviatedID())
        assertEquals("0123456789abcdef", "0123456789abcdef".abbreviatedID())
        assertEquals("", "".abbreviatedID())
    }

    @Test
    fun `bitcoin formatting keeps the spaced digits and suffix`() {
        assertEquals("0.00\u2009100\u2009000 BTC", Bitcoin(100_000).formatted)
    }
}
