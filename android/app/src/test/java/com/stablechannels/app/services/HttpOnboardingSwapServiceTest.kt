package com.stablechannels.app.services

import okhttp3.OkHttpClient
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import org.json.JSONObject
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class HttpOnboardingSwapServiceTest {
    private lateinit var server: MockWebServer
    private val signed = mutableListOf<String>()
    private lateinit var service: HttpOnboardingSwapService

    private val attempt =
        """{"payment_hash":"ab12","pay_in_asset":"USDT_TRON","coin":"USDT","network":"Tron",
            "amount_msat":30000000,"provider_order_id":"ORD7Q2","deposit_address":"TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t",
            "deposit_amount":"9.81","deposit_memo":null,"deposit_risk":"asset_only",
            "network_warning_title":"t","network_warning":"w","provider_state":"awaiting_deposit",
            "state_reason":null,"expires_at":1800000600,"settled":false,"refund_address":null}"""

    @Before
    fun setUp() {
        server = MockWebServer()
        server.start()
        service =
            HttpOnboardingSwapService(
                baseUrl = server.url("/api/onboarding-swap").toString(),
                client = OkHttpClient(),
                sign = { bytes ->
                    signed += String(bytes, Charsets.UTF_8)
                    "zbase32sig"
                },
                nowSecs = { 1717000000 },
            )
    }

    @After
    fun tearDown() {
        server.shutdown()
    }

    @Test
    fun createSignsCanonicalBytesAndSendsTheServerBody() {
        server.enqueue(MockResponse().setBody(attempt))
        val result = service.create("02ab", "lnbc1test", "ab12", "USDT_TRON")
        assertEquals("9.81", result.depositAmount)

        val request = server.takeRequest()
        assertEquals("/api/onboarding-swap/create", request.path)
        val body = JSONObject(request.body.readUtf8())
        assertEquals("02ab", body.getString("node_id"))
        assertEquals("lnbc1test", body.getString("bolt11"))
        assertEquals("USDT_TRON", body.getString("pay_in_asset"))
        assertEquals(1717000000L, body.getLong("ts"))
        assertEquals("zbase32sig", body.getString("signature"))
        assertEquals(
            listOf(
                """{"type":"ONBOARDING_SWAP_V1","action":"create","node_id":"02ab","payment_hash":"ab12","pay_in_asset":"USDT_TRON","refund_address":"","ts":1717000000}"""
            ),
            signed,
        )
    }

    @Test
    fun refundSignsTheAddressAndSettledIsUnsigned() {
        server.enqueue(MockResponse().setBody(attempt))
        server.enqueue(MockResponse().setBody("""{"ok":true,"payment_hash":"ab12"}"""))
        service.refund("02ab", "ab12", "TXYZ")
        service.settled("ab12", "07".repeat(32))

        val refund = JSONObject(server.takeRequest().body.readUtf8())
        assertEquals("TXYZ", refund.getString("refund_address"))
        assertTrue(signed.single().contains("\"action\":\"refund\""))
        assertTrue(signed.single().contains("\"refund_address\":\"TXYZ\""))

        val settled = server.takeRequest()
        assertEquals("/api/onboarding-swap/settled", settled.path)
        val settledBody = JSONObject(settled.body.readUtf8())
        assertEquals("07".repeat(32), settledBody.getString("preimage"))
        assertTrue(!settledBody.has("signature"))
    }

    @Test
    fun httpErrorsBecomeTypedErrors() {
        server.enqueue(
            MockResponse().setResponseCode(401).setBody("""{"error":"invalid signature"}""")
        )
        try {
            service.status("02ab", "ab12")
            fail("expected BadSignature")
        } catch (e: OnboardingSwapError.BadSignature) {
            assertTrue(e.message!!.contains("date and time"))
        }

        server.enqueue(MockResponse().setResponseCode(429).setBody("""{"error":"slow down"}"""))
        try {
            service.options()
            fail("expected RateLimited")
        } catch (e: OnboardingSwapError.RateLimited) {
            assertEquals("slow down", e.detail)
        }
    }

    @Test
    fun unreachableServerIsANetworkError() {
        server.shutdown()
        try {
            service.options()
            fail("expected Network")
        } catch (e: OnboardingSwapError.Network) {
            assertTrue(e.message!!.contains("connection"))
        }
    }
}
