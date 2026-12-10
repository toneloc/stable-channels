package com.stablechannels.app.services

import android.content.Context
import java.io.File
import kotlin.io.path.createTempDirectory
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class OnboardingIntroStoreAndWalletFilesTest {

    private fun isolatedPrefs(name: String = "test_onboarding_${System.nanoTime()}") =
        RuntimeEnvironment.getApplication().getSharedPreferences(name, Context.MODE_PRIVATE)

    // Store

    @Test
    fun `store starts unfinished and not pending`() {
        val store = OnboardingIntroStore(isolatedPrefs())
        assertFalse(store.hasFinished)
        assertFalse(store.isPending)
    }

    @Test
    fun `finishing clears pending`() {
        val store = OnboardingIntroStore(isolatedPrefs())
        store.markPending()
        store.markFinished()
        assertFalse(store.isPending)
        assertTrue(store.hasFinished)
    }

    @Test
    fun `finished and pending survive relaunch`() {
        val name = "relaunch_test_${System.nanoTime()}"
        OnboardingIntroStore(isolatedPrefs(name)).markPending()
        assertTrue(OnboardingIntroStore(isolatedPrefs(name)).isPending)
        OnboardingIntroStore(isolatedPrefs(name)).markFinished()
        assertTrue(OnboardingIntroStore(isolatedPrefs(name)).hasFinished)
    }

    // Existing wallet on disk

    @Test
    fun `empty wallet folder is not a wallet`() {
        val dir = createTempDirectory().toFile()
        assertFalse(WalletFiles.exist(dir))
    }

    @Test
    fun `recovery phrase file means a wallet`() {
        val dir = createTempDirectory().toFile()
        File(dir, "seed_phrase").writeText("words")
        assertTrue(WalletFiles.exist(dir))
    }

    @Test
    fun `a wallet in the legacy folder waits to be moved`() {
        val legacy = createTempDirectory().toFile()
        val wallet = createTempDirectory().toFile()
        assertFalse(WalletFiles.awaitMove(from = legacy, to = wallet))

        File(legacy, "keys_seed").writeBytes(byteArrayOf(0x01))
        assertTrue(WalletFiles.awaitMove(from = legacy, to = wallet))

        File(wallet, "keys_seed").writeBytes(byteArrayOf(0x01))
        assertFalse(WalletFiles.awaitMove(from = legacy, to = wallet))
    }

    @Test
    fun `raw seed file of older wallets means a wallet`() {
        val dir = createTempDirectory().toFile()
        File(dir, "keys_seed").writeBytes(byteArrayOf(0x01))
        assertTrue(WalletFiles.exist(dir))
    }
}
