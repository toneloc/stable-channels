package com.stablechannels.app.services

import java.io.IOException
import kotlin.coroutines.resume
import kotlin.coroutines.resumeWithException
import kotlinx.coroutines.suspendCancellableCoroutine
import okhttp3.Call
import okhttp3.Callback
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.Response

internal sealed interface HttpBody {
    data class Ok(val body: String) : HttpBody

    data object NotFound : HttpBody

    /** Non-success status other than 404, or a missing body. */
    data class Failed(val code: Int? = null, val detail: String = "") : HttpBody
}

/**
 * Runs [request] asynchronously and returns the body of a successful response (null otherwise). The
 * body is read on OkHttp's thread, so cancelling the coroutine cancels the [Call] and aborts both a
 * pending connection and a stalled body read instead of leaving a blocked thread behind.
 */
internal suspend fun OkHttpClient.awaitSuccessfulBody(request: Request): String? =
    (awaitBody(request) as? HttpBody.Ok)?.body

internal suspend fun OkHttpClient.awaitBody(request: Request): HttpBody =
    suspendCancellableCoroutine { continuation ->
        val call = newCall(request)
        continuation.invokeOnCancellation { call.cancel() }
        call.enqueue(
            object : Callback {
                override fun onFailure(call: Call, e: IOException) {
                    continuation.resumeWithException(e)
                }

                override fun onResponse(call: Call, response: Response) {
                    val result =
                        try {
                            response.use {
                                when {
                                    it.isSuccessful ->
                                        it.body?.string()?.let(HttpBody::Ok)
                                            ?: HttpBody.Failed(it.code)
                                    it.code == 404 -> HttpBody.NotFound
                                    else ->
                                        HttpBody.Failed(
                                            it.code,
                                            it.body?.string().orEmpty().take(200),
                                        )
                                }
                            }
                        } catch (e: IOException) {
                            continuation.resumeWithException(e)
                            return
                        }
                    continuation.resume(result)
                }
            }
        )
    }
