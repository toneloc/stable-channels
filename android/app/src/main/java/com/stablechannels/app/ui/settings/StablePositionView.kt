package com.stablechannels.app.ui.settings

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Check
import androidx.compose.material.icons.filled.ContentCopy
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import com.stablechannels.app.AppState
import com.stablechannels.app.R
import com.stablechannels.app.domain.ChannelSides
import com.stablechannels.app.domain.balance.ChannelAllocation
import com.stablechannels.app.domain.collateral.CollateralCoverage
import com.stablechannels.app.domain.collateral.LspCollateralPolicy
import com.stablechannels.app.domain.collateral.LspCollateralStatus
import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.models.StableChannel
import com.stablechannels.app.services.StabilityService
import com.stablechannels.app.services.StabilityService.StabilityAction
import com.stablechannels.app.ui.collateral.*
import com.stablechannels.app.ui.components.SectionCard
import com.stablechannels.app.util.abbreviatedID
import kotlinx.coroutines.delay

private val PositionCardPadding = PaddingValues(horizontal = 16.dp, vertical = 4.dp)

@Composable
fun StablePositionView(appState: AppState) {
    val sc by appState.stableChannel.collectAsState()
    val hasAuthoritativeBacking by appState.hasAuthoritativeBacking.collectAsState()
    val lightningSats by appState.lightningBalanceSats.collectAsState()
    val btcPrice by appState.priceService.currentPrice.collectAsState()

    StablePositionContent(
        sc = sc,
        lightningSats = lightningSats,
        btcPrice = btcPrice,
        hasBackingSats = hasAuthoritativeBacking,
        collateralStatus = rememberCollateralStatus(appState),
        channelSides = rememberStableSides(appState),
    )
}

@Composable
internal fun StablePositionContent(
    sc: StableChannel,
    lightningSats: Long,
    btcPrice: Double,
    hasBackingSats: Boolean = true,
    collateralStatus: LspCollateralStatus? = null,
    channelSides: ChannelSides? = null,
) {
    val allocation =
        ChannelAllocation.forChannel(
            stableUSD = sc.expectedUSD.amount,
            lightningBalanceSats = lightningSats,
            btcPrice = btcPrice,
            backingSats = sc.backingSats,
            hasBackingSats = hasBackingSats,
        )

    Column(modifier = Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(16.dp)) {
        CoverageSection(
            coverage = CollateralCoverage.of(collateralStatus, sc.expectedUSD.amount),
            channelSides = channelSides,
            price = LspCollateralPolicy.spotOrBookedPrice(btcPrice, sc.latestPrice),
        )
        Spacer(Modifier.height(24.dp))
        PositionSection(sc, allocation, StabilityService.pegStatus(sc, btcPrice))
    }
}

@Composable
private fun CoverageSection(
    coverage: CollateralCoverage,
    channelSides: ChannelSides?,
    price: Double,
) {
    val secondary = MaterialTheme.colorScheme.onSurfaceVariant
    SectionTitle(stringResource(R.string.section_provider_coverage))
    SectionCard(contentPadding = PositionCardPadding) {
        Column(
            modifier = Modifier.fillMaxWidth().padding(vertical = 8.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            CollateralRing(status = coverage.status, size = 96.dp, animatesIn = true)
            Column(
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.spacedBy(4.dp),
            ) {
                Text(
                    stringResource(coverage.headlineRes),
                    style = MaterialTheme.typography.bodyMedium,
                    fontWeight = if (coverage.status == null) null else FontWeight.Medium,
                    color =
                        if (coverage.status == null) secondary
                        else MaterialTheme.colorScheme.onSurface,
                )
                coverage.status?.let {
                    Text(
                        it.coverageText(LocalContext.current),
                        style = MaterialTheme.typography.bodySmall,
                        color = secondary,
                        textAlign = TextAlign.Center,
                    )
                }
            }
            channelSides?.userShare?.let {
                ChannelLiquidityBar(channelSides, it, price, Modifier.padding(top = 4.dp))
            }
        }
    }
    Text(
        stringResource(coverage.footerRes),
        style = MaterialTheme.typography.bodySmall,
        color = secondary,
        modifier = Modifier.padding(horizontal = 16.dp, vertical = 8.dp),
    )
}

@Composable
private fun PositionSection(
    sc: StableChannel,
    allocation: ChannelAllocation,
    peg: StabilityService.StabilityCheckResult?,
) {
    val secondary = MaterialTheme.colorScheme.onSurfaceVariant
    SectionTitle(stringResource(R.string.section_position))
    SectionCard(contentPadding = PositionCardPadding) {
        PositionRow(stringResource(R.string.label_stabilized)) {
            Text(sc.expectedUSD.formatted, fontWeight = FontWeight.Medium)
            if (allocation.stableSats > 0) {
                Text(
                    "\u00B7 ${Bitcoin(allocation.stableSats).formatted}",
                    style = MaterialTheme.typography.bodySmall,
                    color = secondary,
                )
            }
        }
        PositionRow(stringResource(R.string.label_native_btc)) {
            Text(Bitcoin(allocation.nativeSats).formatted, color = secondary)
        }
        if (peg != null) {
            PositionRow(stringResource(R.string.label_peg_status)) {
                Box(Modifier.size(8.dp).background(pegColor(peg.action), CircleShape))
                Text(
                    peg.pegText(stringResource(peg.action.pegLabelRes)),
                    fontWeight = FontWeight.Medium,
                )
            }
        }
        if (sc.counterparty.isNotEmpty()) {
            CopyableIdRow(stringResource(R.string.label_counterparty), sc.counterparty)
        }
    }
}

@Composable
private fun pegColor(action: StabilityAction): Color =
    when (action) {
        StabilityAction.STABLE -> Color(0xFF34C759)
        StabilityAction.PAY -> Color(0xFFFF9500)
        StabilityAction.CHECK_ONLY -> MaterialTheme.colorScheme.onSurfaceVariant
        StabilityAction.HIGH_RISK_NO_ACTION -> Color(0xFFFF3B30)
    }

@Composable
private fun SectionTitle(text: String) {
    Text(
        text,
        style = MaterialTheme.typography.labelLarge,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier.padding(start = 16.dp, bottom = 8.dp),
    )
}

@Composable
private fun PositionRow(label: String, value: @Composable RowScope.() -> Unit) {
    Row(
        modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(label)
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            content = value,
        )
    }
}

/** A label with a shortened id. Only the id and its copy icon copy it. */
@Composable
private fun CopyableIdRow(label: String, value: String) {
    val clipboard = LocalClipboardManager.current
    val haptics = LocalHapticFeedback.current
    var copied by remember { mutableStateOf(false) }
    LaunchedEffect(copied) {
        if (copied) {
            delay(2_000)
            copied = false
        }
    }
    val secondary = MaterialTheme.colorScheme.onSurfaceVariant

    PositionRow(label) {
        Row(
            modifier =
                Modifier.heightIn(min = 48.dp).clickable(
                    onClickLabel = stringResource(R.string.button_copy)
                ) {
                    clipboard.setText(AnnotatedString(value))
                    haptics.performHapticFeedback(HapticFeedbackType.LongPress)
                    copied = true
                },
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            if (!copied) {
                Text(
                    value.abbreviatedID(),
                    style = MaterialTheme.typography.bodySmall,
                    fontFamily = FontFamily.Monospace,
                    color = secondary,
                )
            }
            Icon(
                if (copied) Icons.Default.Check else Icons.Default.ContentCopy,
                contentDescription = null,
                tint = secondary,
                modifier = Modifier.size(14.dp),
            )
            if (copied) {
                Text(
                    stringResource(R.string.button_copied),
                    style = MaterialTheme.typography.bodySmall,
                    color = secondary,
                )
            }
        }
    }
}
