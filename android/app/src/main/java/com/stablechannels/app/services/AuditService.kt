package com.stablechannels.app.services

import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.time.Instant
import org.json.JSONObject

object AuditService {
    private val lock = Any()
    @Volatile private var logFile: File? = null
    private var openPath: String? = null
    private var openStream: FileOutputStream? = null

    fun setLogPath(path: String) {
        synchronized(lock) {
            closeLocked()
            val file = File(path)
            file.parentFile?.mkdirs()
            logFile = file
        }
    }

    fun log(event: String, data: Map<String, Any?> = emptyMap()) {
        val file = logFile ?: return
        try {
            val line = formatEntry(event, data)
            val bytes = line.toByteArray(Charsets.UTF_8)
            synchronized(lock) {
                if (logFile?.path != file.path) return
                try {
                    streamForLocked(file).write(bytes)
                } catch (_: IOException) {
                    // The kept stream may have gone bad; one retry on a freshly opened file keeps
                    // the line.
                    closeLocked()
                    streamForLocked(file).write(bytes)
                }
            }
        } catch (_: Exception) {
            // Audit logging should never crash the app
        }
    }

    internal fun formatEntry(
        event: String,
        data: Map<String, Any?> = emptyMap(),
        ts: String = Instant.now().toString(),
    ): String {
        val entry =
            JSONObject().apply {
                put("ts", ts)
                put("event", event)
                put("data", JSONObject(data))
            }
        return entry.toString() + "\n"
    }

    internal fun close() {
        synchronized(lock) { closeLocked() }
    }

    private fun streamForLocked(file: File): FileOutputStream {
        val current = openStream
        if (current != null && openPath == file.path) return current
        closeLocked()
        file.parentFile?.mkdirs()
        return FileOutputStream(file, true).also {
            openPath = file.path
            openStream = it
        }
    }

    private fun closeLocked() {
        try {
            openStream?.close()
        } catch (_: IOException) {}
        openStream = null
        openPath = null
    }
}
