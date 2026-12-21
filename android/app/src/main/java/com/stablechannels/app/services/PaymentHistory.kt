package com.stablechannels.app.services

import org.lightningdevkit.ldknode.Node
import org.lightningdevkit.ldknode.PageToken
import org.lightningdevkit.ldknode.PaymentDetails
import org.lightningdevkit.ldknode.PaymentDetailsPage

/**
 * A complete payment-history observation. Recovery and balance guards must never treat a partial
 * page as evidence that a payment is absent. Errors propagate so their callers keep pending work.
 */
fun Node.listAllPayments(): List<PaymentDetails> = completePaymentHistory(readPage = ::listPayments)

internal fun completePaymentHistory(
    maxPages: Int = 10_000,
    readPage: (PageToken?) -> PaymentDetailsPage,
): List<PaymentDetails> {
    require(maxPages > 0)
    val payments = mutableListOf<PaymentDetails>()
    val seenTokens = mutableSetOf<String>()
    var token: PageToken? = null
    var pageCount = 0
    do {
        if (pageCount++ >= maxPages) {
            throw IllegalStateException("Payment history exceeded the page limit")
        }
        val page = readPage(token)
        payments.addAll(page.payments)
        token = page.nextPageToken
        if (token != null && !seenTokens.add(token.toString())) {
            throw IllegalStateException("Payment history pagination repeated a token")
        }
    } while (token != null)
    return payments
}
