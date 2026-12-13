package com.stablechannels.app.domain.seed

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class FailedRestoreTest {
    @Test
    fun `a restore that fails over no wallet removes what it saved`() {
        assertTrue(FailedRestore.removesSavedWallet(hadWallet = false, isNodeRunning = false))
    }

    @Test
    fun `a restore that fails over an existing wallet keeps what is on disk`() {
        assertFalse(FailedRestore.removesSavedWallet(hadWallet = true, isNodeRunning = false))
    }

    @Test
    fun `a node still running on the saved seed keeps it`() {
        assertFalse(FailedRestore.removesSavedWallet(hadWallet = false, isNodeRunning = true))
        assertFalse(FailedRestore.removesSavedWallet(hadWallet = true, isNodeRunning = true))
    }
}
