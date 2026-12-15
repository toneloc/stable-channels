package com.stablechannels.app.ui.home

import kotlin.math.roundToInt

/** Choose the nearest evenly spaced chart sample. Midpoint ties select the later sample. */
internal fun nearestPriceChartSample(x: Float, width: Float, sampleCount: Int): Int? {
    if (sampleCount <= 0 || !x.isFinite() || !width.isFinite() || width <= 0f) return null
    val clampedX = x.toDouble().coerceIn(0.0, width.toDouble())
    return (clampedX * (sampleCount - 1) / width).roundToInt()
}
