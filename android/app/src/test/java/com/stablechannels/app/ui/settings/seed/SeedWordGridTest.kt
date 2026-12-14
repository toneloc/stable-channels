package com.stablechannels.app.ui.settings.seed

import android.app.Application
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.test.ExperimentalTestApi
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.performTextInput
import androidx.compose.ui.test.performTextInputSelection
import androidx.compose.ui.text.TextRange
import com.stablechannels.app.domain.seed.RecoveryPhraseEntry
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@OptIn(ExperimentalTestApi::class)
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class SeedWordGridTest {
    @get:Rule val compose = createComposeRule()

    @Test
    fun `a second space in a box holding a word still moves to the next box`() {
        var entry by
            mutableStateOf(RecoveryPhraseEntry(words = listOf("abandon") + List(23) { "" }))
        val moves = mutableListOf<RecoveryPhraseEntry.Focus>()
        compose.setContent {
            SeedWordGrid(
                entry = entry,
                isEditable = true,
                focusedBox = null,
                pendingFocus = null,
                onFocusConsumed = {},
                onFocusChanged = { _, _ -> },
                onWordChanged = { index, text ->
                    val result = entry.enter(text, index)
                    entry = result.entry
                    moves += result.focus
                },
                onNextBox = {},
            )
        }
        val box = compose.onNodeWithContentDescription("Word 1")

        repeat(2) {
            box.performTextInputSelection(TextRange("abandon".length))
            box.performTextInput(" ")
            compose.waitForIdle()
        }

        val next = RecoveryPhraseEntry.Focus.Box(1)
        assertEquals(listOf(next, next), moves)
        assertEquals("abandon", entry.words[0])
    }
}
