package com.stablechannels.app.ui.transfer

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class PhotoImportStateTest {
    @Test
    fun failureRemainsVisibleAfterLoadingEnds() {
        val active = PhotoImportState().begin()
        val failed = active.fail(active.id, "No QR code").finish(active.id)

        assertFalse(failed.loading)
        assertEquals("No QR code", failed.error)
    }

    @Test
    fun typingOrScanningClearsTheOldFailureAndInvalidatesTheImport() {
        val active = PhotoImportState().begin()
        val replaced = active.fail(active.id, "Old error").replace()

        assertNull(replaced.fail(active.id, "Late error").error)
        assertFalse(replaced.loading)
    }

    @Test
    fun newerImportClearsTheErrorAndIgnoresOldCompletion() {
        val first = PhotoImportState().begin()
        val second = first.fail(first.id, "Old error").begin()

        assertNull(second.error)
        assertEquals(second, second.fail(first.id, "Late error").finish(first.id))
        assertTrue(second.loading)
    }

    @Test
    fun successfulImportEndsWithoutShowingAnError() {
        val active = PhotoImportState().begin()
        val finished = active.finish(active.id)

        assertFalse(finished.loading)
        assertNull(finished.error)
    }
}
