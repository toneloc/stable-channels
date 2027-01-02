package com.stablechannels.app.ui.history

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ArrowCircleDown
import androidx.compose.material.icons.filled.ArrowCircleUp
import androidx.compose.material.icons.filled.TrendingDown
import androidx.compose.material.icons.filled.TrendingUp
import androidx.compose.material3.*
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import com.stablechannels.app.domain.history.actionLabel
import com.stablechannels.app.domain.history.directionLabel
import com.stablechannels.app.domain.history.displayUsd
import com.stablechannels.app.domain.history.historyStatus
import com.stablechannels.app.domain.history.typeLabel
import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.models.PaymentRecord
import com.stablechannels.app.models.TradeRecord
import com.stablechannels.app.util.relativeString
import com.stablechannels.app.util.usdFormatted

@Composable
internal fun TradeRow(trade: TradeRecord, onClick: () -> Unit) {
    val isBuy = trade.action == "buy"
    val icon = if (isBuy) Icons.Default.TrendingUp else Icons.Default.TrendingDown
    val iconColor = if (isBuy) Color(0xFFF59E0B) else Color(0xFF8B5CF6)

    Row(
        modifier =
            Modifier.fillMaxWidth()
                .clickable(onClick = onClick)
                .padding(vertical = 12.dp, horizontal = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        // Icon with colored background
        Surface(
            shape = RoundedCornerShape(10.dp),
            color = iconColor.copy(alpha = 0.12f),
            modifier = Modifier.size(40.dp),
        ) {
            Box(contentAlignment = Alignment.Center, modifier = Modifier.fillMaxSize()) {
                Icon(
                    icon,
                    contentDescription = null,
                    tint = iconColor,
                    modifier = Modifier.size(22.dp),
                )
            }
        }

        Spacer(Modifier.width(12.dp))

        // Title + time
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text = trade.actionLabel,
                style = MaterialTheme.typography.bodyLarge,
                fontWeight = FontWeight.Medium,
            )
            Text(
                text = trade.date.relativeString(),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }

        // Amount + status
        Column(horizontalAlignment = Alignment.End) {
            Text(
                text = trade.amountUSD.usdFormatted(),
                style = MaterialTheme.typography.bodyLarge,
                fontWeight = FontWeight.Medium,
            )
            StatusBadge(trade.historyStatus)
        }
    }
}

@Composable
internal fun PaymentRow(payment: PaymentRecord, currentPrice: Double, onClick: () -> Unit) {
    val isIncoming = payment.isIncoming
    val icon = if (isIncoming) Icons.Default.ArrowCircleDown else Icons.Default.ArrowCircleUp
    val iconColor = if (isIncoming) Color(0xFF10B981) else Color(0xFF3B82F6)

    Row(
        modifier =
            Modifier.fillMaxWidth()
                .clickable(onClick = onClick)
                .padding(vertical = 12.dp, horizontal = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        // Icon with colored background
        Surface(
            shape = RoundedCornerShape(10.dp),
            color = iconColor.copy(alpha = 0.12f),
            modifier = Modifier.size(40.dp),
        ) {
            Box(contentAlignment = Alignment.Center, modifier = Modifier.fillMaxSize()) {
                Icon(
                    icon,
                    contentDescription = null,
                    tint = iconColor,
                    modifier = Modifier.size(22.dp),
                )
            }
        }

        Spacer(Modifier.width(12.dp))

        // Title + type + time
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text = payment.directionLabel,
                style = MaterialTheme.typography.bodyLarge,
                fontWeight = FontWeight.Medium,
            )
            Text(
                text = "${payment.typeLabel} · ${payment.date.relativeString()}",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }

        // Amount + status
        Column(horizontalAlignment = Alignment.End) {
            val amountText =
                payment.displayUsd(currentPrice)?.usdFormatted()
                    ?: Bitcoin(payment.amountSats).formatted
            Text(
                text = (if (isIncoming) "+" else "-") + amountText,
                style = MaterialTheme.typography.bodyLarge,
                fontWeight = FontWeight.Medium,
                color = if (isIncoming) Color(0xFF10B981) else MaterialTheme.colorScheme.onSurface,
            )
            StatusBadge(payment.shownStatus())
        }
    }
}
