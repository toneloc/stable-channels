package com.stablechannels.app.ui.settings.seed

import android.text.InputType
import android.view.ViewGroup
import android.view.inputmethod.EditorInfo
import androidx.activity.ComponentActivity
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.test.SemanticsMatcher
import androidx.compose.ui.test.SemanticsNodeInteraction
import androidx.compose.ui.test.assert
import androidx.compose.ui.test.assertIsEnabled
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.compose.ui.test.onAllNodesWithContentDescription
import androidx.compose.ui.test.onFirst
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performTextInput
import androidx.compose.ui.text.AnnotatedString
import com.stablechannels.app.ui.settings.RestoreFlow
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

private val VALID_TWELVE = List(11) { "abandon" }.joinToString(" ") + " about"
private val VALID_TWENTY_FOUR = List(23) { "abandon" }.joinToString(" ") + " art"
private val BAD_CHECKSUM_TWELVE = List(12) { "abandon" }.joinToString(" ")

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class RestoreSeedFormTest {

    @get:Rule val compose = createAndroidComposeRule<ComponentActivity>()

    private val restore = RestoreFlow()
    private var restores = 0

    private fun showForm(warnsAboutReplacing: Boolean = true) {
        restore.warnsAboutReplacing = warnsAboutReplacing
        compose.setContent { RestoreSeedForm(restore = restore, onRestore = { restores++ }) }
    }

    /** Focuses a field and returns the EditorInfo the keyboard would receive for it. */
    private fun editorInfoOf(field: SemanticsNodeInteraction): EditorInfo {
        field.performScrollTo().performClick()
        compose.waitForIdle()
        val content = compose.activity.findViewById<ViewGroup>(android.R.id.content)
        val composeView = (content.getChildAt(0) as ViewGroup).getChildAt(0)
        return EditorInfo().also { composeView.onCreateInputConnection(it) }
    }

    private fun assertSeedKeyboard(info: EditorInfo) {
        assertEquals(
            InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD,
            info.inputType and InputType.TYPE_MASK_VARIATION,
        )
        val learningFlags =
            InputType.TYPE_TEXT_FLAG_AUTO_CORRECT or
                InputType.TYPE_TEXT_FLAG_CAP_SENTENCES or
                InputType.TYPE_TEXT_FLAG_CAP_WORDS or
                InputType.TYPE_TEXT_FLAG_CAP_CHARACTERS
        assertEquals(0, info.inputType and learningFlags)
        assertEquals(
            EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING,
            info.imeOptions and EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING,
        )
    }

    @Test
    fun `restore stays disabled until all boxes hold valid BIP39 words and checksum passes`() {
        showForm()
        compose.onNodeWithText("Restore").assertIsNotEnabled()

        restore.onWordChanged(0, BAD_CHECKSUM_TWELVE)
        compose.onNodeWithText("Restore").assertIsNotEnabled()

        restore.onWordChanged(0, VALID_TWELVE)
        compose.onNodeWithText("Restore").performScrollTo().assertIsEnabled().performClick()
        assertEquals(1, restores)
    }

    @Test
    fun `word count switch toggles between 12 and 24 boxes`() {
        showForm()
        compose.onNodeWithText("12.").assertExists()
        compose.onNodeWithText("13.").assertDoesNotExist()
        compose.onNodeWithText("24 words").performClick()
        compose.onNodeWithText("24.").assertExists()
        compose.onNodeWithText("12 words").performClick()
        compose.onNodeWithText("13.").assertDoesNotExist()
    }

    @Test
    fun `hidden words past 12 disable restore and show the note`() {
        showForm()
        restore.onWordChanged(0, VALID_TWENTY_FOUR)
        compose.onNodeWithText("12 words").performClick()
        compose
            .onNodeWithText("Words 13 to 24 are filled. Switch to 24 words to restore.")
            .assertExists()
        compose.onNodeWithText("Restore").assertIsNotEnabled()
    }

    @Test
    fun `a full phrase that fails the checksum explains why restore is off`() {
        showForm()
        restore.onWordChanged(0, List(12) { "abandon" }.joinToString(" "))
        compose
            .onNodeWithText(
                "This recovery phrase is not valid. Check the words and their order against your backup."
            )
            .assertExists()
        compose.onNodeWithText("Restore").assertIsNotEnabled()
    }

    @Test
    fun `pasting more than 24 words shows word count error`() {
        showForm()
        restore.onWordChanged(0, "zoo $VALID_TWENTY_FOUR")
        compose.onNodeWithText("Enter a recovery phrase with 12 or 24 words.").assertExists()
        compose.onNodeWithText("Restore").assertIsNotEnabled()
    }

    @Test
    fun `typing into a box shows suggestions and choosing one fills it`() {
        showForm()
        compose.onNodeWithContentDescription("Word 1").performScrollTo().performClick()
        compose.onNodeWithContentDescription("Word 1").performTextInput("ab")
        compose.onNodeWithText("ability").performClick()
        assertEquals("ability", restore.entry.words[0])
    }

    @Test
    fun `a running restore shows its progress label`() {
        showForm()
        restore.onWordChanged(0, VALID_TWELVE)
        restore.startCheck()
        compose.onNodeWithText("Restoring...").assertIsNotEnabled()
    }

    @Test
    fun `the copy matches the iOS strings`() {
        showForm(warnsAboutReplacing = true)
        compose
            .onNodeWithText(
                "Enter each word in order, or paste your full recovery phrase into any box."
            )
            .assertExists()
        compose.onNodeWithText("This replaces the wallet on this phone").assertExists()
    }

    @Test
    fun `replace note is hidden during onboarding`() {
        showForm(warnsAboutReplacing = false)
        compose.onNodeWithText("This replaces the wallet on this phone").assertDoesNotExist()
    }

    @Test
    fun `invalid word outside the BIP39 list gets invalid accessibility label when unfocused`() {
        showForm()
        restore.onWordChanged(0, "aba")
        compose.onNodeWithContentDescription("Word 1, not in the word list").assertExists()
    }

    @Test
    fun `each word cell has an accessibility label`() {
        showForm()
        compose.onNodeWithContentDescription("Word 1").assertExists()
        compose.onNodeWithContentDescription("Word 12").assertExists()
        restore.onWordChanged(0, VALID_TWELVE)
        compose.onNodeWithContentDescription("Word 12").assertExists()
    }

    @Test
    fun `the word cells use the no-learning seed keyboard`() {
        showForm()
        assertSeedKeyboard(
            editorInfoOf(compose.onAllNodesWithContentDescription("Word 1").onFirst())
        )
    }

    @Test
    fun `a refused edit does not stay in the box`() {
        showForm()
        val last = compose.onNodeWithContentDescription("Word 12")
        last.performScrollTo().performTextInput("abandon ability")
        compose.waitForIdle()
        assertEquals("", restore.entry.words[11])
        last.assert(
            SemanticsMatcher.expectValue(SemanticsProperties.EditableText, AnnotatedString(""))
        )
    }
}
