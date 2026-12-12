package com.stablechannels.app

import com.stablechannels.app.services.AuditService
import com.stablechannels.app.util.Constants
import java.io.File
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/** The restore guard logs before any wallet starts, on a first-launch restore from the intro. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class AuditLogPathTest {
    @Test
    fun `a restore guard event logged before any wallet starts is kept`() {
        AuditService::class
            .java
            .getDeclaredField("logFile")
            .apply { isAccessible = true }
            .set(null, null)
        val app = RuntimeEnvironment.getApplication()

        AppState(app)
        AuditService.log("RESTORE_GUARD_UNAVAILABLE", mapOf("node_id" to "derive_failed"))

        val log = File(Constants.userDataDir(app), "audit_log.txt")
        assertTrue(log.exists() && log.readText().contains("RESTORE_GUARD_UNAVAILABLE"))
    }
}
