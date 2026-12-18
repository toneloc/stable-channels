package com.stablechannels.app.ui.transfer

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.animation.expandVertically
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.shrinkVertically
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.ExpandMore
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.rotate
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import com.stablechannels.app.services.SwapRail

/**
 * "Receive with" dropdown for wallets without a channel. Collapsed it shows the current choice (BTC
 * · Lightning by default). Open, it lists every *other* option: Bitcoin, then a group per
 * stablecoin whose networks expand underneath. Each option shows its range and is disabled while
 * [usd] is outside it (so all are disabled at $0). Picking an option collapses everything.
 */
@Composable
fun ReceiveAssetSelector(
    selected: ReceiveAsset,
    rails: List<SwapRail>,
    usd: Double,
    btcPrice: Double,
    onSelect: (ReceiveAsset) -> Unit,
    initiallyExpanded: Boolean = false,
) {
    var expanded by remember { mutableStateOf(initiallyExpanded) }
    val chevron by
        animateFloatAsState(if (expanded) 180f else 0f, tween(DROPDOWN_MS), label = "chevron")
    val focusManager = LocalFocusManager.current
    val keyboard = LocalSoftwareKeyboardController.current
    // Tapping the dropdown moves focus off the amount, so the keyboard gets out of the way.
    val dismissKeyboard: () -> Unit = {
        focusManager.clearFocus()
        keyboard?.hide()
    }
    val pick: (ReceiveAsset) -> Unit = {
        dismissKeyboard()
        onSelect(it)
        expanded = false
    }
    // The current choice is in the header; the list only offers the others.
    val otherRails = rails.filter { ReceiveAsset.Stablecoin(it) != selected }

    Surface(
        color = MaterialTheme.colorScheme.surfaceVariant,
        shape = RoundedCornerShape(12.dp),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column {
            Row(
                modifier =
                    Modifier.fillMaxWidth()
                        .clickable {
                            dismissKeyboard()
                            expanded = !expanded
                        }
                        .padding(horizontal = 14.dp, vertical = 12.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                AssetLogo(selected, size = headerLogoSize(selected))
                Spacer(Modifier.width(12.dp))
                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        assetTitle(selected),
                        style = MaterialTheme.typography.bodyLarge,
                        fontWeight = FontWeight.SemiBold,
                    )
                    Text(
                        assetNetwork(selected),
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                Icon(
                    Icons.Rounded.ExpandMore,
                    contentDescription = if (expanded) "Hide options" else "Show options",
                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.rotate(chevron),
                )
            }

            AnimatedVisibility(visible = expanded, enter = dropdownEnter, exit = dropdownExit) {
                Column {
                    if (selected != ReceiveAsset.Lightning) {
                        HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                        OptionRow(
                            asset = ReceiveAsset.Lightning,
                            title = "BTC",
                            subtitle = "Lightning",
                            usd = usd,
                            btcPrice = btcPrice,
                            indent = false,
                            onClick = { pick(ReceiveAsset.Lightning) },
                        )
                    }
                    otherRails
                        .groupBy { it.coin }
                        .forEach { (coin, coinRails) ->
                            HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                            CoinGroup(
                                coin = coin,
                                rails = coinRails,
                                usd = usd,
                                btcPrice = btcPrice,
                                onToggle = dismissKeyboard,
                                onSelect = pick,
                            )
                        }
                }
            }
        }
    }
}

/**
 * One short, eased motion for the list and the chevron: the content below (Generate Invoice) moves
 * with the list in a single step instead of trailing behind a spring.
 */
private const val DROPDOWN_MS = 160
private val dropdownEnter =
    expandVertically(tween(DROPDOWN_MS, easing = FastOutSlowInEasing)) + fadeIn(tween(DROPDOWN_MS))
private val dropdownExit =
    shrinkVertically(tween(DROPDOWN_MS, easing = FastOutSlowInEasing)) + fadeOut(tween(DROPDOWN_MS))

/**
 * Logo sizes in dp. The artwork differs in how much of its frame it fills: USDT's mark spans the
 * full width but not the height, and USDC's network art draws its circle smaller inside the frame,
 * so USDC network logos get the most room to read at the same visual size.
 */
private fun headerLogoSize(asset: ReceiveAsset): Int =
    when ((asset as? ReceiveAsset.Stablecoin)?.rail?.coin) {
        null -> 44
        "USDC" -> 56
        else -> 52
    }

private fun optionLogoSize(asset: ReceiveAsset): Int =
    when ((asset as? ReceiveAsset.Stablecoin)?.rail?.coin) {
        null -> 40
        "USDC" -> 52
        else -> 46
    }

internal fun assetTitle(asset: ReceiveAsset): String =
    when (asset) {
        ReceiveAsset.Lightning -> "BTC"
        is ReceiveAsset.Stablecoin -> asset.rail.coin
    }

internal fun assetNetwork(asset: ReceiveAsset): String =
    when (asset) {
        ReceiveAsset.Lightning -> "Lightning"
        is ReceiveAsset.Stablecoin -> shortNetwork(asset.rail.network)
    }

/** Short network name for the dropdown: "Tron", "Eth", "Sol" (no token-standard brackets). */
internal fun shortNetwork(network: String): String =
    when (network) {
        "Ethereum" -> "Eth"
        "Solana" -> "Sol"
        else -> network
    }

/** A stablecoin header that expands to its networks. */
@Composable
private fun CoinGroup(
    coin: String,
    rails: List<SwapRail>,
    usd: Double,
    btcPrice: Double,
    onToggle: () -> Unit,
    onSelect: (ReceiveAsset) -> Unit,
) {
    var open by remember { mutableStateOf(false) }
    val chevron by
        animateFloatAsState(if (open) 180f else 0f, tween(DROPDOWN_MS), label = "group-chevron")
    Row(
        modifier =
            Modifier.fillMaxWidth()
                .clickable {
                    onToggle()
                    open = !open
                }
                .padding(horizontal = 14.dp, vertical = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        CoinBadge(coin, size = if (coin == "USDC") 48 else 52)
        Spacer(Modifier.width(12.dp))
        Column(modifier = Modifier.weight(1f)) {
            Text(coin, style = MaterialTheme.typography.bodyLarge, fontWeight = FontWeight.SemiBold)
            Text(
                if (rails.size == 1) "1 network" else "${rails.size} networks",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        Icon(
            Icons.Rounded.ExpandMore,
            contentDescription = if (open) "Hide $coin networks" else "Show $coin networks",
            tint = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.rotate(chevron),
        )
    }
    AnimatedVisibility(visible = open, enter = dropdownEnter, exit = dropdownExit) {
        Column {
            rails.forEach { rail ->
                val asset = ReceiveAsset.Stablecoin(rail)
                OptionRow(
                    asset = asset,
                    title = "${rail.coin} ${shortNetwork(rail.network)}",
                    subtitle = null,
                    usd = usd,
                    btcPrice = btcPrice,
                    indent = true,
                    onClick = { onSelect(asset) },
                )
            }
        }
    }
}

@Composable
private fun OptionRow(
    asset: ReceiveAsset,
    title: String,
    subtitle: String?,
    usd: Double,
    btcPrice: Double,
    indent: Boolean,
    onClick: () -> Unit,
) {
    val range = rangeFor(asset, btcPrice)
    val enabled = range?.contains(usd) == true
    Row(
        modifier =
            Modifier.fillMaxWidth()
                .clickable(enabled = enabled, onClick = onClick)
                .alpha(if (enabled) 1f else 0.45f)
                .padding(
                    start = if (indent) 30.dp else 14.dp,
                    end = 14.dp,
                    top = 10.dp,
                    bottom = 10.dp,
                ),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        AssetLogo(asset, size = optionLogoSize(asset))
        Spacer(Modifier.width(12.dp))
        Column(modifier = Modifier.weight(1f)) {
            Text(
                if (subtitle != null) "$title · $subtitle" else title,
                style = MaterialTheme.typography.bodyMedium,
                fontWeight = FontWeight.Medium,
            )
            Text(
                when {
                    range == null -> "Range unavailable"
                    enabled || usd <= 0 -> range.label()
                    else -> "${range.label()} · outside range"
                },
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

// ─── Previews ────────────────────────────────────────────────────────────────

@StablecoinPreviews
@Composable
private fun SelectorCollapsedPreview() {
    StablecoinPreviewSurface {
        Column(Modifier.padding(vertical = 16.dp)) {
            ReceiveAssetSelector(
                selected = ReceiveAsset.Lightning,
                rails = StablecoinSamples.rails,
                usd = 0.0,
                btcPrice = 83_000.0,
                onSelect = {},
            )
        }
    }
}

@StablecoinPreviews
@Composable
private fun SelectorExpandedPreview() {
    StablecoinPreviewSurface {
        Column(Modifier.padding(vertical = 16.dp)) {
            ReceiveAssetSelector(
                selected = ReceiveAsset.Stablecoin(StablecoinSamples.rails[0]),
                rails = StablecoinSamples.rails,
                usd = 12.0,
                btcPrice = 83_000.0,
                onSelect = {},
                initiallyExpanded = true,
            )
        }
    }
}
