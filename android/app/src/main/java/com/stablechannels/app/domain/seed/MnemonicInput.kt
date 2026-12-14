package com.stablechannels.app.domain.seed

import fr.acinq.bitcoin.MnemonicCode

/** Typed recovery phrase parsing, BIP39 wordlist lookup, and checksum validation. */
object MnemonicInput {
    const val WORD_COUNT_12 = 12
    const val WORD_COUNT_24 = 24

    private val WHITESPACE = "\\s+".toRegex()

    /** The 2048 BIP39 English words, in alphabetical order. */
    val bip39Words: List<String>
        get() = MnemonicCode.englishWordlist

    private val bip39WordSet: Set<String> by lazy { bip39Words.toHashSet() }

    fun parse(input: String): List<String> =
        input.trim().lowercase().split(WHITESPACE).filter { it.isNotEmpty() }

    fun format(input: String): String = parse(input).joinToString(" ")

    /** How many word cells to show: 12 until the phrase grows past 12 words. */
    fun detectWordCount(input: String): Int =
        if (parse(input).size <= WORD_COUNT_12) WORD_COUNT_12 else WORD_COUNT_24

    fun isValidWordCount(input: String): Boolean = isValidWordCount(parse(input).size)

    fun isValidWordCount(count: Int): Boolean = count == WORD_COUNT_12 || count == WORD_COUNT_24

    fun isBIP39Word(word: String): Boolean = word in bip39WordSet

    /** Whether the phrase is 12 or 24 BIP39 English words with a valid checksum. */
    fun isValidBIP39(mnemonic: String): Boolean {
        val words = parse(mnemonic)
        return isValidWordCount(words.size) &&
            runCatching { MnemonicCode.validate(words) }.isSuccess
    }

    fun hasValidCharacterFormat(input: String): Boolean {
        val words = parse(input)
        return words.isNotEmpty() && words.all { word -> word.all { it in 'a'..'z' } }
    }

    fun toFields(words: List<String>): List<String> =
        List(WORD_COUNT_24) { words.getOrElse(it) { "" } }

    fun fromFields(fields: List<String>): String =
        fields.filter { it.isNotEmpty() }.joinToString(" ")

    fun isComplete(fields: List<String>): Boolean =
        isValidWordCount(fields.count { it.isNotEmpty() })
}
