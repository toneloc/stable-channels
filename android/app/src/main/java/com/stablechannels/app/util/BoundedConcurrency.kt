package com.stablechannels.app.util

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.async
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.sync.Semaphore
import kotlinx.coroutines.sync.withPermit

/**
 * Maps every element with at most [maxConcurrent] transforms in flight and returns the results in
 * input order, so callers can apply them exactly as a sequential loop would.
 */
suspend fun <T, R> List<T>.boundedConcurrentMap(
    maxConcurrent: Int = Constants.ESPLORA_MAX_CONCURRENT_LOOKUPS,
    transform: suspend (T) -> R,
): List<R> {
    val results = ArrayList<R>(size)
    boundedConcurrentForEach(maxConcurrent, transform) { _, result -> results += result }
    return results
}

/**
 * Runs [transform] on every element with at most [maxConcurrent] in flight and hands each result to
 * [onResult] in input order, as soon as it and every earlier one finished. When the caller is
 * cancelled, results that already finished are still handed over in input order before the
 * cancellation is rethrown; a transform that was cancelled or failed never is.
 */
@OptIn(ExperimentalCoroutinesApi::class)
internal suspend fun <T, R> List<T>.boundedConcurrentForEach(
    maxConcurrent: Int = Constants.ESPLORA_MAX_CONCURRENT_LOOKUPS,
    transform: suspend (T) -> R,
    onResult: (T, R) -> Unit,
) {
    if (isEmpty()) return
    // At least one in flight: a limit of zero or less would otherwise throw or stall.
    val semaphore = Semaphore(maxOf(1, maxConcurrent))
    val items = this
    coroutineScope {
        val pending = items.map { item -> async { semaphore.withPermit { transform(item) } } }
        var next = 0
        try {
            while (next < items.size) {
                val result = pending[next].await()
                onResult(items[next], result)
                next++
            }
        } catch (e: CancellationException) {
            for (index in next until items.size) {
                val lookup = pending[index]
                if (lookup.isCompleted && !lookup.isCancelled) {
                    onResult(items[index], lookup.getCompleted())
                }
            }
            throw e
        }
    }
}
