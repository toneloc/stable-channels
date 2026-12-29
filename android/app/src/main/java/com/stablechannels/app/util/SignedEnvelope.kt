package com.stablechannels.app.util

import org.json.JSONObject

/** The message the LSP reads: [payload] exactly as it was signed, with its signature. */
fun signedEnvelope(payload: String, signature: String): String =
    JSONObject().put("payload", payload).put("signature", signature).toString()

/** The whole number at [key], or null. Text, fractions and booleans don't count. */
fun JSONObject.integerOrNull(key: String): Long? =
    when (val value = opt(key)) {
        is Int -> value.toLong()
        is Long -> value
        else -> null
    }
