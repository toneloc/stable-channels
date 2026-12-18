package com.stablechannels.app.services

import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class OnboardingSwapProtocolTest {

    @Test
    fun signedPayloadMatchesRustVectorByteForByte() {
        // server/stable-channels-lsp/src/messages.rs onboarding_swap_bytes_are_canonical
        val expected =
            """{"type":"ONBOARDING_SWAP_V1","action":"create","node_id":"02ab","payment_hash":"ff00","pay_in_asset":"USDT_TRON","refund_address":"","ts":1717000000}"""
        val actual =
            OnboardingSwapProtocol.signedPayload(
                "create",
                "02ab",
                "ff00",
                "USDT_TRON",
                "",
                1717000000,
            )
        assertEquals(expected, actual)
        assertEquals(
            expected.toByteArray(Charsets.UTF_8).toList(),
            actual.toByteArray(Charsets.UTF_8).toList(),
        )
    }

    @Test
    fun refundAddressIsPartOfTheSignedBytes() {
        val payload =
            OnboardingSwapProtocol.signedPayload(
                "refund",
                "02ab",
                "ff00",
                "",
                "TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t",
                1717000000,
            )
        assertTrue(payload.contains("\"refund_address\":\"TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t\""))
        assertTrue(payload.contains("\"action\":\"refund\""))
    }

    @Test
    fun quotingFollowsSerdeJson() {
        // serde_json escapes only " \ and control characters; '/' and non-ASCII stay literal.
        assertEquals("\"a\\\"b\\\\c\"", OnboardingSwapProtocol.quote("a\"b\\c"))
        assertEquals("\"\\n\\t\\u0001\"", OnboardingSwapProtocol.quote("\n\t\u0001"))
        assertEquals("\"a/b é\"", OnboardingSwapProtocol.quote("a/b é"))
    }

    private fun attemptJson(state: String) =
        JSONObject(
            """
            {"payment_hash":"ab12","pay_in_asset":"USDT_TRON","coin":"USDT","network":"Tron",
             "amount_msat":30000000,"provider_order_id":"ORD7Q2","deposit_address":"TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t",
             "deposit_amount":"9.81","deposit_memo":null,"deposit_risk":"asset_only",
             "network_warning_title":"Wrong currency or network = lost funds",
             "network_warning":"Be sure you are sending exactly 9.81 USDT on the Tron network.",
             "provider_state":"$state","state_reason":null,"expires_at":1800000600,
             "settled":false,"refund_address":null}
            """
        )

    @Test
    fun parsesEveryServerState() {
        val wires =
            listOf(
                "awaiting_deposit",
                "confirming",
                "exchanging",
                "paying_invoice",
                "completed",
                "expired",
                "refund_required",
                "refund_pending",
                "refunded",
                "attention",
                "failed",
            )
        for (wire in wires) {
            val attempt = OnboardingSwapProtocol.parseAttempt(attemptJson(wire))
            assertEquals(wire, attempt.state.wire)
        }
        assertEquals(
            SwapState.UNKNOWN,
            OnboardingSwapProtocol.parseAttempt(attemptJson("new_thing")).state,
        )
        assertFalse(SwapState.COMPLETED.isTerminal)
        assertTrue(SwapState.REFUNDED.isTerminal)
    }

    @Test
    fun parsesAttemptFieldsAndNulls() {
        val attempt = OnboardingSwapProtocol.parseAttempt(attemptJson("awaiting_deposit"))
        assertEquals("9.81", attempt.depositAmount)
        assertEquals(DepositRisk.ASSET_ONLY, attempt.depositRisk)
        assertEquals(30_000_000L, attempt.amountMsat)
        assertEquals("ORD7Q2", attempt.providerOrderId)
        assertNull(attempt.depositMemo)
        assertNull(attempt.stateReason)
        assertNull(attempt.refundAddress)
        assertNull(attempt.fee)

        val withExtras =
            attemptJson("refund_required")
                .put("state_reason", "underpaid")
                .put("deposit_memo", "48213")
                .put("fee", JSONObject().put("pay_in_usd", "10.21").put("payout_usd", "9.80"))
        val parsed = OnboardingSwapProtocol.parseAttempt(withExtras)
        assertEquals("underpaid", parsed.stateReason)
        assertEquals("48213", parsed.depositMemo)
        assertEquals(SwapFee("10.21", "9.80"), parsed.fee)
    }

    @Test
    fun parsesOptions() {
        val json =
            JSONObject(
                """
                {"enabled":true,"rails":[
                  {"asset":"USDT_TRON","coin":"USDT","network":"Tron","deposit_risk":"asset_only","min_msat":10611000,"max_msat":983382000},
                  {"asset":"USDC_ETH","coin":"USDC","network":"Ethereum","deposit_risk":"chain_ambiguous","min_msat":22401000,"max_msat":982578000}]}
                """
            )
        val options = OnboardingSwapProtocol.parseOptions(json)
        assertTrue(options.enabled)
        assertEquals(2, options.rails.size)
        assertEquals(DepositRisk.CHAIN_AMBIGUOUS, options.rails[1].depositRisk)
        assertEquals(10_611_000L, options.rails[0].minMsat)

        val disabled = OnboardingSwapProtocol.parseOptions(JSONObject("""{"enabled":false}"""))
        assertFalse(disabled.enabled)
        assertTrue(disabled.rails.isEmpty())
    }

    @Test
    fun mapsErrorStatusesToTypedErrors() {
        val badSig = OnboardingSwapProtocol.errorFor(401, """{"error":"invalid signature"}""")
        assertTrue(badSig is OnboardingSwapError.BadSignature)
        assertTrue(badSig.message!!.contains("date and time"))

        assertTrue(
            OnboardingSwapProtocol.errorFor(404, """{"error":"onboarding swaps disabled"}""")
                is OnboardingSwapError.Disabled
        )
        assertTrue(
            OnboardingSwapProtocol.errorFor(404, """{"error":"unknown swap"}""")
                is OnboardingSwapError.NotFound
        )

        val differentAddress =
            OnboardingSwapProtocol.errorFor(
                409,
                """{"error":"refund already requested to a different address","refund_address":"TXYZ"}""",
            ) as OnboardingSwapError.Conflict
        assertEquals("TXYZ", differentAddress.refundAddress)
        assertTrue(differentAddress.message!!.contains("TXYZ"))

        val support =
            OnboardingSwapProtocol.errorFor(
                409,
                """{"error":"refund already requested, contact support"}""",
            ) as OnboardingSwapError.Conflict
        assertNull(support.refundAddress)
        assertTrue(support.message!!.contains("support"))

        assertTrue(OnboardingSwapProtocol.errorFor(429, "") is OnboardingSwapError.RateLimited)
        assertTrue(
            OnboardingSwapProtocol.errorFor(502, null) is OnboardingSwapError.ProviderUnavailable
        )
        assertTrue(
            OnboardingSwapProtocol.errorFor(503, "busy") is OnboardingSwapError.ProviderUnavailable
        )

        val invalid = OnboardingSwapProtocol.errorFor(400, """{"error":"amount_too_small"}""")
        assertTrue(invalid is OnboardingSwapError.Invalid)
        assertEquals("amount_too_small", (invalid as OnboardingSwapError.Invalid).detail)
    }
}
