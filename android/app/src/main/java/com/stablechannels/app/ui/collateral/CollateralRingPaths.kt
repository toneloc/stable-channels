package com.stablechannels.app.ui.collateral

import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Rect
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Path
import kotlin.math.PI
import kotlin.math.cos
import kotlin.math.hypot
import kotlin.math.sin

private const val PETAL_COUNT = 8

private fun point(center: Offset, radius: Float, angle: Double) =
    Offset(center.x + radius * cos(angle).toFloat(), center.y + radius * sin(angle).toFloat())

private fun degrees(radians: Double) = (radians * 180 / PI).toFloat()

private fun Path.lineTo(point: Offset) = lineTo(point.x, point.y)

private fun Path.quadTo(control: Offset, end: Offset) =
    quadraticTo(control.x, control.y, end.x, end.y)

internal fun radialPetalsPath(size: Size, innerFraction: Float): Path {
    val path = Path()
    val side = minOf(size.width, size.height)
    if (side <= 0f) return path

    val center = Offset(size.width / 2, size.height / 2)
    val outerR = side / 2
    val innerR = outerR * innerFraction
    val step = 2 * PI / PETAL_COUNT
    val outerHalf = step * 0.39
    val innerHalf = outerHalf * 0.52
    val shoulderR = outerR * 0.12f
    val shoulderAngle = minOf(outerHalf * 0.35, (shoulderR / maxOf(outerR, 1f)).toDouble())
    val innerTipDrop = maxOf(outerR * 0.08f, (outerR - innerR) * 0.18f)

    for (index in 0 until PETAL_COUNT) {
        // The first petal starts just past 12 o'clock so 50% splits on the vertical axis.
        val mid = -PI / 2 + (index + 0.5) * step
        val start = mid - outerHalf
        val end = mid + outerHalf
        val innerStart = point(center, innerR + innerTipDrop, mid - innerHalf)

        path.moveTo(innerStart.x, innerStart.y)
        path.lineTo(point(center, outerR - shoulderR, start))
        path.quadTo(point(center, outerR, start), point(center, outerR, start + shoulderAngle))
        path.arcTo(
            rect = Rect(center, outerR),
            startAngleDegrees = degrees(start + shoulderAngle),
            sweepAngleDegrees = degrees(end - start - 2 * shoulderAngle),
            forceMoveTo = false,
        )
        path.quadTo(point(center, outerR, end), point(center, outerR - shoulderR, end))
        path.lineTo(point(center, innerR + innerTipDrop, mid + innerHalf))
        path.quadTo(point(center, innerR * 0.86f, mid), innerStart)
        path.close()
    }
    return path
}

/** The part of the ring from 12 o'clock clockwise that [progress] in `[0, 1]` reveals. */
internal fun clockwiseSectorPath(size: Size, progress: Float): Path {
    val clamped = progress.coerceIn(0f, 1f)
    val path = Path()
    if (clamped <= 0f) return path
    if (clamped >= 1f) {
        path.addRect(Rect(Offset.Zero, size))
        return path
    }
    val center = Offset(size.width / 2, size.height / 2)
    path.moveTo(center.x, center.y)
    path.arcTo(
        rect = Rect(center, hypot(size.width, size.height)),
        startAngleDegrees = -90f,
        sweepAngleDegrees = 360f * clamped,
        forceMoveTo = false,
    )
    path.close()
    return path
}
