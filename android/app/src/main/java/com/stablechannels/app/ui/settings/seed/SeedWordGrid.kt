package com.stablechannels.app.ui.settings.seed

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.stablechannels.app.R
import com.stablechannels.app.domain.seed.MnemonicInput
import com.stablechannels.app.domain.seed.RecoveryPhraseEntry
import com.stablechannels.app.ui.theme.AppSizes

internal enum class SeedWordCellSize {
    REGULAR,
    MINIATURE,
}

/**
 * One numbered word box, shared between the Reveal Recovery Phrase screen, the Restore grid, and
 * the miniature Backup illustration in onboarding.
 */
@Composable
internal fun SeedWordCell(
    number: Int,
    modifier: Modifier = Modifier,
    isInvalid: Boolean = false,
    size: SeedWordCellSize = SeedWordCellSize.REGULAR,
    word: @Composable RowScope.() -> Unit,
) {
    val shape = RoundedCornerShape(AppSizes.CellCornerRadius)
    val borderColor = if (isInvalid) RevealColors.red.copy(alpha = 0.6f) else RevealColors.hairline
    val minHeight =
        if (size == SeedWordCellSize.REGULAR) AppSizes.CellMinHeight
        else AppSizes.MiniatureCellMinHeight
    val verticalPadding = if (size == SeedWordCellSize.REGULAR) 4.dp else 0.dp
    Row(
        modifier =
            modifier
                .heightIn(min = minHeight)
                .fillMaxWidth()
                .clip(shape)
                .background(RevealColors.groupedBackground)
                .border(1.dp, borderColor, shape)
                .padding(horizontal = 8.dp, vertical = verticalPadding),
        horizontalArrangement = Arrangement.spacedBy(4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            "$number.",
            fontFamily = FontFamily.Monospace,
            fontWeight =
                if (size == SeedWordCellSize.REGULAR) FontWeight.Bold else FontWeight.SemiBold,
            fontSize = if (size == SeedWordCellSize.REGULAR) 12.sp else 9.sp,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            softWrap = false,
        )
        word()
    }
}

/**
 * Numbered word boxes for restore (12 or 24). Every box stays mounted (not lazy) so focus can move
 * directly between boxes after a space, unique word, or suggestion tap.
 */
@Composable
internal fun SeedWordGrid(
    entry: RecoveryPhraseEntry,
    isEditable: Boolean,
    focusedBox: Int?,
    pendingFocus: RecoveryPhraseEntry.Focus?,
    onFocusConsumed: () -> Unit,
    onFocusChanged: (Int, Boolean) -> Unit,
    onWordChanged: (Int, String) -> Unit,
    onNextBox: (RecoveryPhraseEntry.Focus) -> Unit,
    modifier: Modifier = Modifier,
) {
    val columns = revealGridColumns(LocalDensity.current.fontScale)
    val focusRequesters = remember { List(MnemonicInput.WORD_COUNT_24) { FocusRequester() } }
    val focusManager = LocalFocusManager.current

    LaunchedEffect(pendingFocus, entry.wordCount) {
        val target = pendingFocus ?: return@LaunchedEffect
        onFocusConsumed()
        when (target) {
            RecoveryPhraseEntry.Focus.Stay -> Unit
            is RecoveryPhraseEntry.Focus.Box ->
                if (target.index < entry.wordCount) focusRequesters[target.index].requestFocus()
            RecoveryPhraseEntry.Focus.Done -> focusManager.clearFocus()
        }
    }

    Column(modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        (0 until entry.wordCount).chunked(columns).forEach { row ->
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                row.forEach { index ->
                    val word = entry.words[index]
                    val isInvalid =
                        RecoveryPhraseEntry.isInvalid(word, isEditing = focusedBox == index)
                    SeedWordBox(
                        index = index,
                        word = word,
                        isEditable = isEditable,
                        isInvalid = isInvalid,
                        isLast = index + 1 >= entry.wordCount,
                        focusRequester = focusRequesters[index],
                        onFocusChanged = { onFocusChanged(index, it) },
                        onWordChanged = { onWordChanged(index, it) },
                        onSubmit = { onNextBox(entry.next(after = index)) },
                        modifier = Modifier.weight(1f),
                    )
                }
            }
        }
    }
}

@Composable
private fun SeedWordBox(
    index: Int,
    word: String,
    isEditable: Boolean,
    isInvalid: Boolean,
    isLast: Boolean,
    focusRequester: FocusRequester,
    onFocusChanged: (Boolean) -> Unit,
    onWordChanged: (String) -> Unit,
    onSubmit: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val baseLabel = stringResource(R.string.restore_word_label, index + 1)
    val invalidSuffix = stringResource(R.string.restore_word_invalid)
    val label = if (isInvalid) "$baseLabel, $invalidSuffix" else baseLabel
    val textStyle =
        TextStyle(
            fontFamily = FontFamily.Monospace,
            fontWeight = FontWeight.Medium,
            fontSize = 13.sp,
            color = LocalContentColor.current,
        )

    SeedWordCell(number = index + 1, modifier = modifier, isInvalid = isInvalid) {
        if (isEditable) {
            // Edits are compared with the shown word, not the last text sent: the entry drops a
            // typed space, so a second space would otherwise look unchanged and never be sent.
            var field by remember { mutableStateOf(TextFieldValue(word, TextRange(word.length))) }
            val shown =
                if (field.text == word) field else TextFieldValue(word, TextRange(word.length))
            BasicTextField(
                value = shown,
                onValueChange = {
                    field = it
                    if (it.text != word) onWordChanged(it.text)
                },
                modifier =
                    Modifier.weight(1f)
                        .focusRequester(focusRequester)
                        .onFocusChanged { onFocusChanged(it.isFocused) }
                        .semantics { contentDescription = label },
                textStyle = textStyle,
                keyboardOptions =
                    SeedKeyboardOptions.copy(
                        imeAction = if (isLast) ImeAction.Done else ImeAction.Next
                    ),
                keyboardActions = KeyboardActions(onNext = { onSubmit() }, onDone = { onSubmit() }),
                singleLine = true,
                cursorBrush = SolidColor(LocalContentColor.current),
            )
        } else {
            Text(
                text = word,
                modifier = Modifier.weight(1f).semantics { contentDescription = label },
                style = textStyle,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}

/** Up to four BIP39 suggestions for the focused box, pinned above the soft keyboard. */
@Composable
internal fun SeedSuggestionBar(
    suggestions: List<String>,
    onSelect: (String) -> Unit,
    modifier: Modifier = Modifier,
) {
    if (suggestions.isEmpty()) return
    Surface(
        modifier = modifier.fillMaxWidth(),
        color = RevealColors.secondaryGroupedBackground,
        tonalElevation = 2.dp,
        border = BorderStroke(1.dp, RevealColors.hairline),
    ) {
        Row(
            modifier = Modifier.fillMaxWidth().padding(horizontal = 8.dp, vertical = 4.dp),
            horizontalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            suggestions.forEach { word ->
                TextButton(
                    onClick = { onSelect(word) },
                    modifier = Modifier.weight(1f).heightIn(min = 40.dp),
                ) {
                    Text(
                        text = word,
                        fontFamily = FontFamily.Monospace,
                        fontSize = 14.sp,
                        maxLines = 1,
                        softWrap = false,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
        }
    }
}
