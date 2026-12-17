package com.stablechannels.app.util

import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeoutOrNull
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class BoundedConcurrencyTest {
    @Test
    fun `limit below one runs sequentially and empty returns empty`() = runBlocking {
        assertEquals(emptyList<Int>(), emptyList<Int>().boundedConcurrentMap { it })

        val running = AtomicInteger(0)
        val peak = AtomicInteger(0)
        val results =
            listOf(1, 2, 3).boundedConcurrentMap(maxConcurrent = 0) { value ->
                val cur = running.incrementAndGet()
                peak.updateAndGet { maxOf(it, cur) }
                delay(5)
                running.decrementAndGet()
                value * 10
            }
        assertEquals(listOf(10, 20, 30), results)
        assertEquals(1, peak.get())
    }

    @Test
    fun `results preserve input order regardless of completion order`() = runBlocking {
        val delays = listOf(60L, 0L, 40L, 0L, 20L, 0L)
        val results =
            delays.boundedConcurrentMap(maxConcurrent = 4) { ms ->
                delay(ms)
                ms
            }
        assertEquals(delays, results)
    }

    @Test
    fun `never runs more than maxConcurrent transforms at once`() =
        runBlocking(Dispatchers.Default) {
            val running = AtomicInteger(0)
            val peak = AtomicInteger(0)
            val results =
                (0 until 20).toList().boundedConcurrentMap(maxConcurrent = 4) { value ->
                    val cur = running.incrementAndGet()
                    peak.updateAndGet { maxOf(it, cur) }
                    delay(10)
                    running.decrementAndGet()
                    value * 2
                }
            assertEquals((0 until 20).map { it * 2 }, results)
            assertTrue("peak concurrency was ${peak.get()}", peak.get() in 2..4)
        }

    @Test
    fun `cancelled caller still gets finished results in order and never cancelled ones`() =
        runBlocking {
            val handed = mutableListOf<Long>()
            val result =
                withTimeoutOrNull(300) {
                    listOf(5_000L, 0L, 5_000L, 10L).boundedConcurrentForEach(
                        maxConcurrent = 4,
                        transform = { ms ->
                            delay(ms)
                            ms
                        },
                    ) { _, ms ->
                        handed += ms
                    }
                }
            assertNull(result)
            assertEquals(listOf(0L, 10L), handed)
        }
}
