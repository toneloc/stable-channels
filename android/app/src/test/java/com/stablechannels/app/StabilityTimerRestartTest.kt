package com.stablechannels.app

import kotlinx.coroutines.Job
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/**
 * A restore on a running wallet starts the stability timer again. The first loop must stop, or it
 * keeps ticking where no stop can reach it.
 */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class StabilityTimerRestartTest {
    @Test
    fun `starting the stability timer again stops the loop already running`() {
        val state = AppState(RuntimeEnvironment.getApplication())
        val start =
            AppState::class.java.getDeclaredMethod("startStabilityTimer").apply {
                isAccessible = true
            }
        val job =
            AppState::class.java.getDeclaredField("stabilityJob").apply { isAccessible = true }

        start.invoke(state)
        val first = job.get(state) as Job
        start.invoke(state)
        val second = job.get(state) as Job

        assertTrue(first.isCancelled)
        assertFalse(second.isCancelled)
        second.cancel()
    }
}
