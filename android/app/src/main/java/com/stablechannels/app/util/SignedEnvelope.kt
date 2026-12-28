package com.stablechannels.app.util

import org.json.JSONObject

/** The message the LSP reads: [payload] exactly as it was signed, with its signature. */
fun signedEnvelope(payload: String, signature: String): String =
    JSONObject().put("payload", payload).put("signature", signature).toString()
