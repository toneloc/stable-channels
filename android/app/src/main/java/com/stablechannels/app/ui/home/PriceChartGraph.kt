package com.stablechannels.app.ui.home

import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.drawWithCache
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.PathEffect
import androidx.compose.ui.graphics.drawscope.Fill
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.changedToUpIgnoreConsumed
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.stablechannels.app.models.PriceRecord

@Composable
fun PriceChartGraph(
    priceHistory: List<PriceRecord>,
    chartPeriod: ChartPeriod,
    currentPrice: Double,
    selectedPoint: PriceRecord?,
    onPointSelected: (PriceRecord?) -> Unit,
    modifier: Modifier = Modifier,
) {
    val haptic = LocalHapticFeedback.current

    if (priceHistory.size < 2) {
        PriceChartLoadingView(modifier = modifier)
        return
    }

    val (minPrice, maxPrice) =
        remember(priceHistory) { PriceChartAlgorithms.minMaxPrices(priceHistory) }
    val priceRange = maxPrice - minPrice
    val isUp = PriceChartAlgorithms.isTrendUp(priceHistory, selectedPoint?.price, currentPrice)
    val lineColor = if (isUp) Color(0xFF10B981) else Color(0xFFEF4444)

    val selectedIndex = selectedPoint?.let { sp ->
        PriceChartAlgorithms.findPlottedIndex(priceHistory, sp)
    }
    val currentSelectedIndex = rememberUpdatedState(selectedIndex)
    val currentLineColor = rememberUpdatedState(lineColor)
    val areaBrush =
        remember(lineColor) {
            Brush.verticalGradient(
                colors = listOf(lineColor.copy(alpha = 0.15f), lineColor.copy(alpha = 0.02f))
            )
        }
    val currentAreaBrush = rememberUpdatedState(areaBrush)

    // Chart with Y-axis labels
    Row(modifier = modifier.fillMaxWidth()) {
        Spacer(
            modifier =
                Modifier.weight(1f)
                    .height(160.dp)
                    .pointerInput(priceHistory) {
                        awaitEachGesture {
                            val down = awaitFirstDown(requireUnconsumed = false)
                            val w = size.width.toFloat()
                            var lastIndex =
                                ((down.position.x / w) * (priceHistory.size - 1))
                                    .toInt()
                                    .coerceIn(0, priceHistory.size - 1)
                            onPointSelected(priceHistory[lastIndex])

                            val pointerId = down.id
                            try {
                                while (true) {
                                    val event = awaitPointerEvent()
                                    val change =
                                        event.changes.firstOrNull { it.id == pointerId } ?: break
                                    if (change.changedToUpIgnoreConsumed()) break

                                    val x = change.position.x
                                    val index =
                                        ((x / w) * (priceHistory.size - 1))
                                            .toInt()
                                            .coerceIn(0, priceHistory.size - 1)
                                    if (lastIndex != index) {
                                        lastIndex = index
                                        onPointSelected(priceHistory[index])
                                        haptic.performHapticFeedback(
                                            HapticFeedbackType.TextHandleMove
                                        )
                                    }
                                    change.consume()
                                }
                            } finally {
                                onPointSelected(null)
                            }
                        }
                    }
                    .drawWithCache {
                        val w = size.width
                        val h = size.height
                        if (priceRange < 0.01) {
                            onDrawBehind {
                                drawLine(
                                    color = currentLineColor.value,
                                    start = Offset(0f, h / 2),
                                    end = Offset(w, h / 2),
                                    strokeWidth = 2f,
                                )
                            }
                        } else {
                            // Project points and build spline/area paths once per data or size
                            // change; scrub ticks reuse them.
                            val points = priceHistory.mapIndexed { i, record ->
                                val px = (i.toFloat() / (priceHistory.size - 1)) * w
                                val py = h - ((record.price - minPrice) / priceRange).toFloat() * h
                                Offset(px, py)
                            }
                            val linePath = PriceChartAlgorithms.buildSplinePath(points)
                            val areaPath = PriceChartAlgorithms.buildAreaPath(linePath, w, h)
                            val gridDash = PathEffect.dashPathEffect(floatArrayOf(8f, 8f))
                            val selectionDash = PathEffect.dashPathEffect(floatArrayOf(8f, 6f))
                            val gridColor = Color.Gray.copy(alpha = 0.15f)
                            val ruleColor = Color.Gray.copy(alpha = 0.5f)

                            onDrawBehind {
                                for (i in 1..3) {
                                    val gy = h * i / 4
                                    drawLine(
                                        color = gridColor,
                                        start = Offset(0f, gy),
                                        end = Offset(w, gy),
                                        strokeWidth = 0.5f,
                                        pathEffect = gridDash,
                                    )
                                }

                                drawPath(
                                    path = areaPath,
                                    brush = currentAreaBrush.value,
                                    style = Fill,
                                )

                                val activeColor = currentLineColor.value
                                val activeIndex = currentSelectedIndex.value
                                drawPath(
                                    path = linePath,
                                    color = activeColor,
                                    style = Stroke(width = if (activeIndex != null) 1.5f else 2f),
                                )

                                if (activeIndex != null) {
                                    val sx = (activeIndex.toFloat() / (priceHistory.size - 1)) * w
                                    val record = priceHistory[activeIndex]
                                    val sy =
                                        h - ((record.price - minPrice) / priceRange).toFloat() * h
                                    drawLine(
                                        color = ruleColor,
                                        start = Offset(sx, 0f),
                                        end = Offset(sx, h),
                                        strokeWidth = 1f,
                                        pathEffect = selectionDash,
                                    )
                                    drawCircle(activeColor, 5f, Offset(sx, sy))
                                    drawCircle(Color.White, 3f, Offset(sx, sy))
                                }
                            }
                        }
                    }
        )

        // Y-axis labels
        Column(
            modifier = Modifier.height(160.dp).padding(start = 4.dp),
            verticalArrangement = Arrangement.SpaceBetween,
            horizontalAlignment = Alignment.End,
        ) {
            for (i in 4 downTo 0) {
                val price = minPrice + (priceRange * i / 4)
                Text(
                    PriceChartAlgorithms.formatYAxis(price),
                    fontSize = 9.sp,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
    }

    Spacer(Modifier.height(4.dp))

    // X-axis time labels
    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.SpaceBetween,
    ) {
        val step = maxOf(priceHistory.size / 4, 1)
        for (i in listOf(0, step, step * 2, step * 3, priceHistory.size - 1).distinct()) {
            if (i < priceHistory.size) {
                Text(
                    PriceChartDateLabels.axis(priceHistory[i], chartPeriod),
                    fontSize = 9.sp,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
    }
}
