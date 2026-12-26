package com.stablechannels.app.ui.collateral

import android.content.Context
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import com.stablechannels.app.AppState
import com.stablechannels.app.R
import com.stablechannels.app.domain.ChannelSides
import com.stablechannels.app.domain.LspBackingPolicy
import com.stablechannels.app.domain.collateral.CollateralCoverage
import com.stablechannels.app.domain.collateral.LspCollateralHealth
import com.stablechannels.app.domain.collateral.LspCollateralPolicy
import com.stablechannels.app.domain.collateral.LspCollateralStatus
import com.stablechannels.app.services.StabilityService.StabilityAction
import com.stablechannels.app.services.StabilityService.StabilityCheckResult
import com.stablechannels.app.util.usdFormatted
import java.util.Locale

internal val LspCollateralHealth.labelRes: Int
    get() =
        when (this) {
            LspCollateralHealth.HEALTHY -> R.string.collateral_health_healthy
            LspCollateralHealth.CAUTION -> R.string.collateral_health_caution
            LspCollateralHealth.LOW -> R.string.collateral_health_low
        }

/** Healthy starts at 75%, so its text must not promise full coverage. */
private val LspCollateralHealth.guidanceRes: Int
    get() =
        when (this) {
            LspCollateralHealth.HEALTHY -> R.string.collateral_guidance_healthy
            LspCollateralHealth.CAUTION -> R.string.collateral_guidance_caution
            LspCollateralHealth.LOW -> R.string.collateral_guidance_low
        }

internal val CollateralCoverage.headlineRes: Int
    get() =
        when (this) {
            is CollateralCoverage.Active -> value.health.labelRes
            CollateralCoverage.Unavailable -> R.string.collateral_unavailable
            CollateralCoverage.NotStabilized -> R.string.empty_collateral_status
        }

internal val CollateralCoverage.footerRes: Int
    get() =
        when (this) {
            is CollateralCoverage.Active -> value.health.guidanceRes
            CollateralCoverage.Unavailable -> R.string.footer_collateral_unavailable
            CollateralCoverage.NotStabilized -> R.string.footer_collateral_inactive
        }

internal fun LspCollateralStatus.coverageText(context: Context): String =
    context.getString(
        R.string.collateral_coverage,
        providerUSD.usdFormatted(),
        stabilizedUSD.usdFormatted(),
    )

internal val StabilityAction.pegLabelRes: Int
    get() =
        when (this) {
            StabilityAction.STABLE -> R.string.peg_status_on_peg
            StabilityAction.PAY -> R.string.peg_status_settling
            StabilityAction.CHECK_ONLY -> R.string.peg_status_checking
            StabilityAction.HIGH_RISK_NO_ACTION -> R.string.peg_status_paused
        }

internal fun StabilityCheckResult.pegText(label: String): String =
    "$label \u00B7 ${String.format(Locale.US, "%.2f%%", percentFromPar)}"

/** Both sides of the ready stable channel, null until it is ready. */
@Composable
internal fun rememberStableSides(appState: AppState): ChannelSides? {
    val channels by appState.channelSnapshots.collectAsState()
    val sc by appState.stableChannel.collectAsState()
    return LspBackingPolicy.stableSides(channels, sc.userChannelId)
}

@Composable
internal fun rememberCollateralStatus(appState: AppState): LspCollateralStatus? {
    val sides = rememberStableSides(appState)
    val sc by appState.stableChannel.collectAsState()
    val spot by appState.priceService.currentPrice.collectAsState()
    val price = LspCollateralPolicy.spotOrBookedPrice(spot, sc.latestPrice)
    return LspCollateralPolicy.evaluate(sides, sc.expectedUSD.amount, price)
}
