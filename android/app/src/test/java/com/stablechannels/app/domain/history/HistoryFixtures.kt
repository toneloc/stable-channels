package com.stablechannels.app.domain.history

import com.stablechannels.app.models.PaymentRecord
import com.stablechannels.app.models.TradeRecord

/** 14 Nov 2023, 00:00 UTC, in seconds. */
internal const val MIDNIGHT = 1_699_920_000L

internal fun payment(
    id: Long = 1,
    type: String = "lightning",
    direction: String = "received",
    sats: Long = 10_000,
    amountUSD: Double? = null,
    btcPrice: Double? = null,
    status: String = "completed",
    createdAt: Long = MIDNIGHT,
    feeMsat: Long = 0,
    paymentId: String? = null,
    txid: String? = null,
    address: String? = null,
    confirmations: Int = 0,
) =
    PaymentRecord(
        id = id,
        paymentId = paymentId,
        paymentType = type,
        direction = direction,
        amountMsat = sats * 1000,
        amountUSD = amountUSD,
        btcPrice = btcPrice,
        counterparty = null,
        status = status,
        createdAt = createdAt,
        feeMsat = feeMsat,
        txid = txid,
        address = address,
        confirmations = confirmations,
    )

internal fun stability(
    id: Long = 1,
    usd: Double? = 1.0,
    direction: String = "received",
    status: String = "completed",
    createdAt: Long = MIDNIGHT,
    sats: Long = 10_000,
) =
    payment(
        id = id,
        type = "stability",
        direction = direction,
        sats = sats,
        amountUSD = usd,
        status = status,
        createdAt = createdAt,
    )

internal fun trade(
    id: Long = 1,
    action: String = "buy",
    amountUSD: Double = 20.0,
    amountBTC: Double = 0.0002,
    btcPrice: Double = 100_000.0,
    feeUSD: Double = 0.2,
    paymentId: String? = null,
    status: String = "completed",
    createdAt: Long = MIDNIGHT,
    reasonCode: String? = null,
) =
    TradeRecord(
        id = id,
        channelId = "channel",
        action = action,
        amountUSD = amountUSD,
        amountBTC = amountBTC,
        btcPrice = btcPrice,
        feeUSD = feeUSD,
        paymentId = paymentId,
        status = status,
        createdAt = createdAt,
        reasonCode = reasonCode,
    )
