package com.stablechannels.app.ui.settings

import com.stablechannels.app.domain.seed.RecoveryPhraseEntry
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

private val PHRASE = List(11) { "abandon" }.joinToString(" ") + " about"
private val PHRASE_24 = List(23) { "abandon" }.joinToString(" ") + " art"
private val OTHER_PHRASE = List(11) { "zoo" }.joinToString(" ") + " wrong"

class RestoreFlowTest {

    private fun checking(): Pair<RestoreFlow, RestoreCheck> {
        val flow = RestoreFlow { true }
        flow.open()
        flow.onWordChanged(0, PHRASE)
        return flow to flow.startCheck()!!
    }

    @Test
    fun `leaving the app during the channel check clears the phrase and opens no warning`() {
        val (flow, check) = checking()
        flow.onBackground()
        assertEquals(RecoveryPhraseEntry(), flow.entry)
        assertFalse(flow.isOpen)
        assertFalse(flow.isBusy)

        assertNull(flow.onChecked(check, channelExists = true))
        assertNull(flow.warning)
        assertNull(flow.onChecked(check, channelExists = false))
    }

    @Test
    fun `a check that ends in the foreground warns or restores`() {
        val (flow, check) = checking()
        assertNull(flow.onChecked(check, channelExists = true))
        assertEquals(RestoreWarning.OPEN_CHANNEL, flow.warning)
        assertEquals(PHRASE, flow.confirmWarning())

        val (other, otherCheck) = checking()
        assertEquals(otherCheck.phrase, other.onChecked(otherCheck, channelExists = false))
        assertNull(other.onChecked(otherCheck, channelExists = false))
    }

    @Test
    fun `leaving the app closes an open warning and its phrase`() {
        val (flow, check) = checking()
        flow.onChecked(check, channelExists = null)
        assertEquals(RestoreWarning.UNVERIFIED, flow.warning)
        flow.onBackground()
        assertNull(flow.warning)
        assertNull(flow.confirmWarning())
    }

    @Test
    fun `a restore already applying keeps its dialog but drops the phrase`() {
        val (flow, check) = checking()
        assertTrue(flow.startApply(check.phrase))
        flow.onBackground()
        assertEquals(RecoveryPhraseEntry(), flow.entry)
        assertTrue(flow.isOpen)
        assertTrue(flow.isBusy)
        assertFalse(flow.startApply(check.phrase))
    }

    @Test
    fun `cancel or back while a restore applies keeps the sheet open`() {
        val (flow, check) = checking()
        assertTrue(flow.startApply(check.phrase))
        flow.close()
        assertTrue(flow.isOpen)
        assertTrue(flow.isBusy)
    }

    @Test
    fun `a restore that finishes after the app was left closes its dialog`() {
        val (flow, check) = checking()
        assertTrue(flow.startApply(check.phrase))
        flow.onBackground()
        flow.onApplied()
        assertFalse(flow.isOpen)
        assertFalse(flow.isBusy)
    }

    @Test
    fun `a blank phrase never starts a restore`() {
        val flow = RestoreFlow { true }
        assertFalse(flow.startApply(""))
        assertFalse(flow.startApply("   "))
        assertFalse(flow.isBusy)
    }

    @Test
    fun `only 12 or 24 filled boxes start the check`() {
        val flow = RestoreFlow { true }
        flow.onWordChanged(0, "abandon")
        flow.onWordChanged(1, "about")
        assertNull(flow.startCheck())
        assertEquals("Enter a recovery phrase with 12 or 24 words.", flow.error)
        assertFalse(flow.isBusy)
    }

    @Test
    fun `a phrase that fails BIP39 stops at a clear error before the channel check`() {
        val flow = RestoreFlow { it != PHRASE }
        flow.onWordChanged(0, PHRASE)
        assertNull(flow.startCheck())
        assertEquals(
            "This recovery phrase is not valid. Check the words and their order against your backup.",
            flow.error,
        )
        assertFalse(flow.isBusy)
        assertNull(flow.warning)
    }

    @Test
    fun `editing cells updates the entry and keeps the other cells`() {
        val flow = RestoreFlow { true }
        flow.onWordChanged(0, "abandon")
        flow.onWordChanged(2, " about\n")
        assertEquals(listOf("abandon", "", "about"), flow.entry.words.take(3))
    }

    @Test
    fun `a phrase pasted into one cell spreads across the cells from there`() {
        val flow = RestoreFlow { true }
        flow.onWordChanged(0, "zoo")
        flow.onWordChanged(1, " Abandon ability\nable ")
        assertEquals(listOf("zoo", "abandon", "ability", "able", ""), flow.entry.words.take(5))

        flow.onWordChanged(0, PHRASE)
        assertEquals(PHRASE, flow.phrase)
        assertEquals(12, flow.entry.words.count { it.isNotEmpty() })
    }

    @Test
    fun `a numbered paste fills the boxes with just the words`() {
        val flow = RestoreFlow { true }
        flow.onWordChanged(
            0,
            PHRASE.split(" ").mapIndexed { i, w -> "${i + 1}. $w" }.joinToString(" "),
        )
        assertTrue(flow.canRestore)
        assertEquals(PHRASE, flow.phrase)
        assertNull(flow.inputNote)
    }

    @Test
    fun `pasting more than 24 words keeps restore off and shows word count error`() {
        val flow = RestoreFlow { true }
        flow.onWordChanged(0, "zoo $PHRASE_24")
        assertFalse(flow.canRestore)
        assertEquals("Enter a recovery phrase with 12 or 24 words.", flow.inputNote)
    }

    @Test
    fun `hidden words past 12 keep restore off and explain why`() {
        val flow = RestoreFlow { true }
        flow.onWordChanged(0, PHRASE_24)
        flow.onWordCountChanged(12)
        assertFalse(flow.canRestore)
        assertEquals(
            "Words 13 to 24 are filled. Switch to 24 words to restore.",
            flow.inputNote,
        )
        flow.onWordCountChanged(24)
        assertTrue(flow.canRestore)
        assertNull(flow.inputNote)
    }

    @Test
    fun `restore is allowed only with valid BIP39 words, checksum, and nothing running`() {
        val flow = RestoreFlow()
        flow.onWordChanged(0, "abandon")
        assertFalse(flow.canRestore)

        val badChecksum = List(12) { "abandon" }.joinToString(" ")
        flow.onWordChanged(0, badChecksum)
        assertFalse(flow.canRestore)

        flow.onWordChanged(0, PHRASE)
        assertTrue(flow.canRestore)

        flow.startCheck()
        assertFalse(flow.canRestore)
    }

    @Test
    fun `the check uses the normalized phrase and still matches it`() {
        val flow = RestoreFlow { true }
        flow.onWordChanged(0, "  " + PHRASE.uppercase().replace(" ", "\n "))
        val check = flow.startCheck()!!
        assertEquals(PHRASE, check.phrase)
        assertEquals(PHRASE, flow.onChecked(check, channelExists = false))
    }

    @Test
    fun `leaving the app or closing clears the word cells`() {
        val flow = RestoreFlow { true }
        flow.open()
        flow.onWordChanged(0, PHRASE)
        flow.onBackground()
        assertEquals(RecoveryPhraseEntry(), flow.entry)

        flow.open()
        flow.onWordChanged(0, "abandon")
        flow.close()
        assertEquals(RecoveryPhraseEntry(), flow.entry)
    }

    /** Check A, leave the app, come back with the same phrase and start check B. */
    private fun restartedWithSamePhrase(): Triple<RestoreFlow, RestoreCheck, RestoreCheck> {
        val (flow, checkA) = checking()
        flow.onBackground()
        flow.open()
        flow.onWordChanged(0, PHRASE)
        return Triple(flow, checkA, flow.startCheck()!!)
    }

    @Test
    fun `an old check answering no channel leaves the newer check for the same phrase alone`() {
        val (flow, checkA, checkB) = restartedWithSamePhrase()

        assertNull(flow.onChecked(checkA, channelExists = false))
        assertNull(flow.warning)
        assertTrue(flow.isBusy)

        assertNull(flow.onChecked(checkB, channelExists = true))
        assertEquals(RestoreWarning.OPEN_CHANNEL, flow.warning)
        assertFalse(flow.isBusy)
    }

    @Test
    fun `an old check answering open channel leaves the newer check for the same phrase alone`() {
        val (flow, checkA, checkB) = restartedWithSamePhrase()

        assertNull(flow.onChecked(checkA, channelExists = true))
        assertNull(flow.warning)
        assertTrue(flow.isBusy)

        assertEquals(PHRASE, flow.onChecked(checkB, channelExists = false))
        assertNull(flow.warning)
        assertFalse(flow.isBusy)
    }

    @Test
    fun `restore anyway restores the phrase that was checked, not one edited after`() {
        val (flow, check) = checking()
        assertNull(flow.onChecked(check, channelExists = true))

        flow.onWordChanged(0, OTHER_PHRASE)

        assertEquals(PHRASE, flow.confirmWarning())
    }

    @Test
    fun `a second tap while a check runs starts nothing and keeps the first check`() {
        val (flow, check) = checking()

        assertNull(flow.startCheck())
        assertNull(flow.error)

        assertEquals(PHRASE, flow.onChecked(check, channelExists = false))
    }

    @Test
    fun `a check whose phrase was edited ends without restoring or warning`() {
        val (flow, check) = checking()
        flow.onWordChanged(0, OTHER_PHRASE)

        assertNull(flow.onChecked(check, channelExists = false))
        assertNull(flow.warning)
        assertFalse(flow.isBusy)
    }

    @Test
    fun `only a check that opens a warning reports it`() {
        val (flow, checkA, checkB) = restartedWithSamePhrase()
        val warned = mutableListOf<RestoreWarning>()

        assertNull(flow.onChecked(checkA, channelExists = true) { warned += it })
        assertEquals(emptyList<RestoreWarning>(), warned)

        assertNull(flow.onChecked(checkB, channelExists = true) { warned += it })
        assertEquals(listOf(RestoreWarning.OPEN_CHANNEL), warned)
    }

    @Test
    fun `a restore or an unverified check reports only the warning it opens`() {
        val warned = mutableListOf<RestoreWarning>()
        val (restoring, check) = checking()
        assertEquals(PHRASE, restoring.onChecked(check, channelExists = false) { warned += it })
        assertEquals(emptyList<RestoreWarning>(), warned)

        val (unverified, other) = checking()
        assertNull(unverified.onChecked(other, channelExists = null) { warned += it })
        assertEquals(listOf(RestoreWarning.UNVERIFIED), warned)
    }
}
