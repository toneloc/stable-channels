package com.stablechannels.app.domain.seed

import com.stablechannels.app.util.lowerBound

/**
 * The app lifecycle states seed screens react to, kept free of Android types for testing. Map
 * Lifecycle.Event.ON_PAUSE to [INACTIVE] and ON_STOP to [BACKGROUND]: the biometric prompt pauses
 * the activity without stopping it.
 */
enum class AppLifecyclePhase {
    ACTIVE,
    INACTIVE,
    BACKGROUND,
}

/**
 * When screens showing the recovery phrase close or may open. Whether opening one needs auth stays
 * in AppAccessPreferencesManager.seedPhraseRequiresAuth.
 */
object SeedAccessPolicy {
    /**
     * Leaving the app closes every seed screen. Not [AppLifecyclePhase.INACTIVE]: the biometric
     * prompt itself raises it.
     */
    fun shouldCloseSeedScreens(phase: AppLifecyclePhase): Boolean =
        phase == AppLifecyclePhase.BACKGROUND

    /** An auth reply that lands after the app left must not open a seed screen. */
    fun canOpenSeedScreen(after: AppLifecyclePhase): Boolean = !shouldCloseSeedScreens(after)

    /** The reveal row is disabled until a phrase is saved. */
    fun canRevealPhrase(mnemonic: String?): Boolean = !mnemonic.isNullOrEmpty()

    /**
     * Every path that shows or replaces the seed goes through here. [authenticate] runs only when
     * [requiresAuth]; [phaseAfter] is read once it returns, so a late reply opens nothing.
     */
    suspend fun authorize(
        requiresAuth: Boolean,
        authenticate: suspend () -> Boolean,
        phaseAfter: () -> AppLifecyclePhase,
    ): Boolean = (!requiresAuth || authenticate()) && canOpenSeedScreen(after = phaseAfter())
}

/**
 * The words typed into the restore screen's numbered boxes. Holds the per-box input, valid word
 * prefix suggestions, invalid word state, and pasted-phrase spreading across boxes.
 */
data class RecoveryPhraseEntry(
    val words: List<String> = List(MnemonicInput.WORD_COUNT_24) { "" },
    val wordCount: Int = MnemonicInput.WORD_COUNT_12,
    /**
     * The last paste had more than 24 words. Nothing was filled, and Restore stays off until a box
     * is edited, so extra words are never cut off into a phrase that might still pass.
     */
    val hasTooManyWords: Boolean = false,
) {
    /** Where focus moves after an edit. */
    sealed interface Focus {
        data object Stay : Focus

        data class Box(val index: Int) : Focus

        data object Done : Focus
    }

    data class EditResult(val entry: RecoveryPhraseEntry, val focus: Focus)

    /** The visible boxes' words, in order. */
    val phrase: String
        get() = words.take(wordCount).joinToString(" ")

    /** Restore is offered once every visible box holds a word and none are hidden or overflowed. */
    val isFilled: Boolean
        get() = !hasTooManyWords && !hasHiddenWords && words.take(wordCount).none { it.isEmpty() }

    /**
     * Words typed or pasted past the 12th while 12 is chosen. They are kept so Restore waits until
     * 24 is chosen again: restoring the first 12 alone could pass the checksum and open another
     * wallet.
     */
    val hasHiddenWords: Boolean
        get() = words.drop(wordCount).any { it.isNotEmpty() }

    /**
     * Restore is enabled only when every visible box holds a valid BIP39 word and checksum passes.
     */
    val canRestore: Boolean
        get() = isFilled && MnemonicInput.isValidBIP39(phrase)

    /** 12 or 24 boxes. Words past the 12th stay hidden, not lost, while 12 is chosen. */
    fun withWordCount(count: Int): RecoveryPhraseEntry =
        if (count in WORD_COUNTS) copy(wordCount = count) else this

    /**
     * Typing or pasting into box [at]. Twelve or more words are a pasted phrase and fill from box
     * 1. A few words go into this box and the ones after it, and are refused if they would run past
     *    the last box. Anything outside a-z only separates words.
     */
    fun enter(text: String, at: Int): EditResult {
        if (at !in words.indices) return EditResult(this, Focus.Stay)
        val typed = letterRuns(text)
        if (typed.size >= MnemonicInput.WORD_COUNT_12) {
            val filled = fill(typed)
            if (filled.hasTooManyWords) return EditResult(filled, Focus.Stay)
            val firstEmpty = filled.words.take(filled.wordCount).indexOf("").takeIf { it >= 0 }
            val focus = firstEmpty?.let(Focus::Box) ?: Focus.Done
            return EditResult(filled, focus)
        }
        val cleared = copy(hasTooManyWords = false)
        if (typed.size > 1) {
            val last = at + typed.size - 1
            if (last >= wordCount) return EditResult(cleared, Focus.Stay)
            val updatedWords = words.toMutableList()
            typed.forEachIndexed { offset, word -> updatedWords[at + offset] = word }
            val updated = cleared.copy(words = updatedWords)
            val focus = if (endsWithSeparator(text)) updated.next(after = last) else Focus.Box(last)
            return EditResult(updated, focus)
        }
        val word = typed.firstOrNull() ?: ""
        val updatedWords = words.toMutableList().apply { this[at] = word }
        val updated = cleared.copy(words = updatedWords)
        val endsWord = word.isNotEmpty() && endsWithSeparator(text)
        val isUnique = suggestions(word) == listOf(word)
        return EditResult(
            updated,
            if (endsWord || isUnique) updated.next(after = at) else Focus.Stay,
        )
    }

    /** A chosen suggestion fills the box and moves on. */
    fun choose(word: String, at: Int): EditResult {
        if (at !in words.indices) return EditResult(this, Focus.Stay)
        val updatedWords = words.toMutableList().apply { this[at] = word }
        val updated = copy(words = updatedWords, hasTooManyWords = false)
        return EditResult(updated, updated.next(after = at))
    }

    fun next(after: Int): Focus = if (after + 1 < wordCount) Focus.Box(after + 1) else Focus.Done

    private fun fill(typed: List<String>): RecoveryPhraseEntry {
        if (typed.size > MnemonicInput.WORD_COUNT_24) {
            return copy(hasTooManyWords = true)
        }
        val count =
            if (typed.size > MnemonicInput.WORD_COUNT_12) MnemonicInput.WORD_COUNT_24
            else MnemonicInput.WORD_COUNT_12
        return RecoveryPhraseEntry(
            words = MnemonicInput.toFields(typed),
            wordCount = count,
            hasTooManyWords = false,
        )
    }

    companion object {
        val WORD_COUNTS = listOf(MnemonicInput.WORD_COUNT_12, MnemonicInput.WORD_COUNT_24)
        const val SUGGESTION_LIMIT = 4

        fun fromPhrase(phrase: String): RecoveryPhraseEntry =
            RecoveryPhraseEntry().fill(letterRuns(phrase))

        /** Up to four BIP39 words starting with [forPrefix]; none for an empty box. */
        fun suggestions(forPrefix: String): List<String> {
            if (forPrefix.isEmpty()) return emptyList()
            val words = MnemonicInput.bip39Words
            val start = words.lowerBound(forPrefix)
            return words
                .subList(start, words.size)
                .takeWhile { it.startsWith(forPrefix) }
                .take(SUGGESTION_LIMIT)
        }

        /**
         * Marked once the letters can no longer become a list word, or once the box is left holding
         * one that is not in the list. Typing is never blocked.
         */
        fun isInvalid(word: String, isEditing: Boolean): Boolean {
            if (word.isEmpty() || MnemonicInput.isBIP39Word(word)) return false
            return !isEditing || suggestions(word).isEmpty()
        }

        private fun letterRuns(text: String): List<String> {
            val lower = text.lowercase()
            val runs = mutableListOf<String>()
            var start = -1
            for (i in lower.indices) {
                if (isWordLetter(lower[i])) {
                    if (start < 0) start = i
                } else if (start >= 0) {
                    runs.add(lower.substring(start, i))
                    start = -1
                }
            }
            if (start >= 0) runs.add(lower.substring(start))
            return runs
        }

        private fun endsWithSeparator(text: String): Boolean {
            val last = text.lowercase().lastOrNull() ?: return false
            return !isWordLetter(last)
        }

        private fun isWordLetter(character: Char): Boolean = character in 'a'..'z'
    }
}
