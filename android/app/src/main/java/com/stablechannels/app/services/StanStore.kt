package com.stablechannels.app.services

import android.content.Context
import java.io.File
import kotlinx.coroutines.Job
import kotlinx.serialization.Serializable
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json

@Serializable internal data class StanContact(val name: String, val destination: String)

@Serializable internal data class StanBasis(val id: Long, val usd: Double, val date: String)

@Serializable
internal data class StanData(
    val contacts: List<StanContact> = emptyList(),
    val basis: List<StanBasis> = emptyList(),
)

/** The wallet wipe clears these entries. Questions and replies never enter preferences. */
internal class StanStore(context: Context) {
    private val application = context.applicationContext
    private val prefs = application.getSharedPreferences("stan", Context.MODE_PRIVATE)

    private companion object {
        val model =
            StanModelAsset("bcc3af2849ad6095af57e9b5cd43775256efdc66e306acb529172f92d0c04b03")
    }

    fun modelPath(job: Job): String =
        model.path(File(application.noBackupFilesDir, "stan"), job) {
            application.assets.open("stan.gguf")
        }

    var enabled: Boolean
        get() = prefs.getBoolean("enabled", true)
        set(value) {
            prefs.edit().putBoolean("enabled", value).apply()
        }

    fun load(): StanData =
        prefs.getString("wallet", null)?.let { Json.decodeFromString<StanData>(it) } ?: StanData()

    fun save(data: StanData) {
        prefs.edit().putString("wallet", Json.encodeToString(data)).apply()
    }

    fun clearData() {
        prefs.edit().remove("wallet").apply()
    }
}
