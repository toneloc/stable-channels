package com.stablechannels.app.services

import java.io.File
import java.nio.file.Files
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import org.json.JSONObject
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class AuditServiceTest {
    private lateinit var tempDir: File

    @Before
    fun setUp() {
        tempDir = Files.createTempDirectory("audit_test").toFile()
    }

    @After
    fun tearDown() {
        AuditService.close()
        tempDir.deleteRecursively()
    }

    @Test
    fun `formatEntry matches JSONObject structure for edge values`() {
        val data =
            mapOf(
                "str" to "quote\"and\\slash\nnewline",
                "int" to 42,
                "long" to Long.MAX_VALUE,
                "double" to 1.5,
                "bool" to true,
                "empty" to "",
                "nullVal" to null,
                "nested" to mapOf("k" to "v"),
                "list" to listOf(1, "two"),
            )
        val ts = "2026-12-12T00:00:00Z"
        val formatted = AuditService.formatEntry("TEST_EVENT", data, ts)
        assertTrue(formatted.endsWith("\n"))
        val expected =
            JSONObject()
                .apply {
                    put("ts", ts)
                    put("event", "TEST_EVENT")
                    put("data", JSONObject(data))
                }
                .toString() + "\n"
        assertEquals(expected, formatted)
    }

    @Test
    fun `lines across path switches land in order in their own files`() {
        val first = File(tempDir, "a/first.log")
        val second = File(tempDir, "b/second.log")

        AuditService.setLogPath(first.absolutePath)
        AuditService.log("ONE", mapOf("i" to 1))
        AuditService.log("TWO", mapOf("i" to 2))

        AuditService.setLogPath(second.absolutePath)
        AuditService.log("THREE", mapOf("i" to 3))

        AuditService.setLogPath(first.absolutePath)
        AuditService.log("FOUR", mapOf("i" to 4))

        val firstLines = first.readLines().map { JSONObject(it) }
        val secondLines = second.readLines().map { JSONObject(it) }
        assertEquals(listOf("ONE", "TWO", "FOUR"), firstLines.map { it.getString("event") })
        assertEquals(listOf(1, 2, 4), firstLines.map { it.getJSONObject("data").getInt("i") })
        assertEquals(listOf("THREE"), secondLines.map { it.getString("event") })
        assertEquals(listOf(3), secondLines.map { it.getJSONObject("data").getInt("i") })
    }

    @Test
    fun `concurrent writes never interleave or drop lines`() {
        val log = File(tempDir, "concurrent.log")
        AuditService.setLogPath(log.absolutePath)
        val threads = 4
        val perThread = 50
        val pool = Executors.newFixedThreadPool(threads)
        val latch = CountDownLatch(threads)
        try {
            repeat(threads) { t ->
                pool.execute {
                    try {
                        repeat(perThread) { i ->
                            AuditService.log("T$t", mapOf("seq" to i))
                        }
                    } finally {
                        latch.countDown()
                    }
                }
            }
            latch.await()
        } finally {
            pool.shutdown()
        }

        val lines = log.readLines()
        assertEquals(threads * perThread, lines.size)
        lines.forEach { line ->
            val obj = JSONObject(line)
            assertTrue(obj.has("ts"))
            assertTrue(obj.has("event"))
            assertTrue(obj.has("data"))
        }
    }
}
