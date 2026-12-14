package com.stablechannels.app.domain.seed

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class RecoveryPhraseEntryTest {
    private val phrase24 = List(23) { "abandon" }.joinToString(" ") + " art"
    private val phrase12 = List(11) { "abandon" }.joinToString(" ") + " about"

    // Suggestions

    @Test
    fun `suggests up to four list words for the prefix`() {
        assertEquals(
            listOf("abandon", "ability", "able", "about"),
            RecoveryPhraseEntry.suggestions(forPrefix = "ab"),
        )
    }

    @Test
    fun `no suggestions for an empty box or letters no word starts with`() {
        assertEquals(emptyList<String>(), RecoveryPhraseEntry.suggestions(forPrefix = ""))
        assertEquals(emptyList<String>(), RecoveryPhraseEntry.suggestions(forPrefix = "xq"))
    }

    @Test
    fun `suggestions match a scan of the whole list at its edges`() {
        for (prefix in listOf("a", "abandon", "act", "zoo", "zz", "z", "m")) {
            val scanned = MnemonicInput.bip39Words.filter { it.startsWith(prefix) }.take(4)
            assertEquals(prefix, scanned, RecoveryPhraseEntry.suggestions(forPrefix = prefix))
        }
    }

    // Invalid boxes

    @Test
    fun `letters that can still become a word are not marked while typing`() {
        assertFalse(RecoveryPhraseEntry.isInvalid("aba", isEditing = true))
    }

    @Test
    fun `letters no word starts with are marked while typing`() {
        assertTrue(RecoveryPhraseEntry.isInvalid("abandonx", isEditing = true))
    }

    @Test
    fun `a box left with a word outside the list is marked`() {
        assertTrue(RecoveryPhraseEntry.isInvalid("aba", isEditing = false))
    }

    @Test
    fun `list words and empty boxes are never marked`() {
        assertFalse(RecoveryPhraseEntry.isInvalid("abandon", isEditing = false))
        assertFalse(RecoveryPhraseEntry.isInvalid("", isEditing = false))
    }

    // Typing

    @Test
    fun `a word no other word starts with moves on once`() {
        val entry = RecoveryPhraseEntry()
        val result = entry.enter("zoo", at = 0)
        assertEquals(RecoveryPhraseEntry.Focus.Box(1), result.focus)
        assertEquals("zoo", result.entry.words[0])
        assertEquals(RecoveryPhraseEntry.Focus.Stay, result.entry.enter("zoo", at = 0).focus)
    }

    @Test
    fun `a word other words start with stays`() {
        val entry = RecoveryPhraseEntry()
        val result = entry.enter("act", at = 0)
        assertEquals(RecoveryPhraseEntry.Focus.Stay, result.focus)
    }

    @Test
    fun `a space after a word moves on without the space`() {
        val entry = RecoveryPhraseEntry()
        val result = entry.enter("act ", at = 0)
        assertEquals(RecoveryPhraseEntry.Focus.Box(1), result.focus)
        assertEquals("act", result.entry.words[0])
    }

    @Test
    fun `capitals and punctuation are dropped`() {
        val entry = RecoveryPhraseEntry()
        val result = entry.enter("Act\u2019", at = 2)
        assertEquals("act", result.entry.words[2])
    }

    @Test
    fun `the last box finishes`() {
        val entry = RecoveryPhraseEntry()
        val result = entry.enter("zoo", at = 11)
        assertEquals(RecoveryPhraseEntry.Focus.Done, result.focus)
    }

    @Test
    fun `choosing a suggestion fills the box and moves on`() {
        val entry = RecoveryPhraseEntry()
        val result = entry.choose("ability", at = 3)
        assertEquals(RecoveryPhraseEntry.Focus.Box(4), result.focus)
        assertEquals("ability", result.entry.words[3])
    }

    @Test
    fun `a separator typed inside one box never wipes other boxes`() {
        val entry = RecoveryPhraseEntry.fromPhrase(phrase12)
        val spaceOnly = entry.enter(" ", at = 2)
        assertEquals(RecoveryPhraseEntry.Focus.Stay, spaceOnly.focus)
        assertEquals("", spaceOnly.entry.words[2])
        assertEquals("abandon", spaceOnly.entry.words[0])
        assertEquals("about", spaceOnly.entry.words[11])

        val splitInLastBox = entry.enter("ab out", at = 11)
        assertEquals(RecoveryPhraseEntry.Focus.Stay, splitInLastBox.focus)
        assertEquals(entry.words, splitInLastBox.entry.words)
    }

    // Paste

    @Test
    fun `pasting 24 words into any box fills all and switches to 24`() {
        val entry = RecoveryPhraseEntry()
        val result = entry.enter(phrase24, at = 5)
        assertEquals(RecoveryPhraseEntry.Focus.Done, result.focus)
        assertEquals(24, result.entry.wordCount)
        assertEquals(phrase24, result.entry.phrase)
        assertTrue(MnemonicInput.isValidBIP39(result.entry.phrase))
    }

    @Test
    fun `pasting 12 words switches back to 12`() {
        val entry = RecoveryPhraseEntry().withWordCount(24)
        val result = entry.enter(phrase12, at = 20)
        assertEquals(12, result.entry.wordCount)
        assertEquals(phrase12, result.entry.phrase)
    }

    @Test
    fun `12 words pasted after a typed first half finish the 24-word phrase`() {
        val words = phrase24.split(" ")
        val typed =
            RecoveryPhraseEntry()
                .enter(words.take(12).joinToString(" "), at = 0)
                .entry
                .withWordCount(24)
        val result = typed.enter(words.takeLast(12).joinToString(" "), at = 12)
        assertEquals(RecoveryPhraseEntry.Focus.Done, result.focus)
        assertEquals(24, result.entry.wordCount)
        assertEquals(phrase24, result.entry.phrase)
    }

    @Test
    fun `a numbered paste keeps only the words`() {
        val entry = RecoveryPhraseEntry()
        val result = entry.enter("1. abandon\n2. ability", at = 0)
        assertEquals(RecoveryPhraseEntry.Focus.Box(1), result.focus)
        assertEquals(listOf("abandon", "ability"), result.entry.words.take(2))
    }

    @Test
    fun `a few words in one box fill from there and keep the rest`() {
        var entry = RecoveryPhraseEntry.fromPhrase(phrase24)
        val first = entry.enter("abandon a", at = 4)
        entry = first.entry
        assertEquals(RecoveryPhraseEntry.Focus.Box(5), first.focus)
        assertEquals(24, entry.wordCount)
        assertEquals(
            listOf("abandon", "abandon", "abandon", "abandon", "abandon", "a"),
            entry.words.take(6),
        )
        assertEquals("art", entry.words[23])
        val second = entry.enter("able ", at = 10)
        assertEquals(RecoveryPhraseEntry.Focus.Box(11), second.focus)
    }

    @Test
    fun `a few words past the last box are refused`() {
        val entry = RecoveryPhraseEntry.fromPhrase(phrase12)
        val before = entry.words
        val result = entry.enter("abandon ability able", at = 10)
        assertEquals(RecoveryPhraseEntry.Focus.Stay, result.focus)
        assertEquals(before, result.entry.words)
    }

    @Test
    fun `more than 24 words are refused not cut off`() {
        val phrase25 = "zoo $phrase24"
        var entry = RecoveryPhraseEntry.fromPhrase(phrase12)
        val before = entry.words
        val rejected = entry.enter(phrase25, at = 0)
        entry = rejected.entry
        assertEquals(RecoveryPhraseEntry.Focus.Stay, rejected.focus)
        assertTrue(entry.hasTooManyWords)
        assertFalse(entry.isFilled)
        assertEquals(before, entry.words)

        entry = entry.enter("able", at = 0).entry
        assertFalse(entry.hasTooManyWords)
        assertTrue(entry.isFilled)

        val imported = RecoveryPhraseEntry.fromPhrase(phrase25)
        assertTrue(imported.hasTooManyWords)
        assertFalse(imported.isFilled)
    }

    @Test
    fun `hidden words past the twelfth keep restore off`() {
        var entry = RecoveryPhraseEntry.fromPhrase(phrase24)
        entry = entry.withWordCount(12)
        assertTrue(entry.hasHiddenWords)
        assertFalse(entry.isFilled)
        entry = entry.withWordCount(24)
        assertFalse(entry.hasHiddenWords)
        assertTrue(entry.isFilled)

        val twelve = RecoveryPhraseEntry.fromPhrase(phrase12)
        assertFalse(twelve.hasHiddenWords)
        assertTrue(twelve.isFilled)
    }

    @Test
    fun `a backup phrase fills the boxes`() {
        val entry = RecoveryPhraseEntry.fromPhrase(phrase24)
        assertEquals(24, entry.wordCount)
        assertTrue(entry.isFilled)
    }

    // 12 or 24

    @Test
    fun `the 13th box takes a word in 24 word mode`() {
        val entry = RecoveryPhraseEntry().withWordCount(24).enter("abandon", at = 12).entry
        assertEquals("abandon", entry.words[12])
        assertEquals(RecoveryPhraseEntry.Focus.Box(13), entry.next(after = 12))
    }

    @Test
    fun `only the two phrase lengths are accepted`() {
        val entry = RecoveryPhraseEntry().withWordCount(13)
        assertEquals(12, entry.wordCount)
    }

    @Test
    fun `filled only when every visible box holds a word`() {
        var entry = RecoveryPhraseEntry.fromPhrase(phrase12)
        assertTrue(entry.isFilled)
        entry = entry.withWordCount(24)
        assertFalse(entry.isFilled)
    }

    /** A phrase pasted after or before letters already in the box arrives joined to them. */
    @Test
    fun `a paste beside letters in the box drops them`() {
        for (pasted in listOf("ab$phrase12", "${phrase12}ab")) {
            val typed = RecoveryPhraseEntry().enter("ab", at = 0)
            assertEquals(RecoveryPhraseEntry.Focus.Stay, typed.focus)
            val result = typed.entry.enter(pasted, at = 0)
            assertEquals(RecoveryPhraseEntry.Focus.Done, result.focus)
            assertEquals(phrase12, result.entry.phrase)
        }
    }

    @Test
    fun `letters that join into a list word are kept`() {
        // "ex" before a pasted "act ..." makes "exact", itself a list word, so nothing is trimmed.
        val typed = RecoveryPhraseEntry().enter("ex", at = 0).entry
        val pasted = "exact " + List(11) { "abandon" }.joinToString(" ")
        assertEquals("exact", typed.enter(pasted, at = 0).entry.words[0])
    }
}
