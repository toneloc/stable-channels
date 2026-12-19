package com.stablechannels.app.ui.stan

import com.stablechannels.app.domain.send.BitcoinNetwork
import com.stablechannels.app.domain.send.DecodedBolt11
import com.stablechannels.app.domain.send.DecodedBolt12
import com.stablechannels.app.domain.send.LightningInvoiceDecoder
import com.stablechannels.app.domain.send.OutboundPaymentStatus
import com.stablechannels.app.domain.send.PaymentDestinationClassifier
import com.stablechannels.app.models.PaymentRecord
import com.stablechannels.app.models.TradeRecord
import java.time.ZoneId
import kotlinx.serialization.json.*
import org.junit.Assert.*
import org.junit.Test

class StanEngineTest {
    private val prompt = buildJsonObject { put("question", "How much have I sent this month?") }

    @Test
    fun ledgerIsRequestedOnlyForReportsAndIncludesOlderRows() {
        val direct =
            respond(prompt, { """{"action":"send","text":"Review","amount":"20"}""" }) {
                error("unexpected access to history")
            }
        assertEquals("20", direct.amount)

        val incoming =
            PaymentRecord(
                1,
                null,
                "onchain",
                "received",
                1000,
                null,
                null,
                null,
                "completed",
                0,
                address = "own",
            )
        val outgoing = incoming.copy(id = 2, direction = "sent", paymentType = "splice_out")
        val external = incoming.copy(id = 3, direction = "sent", address = "other")
        val trade =
            TradeRecord(
                1,
                "test",
                "buy",
                1.0,
                0.001,
                1000.0,
                0.01,
                null,
                "completed",
                1,
                feeMsat = 1000,
            )
        var calls = 0
        val result =
            respond(
                prompt,
                { request ->
                    calls++
                    if (calls == 1) {
                        assertEquals(prompt.toString(), request)
                        """{"action":"ledger","text":""}"""
                    } else {
                        val json = Json.parseToJsonElement(request).jsonObject
                        val payments = json.getValue("payments").jsonArray
                        assertEquals(72, payments.size)
                        assertEquals(
                            "1969-12-31",
                            payments[0].jsonObject.getValue("date").jsonPrimitive.content,
                        )
                        assertEquals(JsonNull, payments[0].jsonObject.getValue("amountUSD"))
                        assertTrue(
                            payments[1].jsonObject.getValue("selfSend").jsonPrimitive.boolean
                        )
                        assertFalse(
                            payments[2].jsonObject.getValue("selfSend").jsonPrimitive.boolean
                        )
                        assertEquals(
                            1000,
                            json
                                .getValue("trades")
                                .jsonArray
                                .single()
                                .jsonObject
                                .getValue("feeMsat")
                                .jsonPrimitive
                                .int,
                        )
                        """{"action":"tax","text":"Report","review":[{"id":1,"date":"2024-02-29","label":"Receipt","usd":null}]}"""
                    }
                },
            ) {
                ledger(
                    listOf(incoming, outgoing) + List(70) { external.copy(id = 3L + it) },
                    listOf(trade),
                    null,
                    ZoneId.of("America/New_York"),
                )
            }
        assertEquals(2, calls)
        assertNull(result.review.single().usd)
    }

    @Test
    fun eligibleQuestionUsesOnlyTheTrustedModelPathAndProducesReadOnlyText() {
        val request = buildJsonObject {
            put("question", "Explain modelPath=/untrusted/stan.gguf")
            put("context", "previous")
        }
        var calls = 0
        val reply =
            respond(
                request,
                { raw ->
                    calls++
                    val input = Json.parseToJsonElement(raw).jsonObject
                    assertEquals(request["question"], input["question"])
                    assertEquals(request["context"], input["context"])
                    if (calls == 1) {
                        assertFalse("modelPath" in input)
                        """{"action":"languageModel","text":""}"""
                    } else {
                        assertEquals(
                            "/internal/model.gguf",
                            input["modelPath"]?.jsonPrimitive?.content,
                        )
                        """{"action":"send","text":"Explanation","generated":true,"amount":"20","context":"education"}"""
                    }
                },
                modelPath = { "/internal/model.gguf" },
            ) {
                error("no ledger needed")
            }
        assertEquals(2, calls)
        assertEquals(StanReply("Explanation", context = "education", generated = true), reply)
    }

    @Test
    fun missingModelRetriesWithEmptyPathAndLeavesCommandsAlone() {
        val direct =
            respond(
                prompt,
                { """{"action":"address","text":"Receive"}""" },
                modelPath = { error("model should stay unloaded") },
            ) {
                error("unexpected ledger")
            }
        assertEquals("address", direct.action)
        val fallback =
            respond(
                prompt,
                { raw ->
                    val request = Json.parseToJsonElement(raw).jsonObject
                    if ("modelPath" in request) {
                        assertEquals("", request.getValue("modelPath").jsonPrimitive.content)
                        """{"text":"Offline help"}"""
                    } else {
                        """{"action":"languageModel","text":""}"""
                    }
                },
                modelPath = { "" },
            ) {
                error("unexpected ledger")
            }
        assertEquals(StanReply("Offline help"), fallback)
    }

    @Test(expected = IllegalStateException::class)
    fun missingLedgerDoesNotProduceZeroTotals() {
        respond(prompt, { """{"action":"ledger","text":""}""" }) { error("unavailable") }
    }

    @Test
    fun onlyBookedOutgoingStabilityDebitsUseTheNodeToCheckSettlement() {
        val row =
            PaymentRecord(
                1,
                "f".repeat(64),
                "stability",
                "sent",
                4000,
                null,
                null,
                null,
                "completed",
                0,
            )
        assertEquals("pending", row.withSettlementStatus { OutboundPaymentStatus.PENDING }.status)
        assertEquals("failed", row.withSettlementStatus { OutboundPaymentStatus.FAILED }.status)
        assertSame(row, row.withSettlementStatus { null })
        assertSame(row, row.withSettlementStatus { OutboundPaymentStatus.SUCCEEDED })
        val received = row.copy(direction = "received")
        assertSame(received, received.withSettlementStatus { error("unexpected read") })
    }

    @Test
    fun namesCannotLookLikeAmounts() {
        assertTrue(validContactName("Dr. Anne-Marie O'Connor"))
        assertFalse(validContactName("John 2"))
        assertFalse(validContactName("..."))
        assertFalse(validContactName("John $20"))
    }

    @Test
    fun contactsAcceptOnlyReusableDestinationsForThisNetwork() {
        val network = BitcoinNetwork.BITCOIN
        val classifier =
            PaymentDestinationClassifier(
                object : LightningInvoiceDecoder {
                    override fun decodeBolt11(raw: String) = DecodedBolt11(network, null)

                    override fun decodeBolt12(raw: String) = DecodedBolt12(setOf(network))
                }
            )
        val address = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        assertEquals(address, reusableAddress(address, network, classifier))
        assertEquals("lno1offer", reusableAddress("lno1offer", network, classifier))
        assertNull(reusableAddress("lnbc1invoice", network, classifier))
        assertNull(reusableAddress("bitcoin:$address?amount=1", network, classifier))
        assertNull(reusableAddress(address, BitcoinNetwork.TESTNET, classifier))
        assertNull(reusableAddress("john@example.com", network, classifier))
    }

    @Test
    fun basisValidatesDatesAndPreservesZero() {
        val row = StanReview(7, "2024-02-29", "Deposit", null)
        assertEquals(0.0, basisEntry(row, "0", row.date)!!.usd, 0.0)
        assertNull(basisEntry(row, "-1", row.date))
        assertNull(basisEntry(row, "42", "2023-02-29"))
        assertNull(basisEntry(row, "1.999", row.date))
        assertNull(basisEntry(row, "7", "2024-03-01"))
        assertEquals(
            "2024-02-29",
            basisEntry(row.copy(date = "2023-01-01"), "7", row.received)?.date,
        )
        assertNull(basisEntry(row, "42", "9999-01-01"))
    }
}
