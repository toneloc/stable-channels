package com.stablechannels.app.ui.settings.seed

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.WarningAmber
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.stablechannels.app.R
import com.stablechannels.app.domain.seed.RecoveryPhraseEntry
import com.stablechannels.app.ui.components.InkButton
import com.stablechannels.app.ui.settings.RestoreFlow
import com.stablechannels.app.ui.settings.RestoreInputNote
import com.stablechannels.app.ui.theme.AppSizes

/**
 * The restore sheet body: optional replace warning, 12/24 word switch, numbered word boxes,
 * validation note, Restore button, and keyboard suggestion bar.
 */
@Composable
internal fun RestoreSeedForm(
    restore: RestoreFlow,
    onRestore: () -> Unit,
    modifier: Modifier = Modifier,
) {
    var focusedBox by remember { mutableStateOf<Int?>(null) }
    var pendingFocus by remember { mutableStateOf<RecoveryPhraseEntry.Focus?>(null) }
    val isEditable = !restore.isReadOnly && !restore.isBusy

    NoLearningTextInput {
        Column(modifier) {
            Column(
                Modifier.weight(1f)
                    .verticalScroll(rememberScrollState())
                    .padding(horizontal = 20.dp, vertical = 24.dp),
                verticalArrangement = Arrangement.spacedBy(24.dp),
            ) {
                Text(
                    text = stringResource(R.string.restore_phrase_instruction),
                    modifier = Modifier.fillMaxWidth(),
                    fontSize = 15.sp,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    textAlign = TextAlign.Center,
                )
                if (restore.warnsAboutReplacing) ReplaceNote()
                WordCountPicker(
                    selectedCount = restore.entry.wordCount,
                    enabled = isEditable,
                    onSelect = restore::onWordCountChanged,
                )
                val gridShape = RoundedCornerShape(AppSizes.CardCornerRadius)
                Column(
                    Modifier.fillMaxWidth()
                        .clip(gridShape)
                        .background(RevealColors.secondaryGroupedBackground)
                        .border(1.dp, RevealColors.hairline, gridShape)
                        .padding(14.dp)
                ) {
                    SeedWordGrid(
                        entry = restore.entry,
                        isEditable = isEditable,
                        focusedBox = focusedBox,
                        pendingFocus = pendingFocus,
                        onFocusConsumed = { pendingFocus = null },
                        onFocusChanged = { index, isFocused ->
                            if (isFocused) focusedBox = index
                            else if (focusedBox == index) focusedBox = null
                        },
                        onWordChanged = { index, text ->
                            pendingFocus = restore.onWordChanged(index, text)
                        },
                        onNextBox = { pendingFocus = it },
                    )
                }
                val note =
                    restore.error
                        ?: when (restore.inputNoteKind) {
                            RestoreInputNote.TOO_MANY_WORDS ->
                                stringResource(R.string.error_seed_word_count)
                            RestoreInputNote.HIDDEN_WORDS ->
                                stringResource(R.string.restore_hidden_words)
                            RestoreInputNote.INVALID_PHRASE ->
                                stringResource(R.string.restore_invalid_phrase)
                            null -> null
                        }
                if (note != null) {
                    Text(
                        text = note,
                        modifier =
                            Modifier.fillMaxWidth().semantics {
                                liveRegion = LiveRegionMode.Polite
                            },
                        fontSize = 13.sp,
                        color = RevealColors.red,
                        textAlign = TextAlign.Center,
                    )
                }
                RestoreButton(
                    canRestore = restore.canRestore,
                    isBusy = restore.isBusy,
                    onClick = onRestore,
                )
            }
            val activeIndex = focusedBox
            val suggestions =
                if (isEditable && activeIndex != null && activeIndex < restore.entry.wordCount) {
                    RecoveryPhraseEntry.suggestions(restore.entry.words[activeIndex])
                } else {
                    emptyList()
                }
            SeedSuggestionBar(
                suggestions = suggestions,
                onSelect = { word ->
                    if (activeIndex != null) {
                        pendingFocus = restore.onSuggestionChosen(activeIndex, word)
                    }
                },
            )
        }
    }
}

@Composable
private fun ReplaceNote() {
    val shape = RoundedCornerShape(AppSizes.SmallCardCornerRadius)
    Row(
        modifier =
            Modifier.fillMaxWidth()
                .clip(shape)
                .background(RevealColors.secondaryGroupedBackground)
                .border(1.dp, RevealColors.hairline, shape)
                .padding(16.dp)
                .semantics(mergeDescendants = true) {},
        horizontalArrangement = Arrangement.spacedBy(12.dp),
        verticalAlignment = Alignment.Top,
    ) {
        Icon(
            Icons.Outlined.WarningAmber,
            contentDescription = null,
            tint = RevealColors.brandOrange,
        )
        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text(
                stringResource(R.string.restore_replace_title),
                fontSize = 15.sp,
                fontWeight = FontWeight.SemiBold,
            )
            Text(
                stringResource(R.string.restore_replace_message),
                fontSize = 13.sp,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun WordCountPicker(selectedCount: Int, enabled: Boolean, onSelect: (Int) -> Unit) {
    SingleChoiceSegmentedButtonRow(Modifier.fillMaxWidth()) {
        RecoveryPhraseEntry.WORD_COUNTS.forEachIndexed { index, count ->
            SegmentedButton(
                selected = selectedCount == count,
                onClick = { onSelect(count) },
                shape =
                    SegmentedButtonDefaults.itemShape(
                        index = index,
                        count = RecoveryPhraseEntry.WORD_COUNTS.size,
                    ),
                enabled = enabled,
                border = BorderStroke(1.dp, RevealColors.hairline),
            ) {
                Text(stringResource(R.string.restore_word_count_option, count))
            }
        }
    }
}

@Composable
private fun RestoreButton(canRestore: Boolean, isBusy: Boolean, onClick: () -> Unit) {
    InkButton(
        onClick = onClick,
        enabled = canRestore && !isBusy,
        modifier = Modifier.fillMaxWidth().alpha(if (canRestore) 1f else 0.4f),
        colors =
            ButtonDefaults.buttonColors(
                containerColor = RevealColors.buttonFill,
                contentColor = RevealColors.buttonLabel,
                disabledContainerColor = RevealColors.buttonFill,
                disabledContentColor = RevealColors.buttonLabel,
            ),
        minHeight = AppSizes.PrimaryButtonMinHeight,
        restingRadius = AppSizes.PrimaryButtonMinHeight / 2,
    ) {
        Row(
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            if (isBusy) {
                CircularProgressIndicator(
                    Modifier.size(16.dp),
                    color = RevealColors.buttonLabel,
                    strokeWidth = 2.dp,
                )
                Text(
                    stringResource(R.string.restoring),
                    fontSize = 17.sp,
                    fontWeight = FontWeight.SemiBold,
                )
            } else {
                Text(
                    stringResource(R.string.button_restore),
                    fontSize = 17.sp,
                    fontWeight = FontWeight.SemiBold,
                )
            }
        }
    }
}
