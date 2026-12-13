package com.stablechannels.app.ui.settings

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import com.stablechannels.app.domain.seed.MnemonicInput
import com.stablechannels.app.domain.seed.RecoveryPhraseEntry

/** Which warning the restore guard shows before a seed-only restore. */
internal enum class RestoreWarning {
    OPEN_CHANNEL,
    UNVERIFIED,
}

/** Why Restore is off for what is currently in the boxes. */
internal enum class RestoreInputNote {
    TOO_MANY_WORDS,
    HIDDEN_WORDS,
    /** Every box holds a list word but the checksum fails, so Restore stays off: say why. */
    INVALID_PHRASE,
}

/** One channel check of [phrase]. Compared by identity, so two checks of the same phrase differ. */
internal class RestoreCheck(val phrase: String)

/**
 * The restore sheet's state, kept out of the view so the background races test without UI. Leaving
 * the app always drops the typed phrase and closes the sheet, as iOS does; only a restore already
 * applying keeps its spinner, since it holds its own copy of the phrase.
 */
internal class RestoreFlow(
    private val isValidMnemonic: (String) -> Boolean = MnemonicInput::isValidBIP39
) {
    var isOpen by mutableStateOf(false)
        private set

    var entry by mutableStateOf(RecoveryPhraseEntry())
        private set

    var warnsAboutReplacing by mutableStateOf(true)

    var error by mutableStateOf<String?>(null)
        private set

    var warning by mutableStateOf<RestoreWarning?>(null)
        private set

    private var activeCheck by mutableStateOf<RestoreCheck?>(null)
    // The check behind the open warning, so "Restore Anyway" restores what was checked.
    private var warnedCheck: RestoreCheck? = null
    private var isApplying by mutableStateOf(false)

    val phrase: String
        get() = entry.phrase

    val isBusy: Boolean
        get() = activeCheck != null || isApplying

    val canRestore: Boolean
        get() = !isBusy && entry.isFilled && isValidMnemonic(entry.phrase)

    val inputNoteKind: RestoreInputNote?
        get() =
            when {
                entry.hasTooManyWords -> RestoreInputNote.TOO_MANY_WORDS
                entry.hasHiddenWords -> RestoreInputNote.HIDDEN_WORDS
                entry.isFilled && !isValidMnemonic(entry.phrase) -> RestoreInputNote.INVALID_PHRASE
                else -> null
            }

    val inputNote: String?
        get() =
            when (inputNoteKind) {
                RestoreInputNote.TOO_MANY_WORDS -> "Enter a recovery phrase with 12 or 24 words."
                RestoreInputNote.HIDDEN_WORDS ->
                    "Words 13 to 24 are filled. Switch to 24 words to restore."
                RestoreInputNote.INVALID_PHRASE ->
                    "This recovery phrase is not valid. Check the words and their order against your backup."
                null -> null
            }

    fun open(warnsAboutReplacing: Boolean = true) {
        this.warnsAboutReplacing = warnsAboutReplacing
        isOpen = true
    }

    fun onWordCountChanged(count: Int) {
        error = null
        entry = entry.withWordCount(count)
    }

    fun onWordChanged(index: Int, text: String): RecoveryPhraseEntry.Focus {
        error = null
        val result = entry.enter(text, at = index)
        entry = result.entry
        return result.focus
    }

    fun onSuggestionChosen(index: Int, word: String): RecoveryPhraseEntry.Focus {
        error = null
        val result = entry.choose(word, at = index)
        entry = result.entry
        return result.focus
    }

    fun close() {
        if (isBusy) return
        isOpen = false
        clearPhrase()
        error = null
        warnedCheck = null
    }

    fun onBackground() {
        clearPhrase()
        error = null
        dismissWarning()
        activeCheck = null
        if (!isApplying) isOpen = false
    }

    /** The check to run for an open channel, or null after setting a word-count or BIP39 error. */
    fun startCheck(): RestoreCheck? {
        // A second tap while a check runs would ask the LSP twice.
        if (isBusy) return null
        if (!entry.isFilled) {
            error = inputNote ?: "Enter a recovery phrase with 12 or 24 words."
            return null
        }
        val input = entry.phrase
        if (!isValidMnemonic(input)) {
            error =
                "This recovery phrase is not valid. Check the words and their order against your backup."
            return null
        }
        error = null
        return RestoreCheck(input).also { activeCheck = it }
    }

    /**
     * Ends the channel check: the phrase to restore now, or null when a warning opened or the check
     * is stale (the app was left, or a newer check started).
     */
    fun onChecked(
        check: RestoreCheck,
        channelExists: Boolean?,
        onWarning: (RestoreWarning) -> Unit = {},
    ): String? {
        if (check !== activeCheck) return null
        activeCheck = null
        // The phrase was edited during the check: the answer is for other words, so nothing opens.
        if (entry.phrase != check.phrase) return null
        return when (channelExists) {
            false -> check.phrase
            true -> null.also { warn(RestoreWarning.OPEN_CHANNEL, check, onWarning) }
            null -> null.also { warn(RestoreWarning.UNVERIFIED, check, onWarning) }
        }
    }

    private fun warn(
        kind: RestoreWarning,
        check: RestoreCheck,
        onWarning: (RestoreWarning) -> Unit,
    ) {
        warning = kind
        warnedCheck = check
        onWarning(kind)
    }

    fun dismissWarning() {
        warning = null
        warnedCheck = null
    }

    /** "Restore Anyway": the checked phrase to apply, or null if leaving the app cleared it. */
    fun confirmWarning(): String? = warnedCheck?.phrase.also { dismissWarning() }

    /** A blank phrase never starts a restore: the node would wipe the wallet with no seed. */
    fun startApply(input: String): Boolean {
        if (input.isBlank() || isApplying) return false
        isApplying = true
        error = null
        return true
    }

    fun onApplied() {
        isApplying = false
        close()
    }

    fun onApplyFailed(message: String) {
        isApplying = false
        error = message
    }

    private fun clearPhrase() {
        entry = RecoveryPhraseEntry()
    }
}
