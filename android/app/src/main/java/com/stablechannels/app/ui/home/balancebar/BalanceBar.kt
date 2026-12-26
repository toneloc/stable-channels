package com.stablechannels.app.ui.home.balancebar

import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.unit.dp
import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.models.USD
import com.stablechannels.app.services.StabilizationPolicy
import com.stablechannels.app.ui.components.rememberReduceMotion
import kotlin.math.abs
import kotlin.math.roundToInt

object BalanceBarDefaults {
    val THUMB_DIAMETER = 22.dp

    fun isChannelEmpty(totalSats: Long, stableUSD: Double): Boolean =
        totalSats <= 0L && stableUSD <= 0.0
}

@Composable
fun BalanceBar(
    stableUSD: Double,
    nativeSats: Long,
    totalSats: Long,
    btcPrice: Double,
    maxSellUSD: Double = 0.0,
    sellLimitNote: String = StabilizationPolicy.RESERVE_NOTE,
    isTrading: Boolean = false,
    isOnline: Boolean = true,
    showBtcFormat: Boolean = false,
    modifier: Modifier = Modifier,
    stableSats: Long,
    hasBackingSats: Boolean = true,
    labelsBadge: @Composable () -> Unit = {},
    onDragStarted: (() -> Unit)? = null,
    onTradeRequest: ((TradeRequest) -> Unit)? = null,
    onEmptyInteraction: (() -> Unit)? = null,
) {
    val nativeUSD = USD.fromBitcoin(Bitcoin(nativeSats), btcPrice).amount
    val totalUSD = stableUSD + nativeUSD
    val isEmpty = BalanceBarDefaults.isChannelEmpty(totalSats = totalSats, stableUSD = stableUSD)

    val isPriceReady = btcPrice > 0.0
    // Without a quote the USD value of native BTC is unknown. Use the recorded sat split
    // for display only. Older launch caches can lack the backing amount altogether.
    val splitUnknown = !isPriceReady && !isEmpty && (!hasBackingSats || totalSats <= 0L)
    val canonicalFraction =
        when {
            isEmpty || splitUnknown -> 0.5f
            !isPriceReady -> stableSats.coerceIn(0L, totalSats).toFloat() / totalSats
            totalUSD > 0.0 -> (stableUSD / totalUSD).coerceIn(0.0, 1.0).toFloat()
            else -> 0.5f
        }

    val interactive =
        isOnline &&
            ((isEmpty && onEmptyInteraction != null) ||
                (!isEmpty && isPriceReady && onTradeRequest != null))
    val barHeight = 20.dp
    val thumbDiameter = BalanceBarDefaults.THUMB_DIAMETER

    var barWidthPx by remember { mutableFloatStateOf(0f) }
    val density = LocalDensity.current
    val view = LocalView.current
    val haptics = remember(view) { DefaultBalanceBarHaptics(view) }

    val state =
        rememberBalanceBarState(
            totalUSD = totalUSD,
            stableUSD = stableUSD,
            maxSellUSD = maxSellUSD,
            isEmpty = isEmpty,
            density = density.density,
            haptics = haptics,
            onDragStarted = onDragStarted,
            onTradeRequest = onTradeRequest,
            onEmptyInteraction = onEmptyInteraction,
        )

    val animator = rememberBalanceBarAnimationCoordinator()

    val reduceMotion = rememberReduceMotion()

    var wasEmpty by remember { mutableStateOf(isEmpty) }
    LaunchedEffect(isEmpty) {
        if (wasEmpty && !isEmpty) {
            if (state.isDragging) {
                state.onDragCancel(rebase = reduceMotion)
            }
            if (!reduceMotion) {
                animator.triggerAwakening(canonicalFraction)
            }
        }
        wasEmpty = isEmpty
    }

    var wasTrading by remember { mutableStateOf(false) }
    LaunchedEffect(isTrading) {
        if (wasTrading && !isTrading) {
            state.triggerSnapBack(state.dragOffsetPx)
        }
        wasTrading = isTrading
    }

    LaunchedEffect(canonicalFraction) {
        if (!isTrading && !state.isDragging && state.dragOffsetPx != 0f) {
            state.triggerSnapBack(state.dragOffsetPx)
        }
    }

    LaunchedEffect(interactive) {
        if (!interactive && state.isDragging) {
            state.onDragCancel(rebase = reduceMotion)
        }
    }

    val currentFraction =
        when {
            animator.isAwakening && animator.settleFraction != null -> animator.settleFraction!!
            state.dragStartBaseFraction != null -> state.dragStartBaseFraction!!
            isEmpty -> 0.5f
            else -> canonicalFraction
        }

    val thumbDiameterPx = with(density) { thumbDiameter.toPx() }
    val thumbRadiusPx = thumbDiameterPx / 2f
    SideEffect { state.updateLayout(barWidthPx, thumbDiameterPx) }

    val baseXPx =
        BalanceBarTradeCalculator.calculateThumbPosition(
            fraction = currentFraction,
            barWidth = barWidthPx,
            thumbDiameter = thumbDiameterPx,
        )

    val minThumbX = thumbRadiusPx
    val maxThumbX = (barWidthPx - thumbRadiusPx).coerceAtLeast(thumbRadiusPx)
    val thumbXPx = (baseXPx + state.currentOffsetPx).coerceIn(minThumbX, maxThumbX)

    val usableWidthPx = (barWidthPx - thumbDiameterPx).coerceAtLeast(0f)
    val activeFraction =
        if (usableWidthPx > 0f) ((thumbXPx - thumbRadiusPx) / usableWidthPx).coerceIn(0f, 1f)
        else currentFraction
    val usdPct = (activeFraction * 100).roundToInt()
    val btcPct = 100 - usdPct

    val stableColor = Color(0xFF10B981)
    val nativeColor = Color(0xFFF59E0B)

    val pulseScale =
        rememberThumbPulse(isActive = interactive && !isEmpty && isOnline && !reduceMotion)

    val currentIsOnline by rememberUpdatedState(isOnline)
    val currentInteractive by rememberUpdatedState(interactive)
    var hasHaptickedOfflineDrag by remember { mutableStateOf(false) }

    Column(modifier = modifier.fillMaxWidth()) {
        // Only the bar dims offline: a dimmed layer clips to its bounds, and the labels' badge sits
        // outside them.
        Column(modifier = Modifier.graphicsLayer { alpha = if (isOnline) 1f else 0.85f }) {
            if (interactive || !isOnline) {
                val showConversion =
                    state.isDragging ||
                        abs(state.currentOffsetPx) > 0.5f ||
                        animator.isAwakening ||
                        state.showDepositPrompt
                BalanceBarHeader(
                    usdPct = usdPct,
                    btcPct = btcPct,
                    atSellLimit = state.atSellLimit,
                    maxSellUSD = maxSellUSD,
                    sellLimitNote = sellLimitNote,
                    showConversion = showConversion,
                    showDepositPrompt = state.showDepositPrompt,
                    stableColor = stableColor,
                    nativeColor = nativeColor,
                    isOnline = isOnline,
                    onEmptyInteraction = onEmptyInteraction,
                )
                Spacer(Modifier.height(4.dp))
            }

            Box(
                modifier =
                    Modifier.fillMaxWidth()
                        .height(if (interactive || !isOnline) thumbDiameter else barHeight)
                        .onSizeChanged {
                            barWidthPx = it.width.toFloat()
                            state.updateLayout(it.width.toFloat(), thumbDiameterPx)
                        }
                        .pointerInput(Unit) {
                            detectTapGestures(
                                onTap = { offset ->
                                    if (!currentIsOnline) {
                                        haptics.impact()
                                    } else if (currentInteractive && !animator.isAwakening) {
                                        state.onTap(offset)
                                    }
                                }
                            )
                        }
                        .pointerInput(Unit) {
                            detectDragGestures(
                                onDragStart = { offset ->
                                    if (!currentIsOnline) {
                                        if (!hasHaptickedOfflineDrag) {
                                            haptics.impact()
                                            hasHaptickedOfflineDrag = true
                                        }
                                    } else if (currentInteractive && !animator.isAwakening) {
                                        state.onDragStart(offset)
                                    }
                                },
                                onDrag = { change, dragAmount ->
                                    if (!currentIsOnline) {
                                        change.consume()
                                    } else if (currentInteractive && !animator.isAwakening) {
                                        change.consume()
                                        state.onDrag(dragAmount.x)
                                    }
                                },
                                onDragEnd = {
                                    hasHaptickedOfflineDrag = false
                                    if (currentIsOnline && currentInteractive) {
                                        state.onDragEnd()
                                    } else {
                                        state.onDragCancel(rebase = reduceMotion)
                                    }
                                },
                                onDragCancel = {
                                    hasHaptickedOfflineDrag = false
                                    state.onDragCancel(rebase = reduceMotion)
                                },
                            )
                        },
                contentAlignment = Alignment.CenterStart,
            ) {
                BalanceBarAwakeningBloom(
                    barWidthPx = barWidthPx,
                    floodScale = animator.radialFloodScale,
                    floodAlpha = animator.radialFloodAlpha,
                    nativeColor = nativeColor,
                    modifier = Modifier.align(Alignment.Center),
                )

                BalanceBarTrack(
                    fraction = activeFraction.takeUnless { splitUnknown },
                    thumbXPx = thumbXPx,
                    barWidthPx = barWidthPx,
                    barHeight = barHeight,
                    isEmpty = isEmpty,
                    isAwakening = animator.isAwakening,
                    stableColor = stableColor,
                    nativeColor = nativeColor,
                )

                if (!splitUnknown && (interactive || !isOnline) && barWidthPx > 0) {
                    val thumbOffsetDp = with(density) { thumbXPx.toDp() } - thumbDiameter / 2
                    val currentScale =
                        when {
                            animator.isAwakening -> animator.thumbAwakenScale
                            state.isDragging -> 1.15f
                            isEmpty || !isOnline -> 1.0f
                            else -> pulseScale
                        }
                    BalanceBarThumb(
                        thumbOffsetDp = thumbOffsetDp,
                        thumbDiameter = thumbDiameter,
                        scale = currentScale,
                    )
                }
            }
        }

        Spacer(Modifier.height(6.dp))
        BalanceBarLabels(
            stableUSD = stableUSD,
            nativeSats = nativeSats,
            nativeUSD = nativeUSD,
            btcPrice = btcPrice,
            showBtcFormat = showBtcFormat,
            isEmpty = isEmpty,
            stableColor = stableColor,
            nativeColor = nativeColor,
            stableSats = stableSats.takeUnless { splitUnknown },
            leadingBadge = labelsBadge,
        )
    }
}
