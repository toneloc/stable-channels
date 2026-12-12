package com.stablechannels.app.ui.onboarding

import androidx.compose.animation.core.EaseInOut
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ChevronRight
import androidx.compose.material.icons.filled.Lock
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.stablechannels.app.R
import com.stablechannels.app.ui.settings.seed.RevealColors
import com.stablechannels.app.ui.settings.seed.SeedWordCell
import com.stablechannels.app.ui.settings.seed.SeedWordCellSize
import kotlinx.coroutines.delay

private const val MINI_WORD_COUNT = 12
private const val MINI_COLUMNS = 3

/** Backup row of Settings with the hidden Secret Recovery Phrase rising into view. */
@Composable
internal fun OnboardingControlIllustration(
    isVisible: Boolean,
    reduceMotion: Boolean,
    modifier: Modifier = Modifier,
) {
    var isOpen by remember { mutableStateOf(reduceMotion) }
    LaunchedEffect(isVisible, reduceMotion) {
        if (!isVisible) {
            isOpen = reduceMotion
            return@LaunchedEffect
        }
        if (reduceMotion) {
            isOpen = true
            return@LaunchedEffect
        }
        isOpen = false
        delay(OnboardingMotion.QUICK_MS.toLong())
        isOpen = true
    }

    val animMs = if (reduceMotion) 0 else OnboardingMotion.CALM_MS
    val gridAlpha =
        animateFloatAsState(if (isOpen) 1f else 0f, tween(animMs, easing = EaseInOut), label = "ca")
    val gridOffset =
        animateFloatAsState(
            if (isOpen) 0f else 12f,
            tween(animMs, easing = EaseInOut),
            label = "cy",
        )

    OnboardingIllustrationStage(modifier) {
        Column(
            modifier = Modifier.fillMaxWidth().padding(20.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            BackupRowCard()
            PhraseGridPreview(
                modifier =
                    Modifier.graphicsLayer {
                        alpha = gridAlpha.value
                        translationY = gridOffset.value.dp.toPx()
                    }
            )
        }
    }
}

@Composable
private fun BackupRowCard() {
    Row(
        modifier =
            Modifier.fillMaxWidth()
                .onboardingScreenCard(cornerRadius = 16.dp)
                .padding(horizontal = 16.dp, vertical = 12.dp),
        horizontalArrangement = Arrangement.spacedBy(12.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(
            Icons.Filled.Lock,
            contentDescription = null,
            modifier = Modifier.size(18.dp),
            tint = RevealColors.orange,
        )
        Text(stringResource(R.string.link_backup), fontSize = 15.sp)
        Spacer(Modifier.weight(1f))
        Icon(
            Icons.Filled.ChevronRight,
            contentDescription = null,
            modifier = Modifier.size(16.dp),
            tint = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.5f),
        )
    }
}

@Composable
private fun PhraseGridPreview(modifier: Modifier = Modifier) {
    Column(
        modifier = modifier.fillMaxWidth().onboardingScreenCard().padding(12.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        (1..MINI_WORD_COUNT).chunked(MINI_COLUMNS).forEach { row ->
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                row.forEach { number ->
                    SeedWordCell(
                        number = number,
                        size = SeedWordCellSize.MINIATURE,
                        modifier = Modifier.weight(1f),
                    ) {
                        Text(
                            "•••••",
                            fontFamily = FontFamily.Monospace,
                            fontWeight = FontWeight.Medium,
                            fontSize = 10.sp,
                        )
                    }
                }
            }
        }
    }
}
