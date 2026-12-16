package com.stablechannels.app.services

import org.junit.Assert.*
import org.junit.Test
import org.lightningdevkit.ldknode.PageToken
import org.lightningdevkit.ldknode.PaymentDetails
import org.lightningdevkit.ldknode.PaymentDetailsPage
import org.lightningdevkit.ldknode.PaymentDirection
import org.lightningdevkit.ldknode.PaymentKind
import org.lightningdevkit.ldknode.PaymentStatus
import org.mockito.Mockito

class PaymentHistoryTest {
    private fun payment(index: Int) =
        PaymentDetails(
            index.toString(16).padStart(64, '0'),
            PaymentKind.Spontaneous(index.toString(16).padStart(64, '0'), null),
            1_000UL,
            null,
            PaymentDirection.OUTBOUND,
            PaymentStatus.SUCCEEDED,
            1_000UL,
        )

    private fun token(value: String) =
        Mockito.mock(PageToken::class.java).also { Mockito.`when`(it.toString()).thenReturn(value) }

    @Test
    fun readsEveryPageIncludingTheOldestPayment() {
        val payments = (1..101).map(::payment)
        val second = token("second")
        val third = token("third")
        val requested = mutableListOf<PageToken?>()
        val actual = completePaymentHistory {
            requested.add(it)
            when (it) {
                null -> PaymentDetailsPage(payments.take(50), second)
                second -> PaymentDetailsPage(payments.drop(50).take(50), third)
                third -> PaymentDetailsPage(payments.drop(100), null)
                else -> error("Unexpected token")
            }
        }
        assertEquals(payments, actual)
        assertEquals(listOf(null, second, third), requested)
    }

    @Test
    fun failedLaterPageNeverReturnsPartialHistoryAndRetryStartsFresh() {
        val payments = (1..51).map(::payment)
        val second = token("second")
        var failing = true
        val readPage: (PageToken?) -> PaymentDetailsPage = {
            when (it) {
                null -> PaymentDetailsPage(payments.take(50), second)
                second -> {
                    if (failing) throw IllegalStateException("Store unavailable")
                    PaymentDetailsPage(payments.drop(50), null)
                }
                else -> error("Unexpected token")
            }
        }
        assertThrows(IllegalStateException::class.java) {
            completePaymentHistory(readPage = readPage)
        }
        failing = false
        assertEquals(payments, completePaymentHistory(readPage = readPage))
    }

    @Test
    fun anEmptyPageWithACursorDoesNotEndTheObservation() {
        val next = token("remaining")
        val oldest = payment(51)
        assertEquals(
            listOf(oldest),
            completePaymentHistory {
                if (it == null) PaymentDetailsPage(emptyList(), next)
                else PaymentDetailsPage(listOf(oldest), null)
            },
        )
    }

    @Test
    fun repeatedOpaqueTokenFailsInsteadOfLoopingOrReportingAbsence() {
        // Different native objects may carry the same backend cursor.
        val first = token("same-cursor")
        val repeated = token("same-cursor")
        var calls = 0
        assertThrows(IllegalStateException::class.java) {
            completePaymentHistory {
                calls++
                PaymentDetailsPage(emptyList(), if (it == null) first else repeated)
            }
        }
        assertEquals(2, calls)
    }

    @Test
    fun endlesslyAdvancingTokensFailAtTheLimitWithoutReturningPartialHistory() {
        var calls = 0
        assertThrows(IllegalStateException::class.java) {
            completePaymentHistory(maxPages = 3) {
                calls++
                PaymentDetailsPage(listOf(payment(calls)), token("page-$calls"))
            }
        }
        assertEquals(3, calls)
    }
}
