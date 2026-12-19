package com.stablechannels.app.services

import com.stablechannels.app.util.toHex
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import java.nio.file.Files
import java.nio.file.StandardCopyOption
import java.security.MessageDigest
import kotlinx.coroutines.Job
import kotlinx.coroutines.ensureActive

/** llama.cpp needs a real file it can map. Only publish a fully verified, versioned asset. */
internal class StanModelAsset(private val digest: String) {
    private data class Verified(val file: File, val size: Long, val modified: Long)

    private var verified: Verified? = null

    /** Called on the worker dispatcher, once the local router has requested generation. */
    @Synchronized
    fun path(directory: File, job: Job, openAsset: () -> InputStream): String {
        job.ensureActive()
        val model = File(directory, "stan-$digest.gguf")
        val temporary = File(directory, "stan.gguf.part")
        try {
            if (model.isFile) {
                val current = Verified(model, model.length(), model.lastModified())
                if (current == verified || model.inputStream().use { matches(it, job) }) {
                    verified = current
                    return model.absolutePath
                }
            }

            if (!directory.isDirectory && !directory.mkdirs()) return ""
            openAsset().use { source ->
                temporary.outputStream().use { output ->
                    if (!matches(source, job, output)) return ""
                    output.fd.sync()
                }
            }
            job.ensureActive()
            Files.move(
                temporary.toPath(),
                model.toPath(),
                StandardCopyOption.ATOMIC_MOVE,
                StandardCopyOption.REPLACE_EXISTING,
            )
            verified = Verified(model, model.length(), model.lastModified())
            return model.absolutePath
        } catch (_: IOException) {
            // Includes insufficient storage and builds where the optional asset is absent.
            return ""
        } catch (_: SecurityException) {
            return ""
        } finally {
            temporary.delete()
        }
    }

    private fun matches(input: InputStream, job: Job, output: OutputStream? = null): Boolean {
        val hash = MessageDigest.getInstance("SHA-256")
        val buffer = ByteArray(128 * 1024)
        while (true) {
            job.ensureActive()
            val count = input.read(buffer)
            if (count == -1) break
            hash.update(buffer, 0, count)
            output?.write(buffer, 0, count)
        }
        return hash.digest().toHex() == digest
    }
}
