package com.stablechannels.app.ui.stan

import com.stablechannels.app.services.StanModelAsset
import com.stablechannels.app.util.toHex
import java.io.File
import java.io.IOException
import java.security.MessageDigest
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Job
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class StanModelAssetTest {
    @get:Rule val files = TemporaryFolder()

    private val input = "small test model".toByteArray()
    private val digest = MessageDigest.getInstance("SHA-256").digest(input).toHex()
    private val model = StanModelAsset(digest)

    @Test
    fun verifiedCopySurvivesRestartAndCanBeRepaired() {
        val folder = File(files.root, "stan")
        val path = model.path(folder, Job()) { input.inputStream() }
        val file = File(path)
        assertEquals("stan-$digest.gguf", file.name)
        assertArrayEquals(input, file.readBytes())
        assertEquals(path, model.path(folder, Job()) { error("unexpected second copy") })
        val restarted = StanModelAsset(digest)
        assertEquals(path, restarted.path(folder, Job()) { error("unexpected copy on relaunch") })
        file.writeText("truncated")
        assertEquals(path, restarted.path(folder, Job()) { input.inputStream() })
        assertArrayEquals(input, file.readBytes())
    }

    @Test
    fun invalidOrUnavailableAssetFallsBackWithoutPublishing() {
        assertEquals("", model.path(files.root, Job()) { "wrong bytes".byteInputStream() })
        assertEquals("", model.path(files.root, Job()) { throw IOException("unavailable") })
        assertTrue(files.root.listFiles()!!.isEmpty())
    }

    @Test
    fun cancellationNeverPublishesPartialBytes() {
        val job = Job()
        assertThrows(CancellationException::class.java) {
            model.path(files.root, job) {
                job.cancel()
                input.inputStream()
            }
        }
        assertTrue(files.root.listFiles()!!.isEmpty())
    }
}
