package com.stablechannels.app.util

import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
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
    if (isEmpty()) return emptyList()
    // At least one in flight: a limit of zero or less would otherwise throw or stall.
    val semaphore = Semaphore(maxOf(1, maxConcurrent))
    return coroutineScope {
        map { item -> async { semaphore.withPermit { transform(item) } } }.awaitAll()
    }
}
