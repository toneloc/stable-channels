package com.stablechannels.app.services

import com.stablechannels.app.util.Constants
import com.stablechannels.app.util.boundedConcurrentMap

/**
 * Matches txid-less pending on-chain receive rows against the wallet's inbound transactions,
 * verifying address ownership via the block explorer with bounded concurrency and applying the
 * results in candidate order.
 */
internal object TxidlessReceiveResolver {
    data class InboundTx(val txid: String, val amountMsat: Long, val seenAtSecs: Long)

    data class Adopted(val rowId: Long, val txid: String)

    private data class CandidateCheck(val rowId: Long, val txid: String, val address: String)

    suspend fun resolve(
        inbound: List<InboundTx>,
        db: DatabaseService,
        rejected: MutableSet<Pair<Long, String>>,
        paysToAddress: suspend (txid: String, address: String) -> Boolean?,
        maxConcurrent: Int = Constants.ESPLORA_MAX_CONCURRENT_LOOKUPS,
    ): List<Adopted> {
        val checks = buildList {
            for ((txid, msat, seenAtSecs) in inbound) {
                for (candidate in db.findTxidlessReceives(txid, msat, seenAtSecs)) {
                    if ((candidate.id to txid) !in rejected) {
                        add(CandidateCheck(candidate.id, txid, candidate.address.trim()))
                    }
                }
            }
        }
        if (checks.isEmpty()) return emptyList()

        val answers =
            checks.boundedConcurrentMap(maxConcurrent) { check ->
                paysToAddress(check.txid, check.address)
            }

        val paying = linkedMapOf<Long, MutableList<String>>()
        for (i in checks.indices) {
            val check = checks[i]
            when (answers[i]) {
                true -> paying.getOrPut(check.rowId) { mutableListOf() }.add(check.txid)
                false -> rejected.add(check.rowId to check.txid)
                null -> {}
            }
        }

        val adopted = mutableListOf<Adopted>()
        paying.forEach { (rowId, txids) ->
            // A reused address can hold several same-amount payments; without a way to tell them
            // apart, leave the row unresolved rather than guess.
            val txid = txids.distinct().singleOrNull() ?: return@forEach
            if (db.adoptTxidForRow(rowId, txid)) {
                adopted.add(Adopted(rowId, txid))
            }
        }
        return adopted
    }
}
