package com.stablechannels.app.services

import java.security.MessageDigest
import java.security.SecureRandom

/**
 * A keysend preimage picked before sending. A keysend's payment id is the SHA-256 of its preimage,
 * so the id can be saved before the payment leaves and matched exactly afterwards.
 */
class KeysendPreimage private constructor(bytes: ByteArray) {
    /** The preimage as ldk-node takes it: 64 lowercase hex characters. */
    val hex: String = bytes.toHex()

    /**
     * The payment id ldk-node gives this keysend: the SHA-256 of the preimage, in lowercase hex.
     */
    val paymentId: String = MessageDigest.getInstance("SHA-256").digest(bytes).toHex()

    companion object {
        private val random = SecureRandom()

        fun random(): KeysendPreimage = KeysendPreimage(ByteArray(32).also(random::nextBytes))

        internal fun of(bytes: ByteArray): KeysendPreimage {
            require(bytes.size == 32) { "A preimage is 32 bytes" }
            return KeysendPreimage(bytes.copyOf())
        }

        private fun ByteArray.toHex(): String = joinToString("") { "%02x".format(it) }
    }
}
