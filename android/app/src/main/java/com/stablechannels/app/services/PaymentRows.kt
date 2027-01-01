package com.stablechannels.app.services

import android.database.Cursor
import android.database.sqlite.SQLiteDatabase
import androidx.core.database.getDoubleOrNull
import androidx.core.database.getStringOrNull
import com.stablechannels.app.models.PaymentRecord

/** What a query passed to [queryPayments] must select, in the order the rows are read. */
internal const val PAYMENT_COLUMNS =
    "id, payment_id, payment_type, direction, amount_msat, amount_usd, btc_price, counterparty, " +
        "status, created_at, fee_msat, txid, address, confirmations"

internal fun SQLiteDatabase.queryPayments(
    sql: String,
    args: Array<String>? = null,
): List<PaymentRecord> =
    rawQuery(sql, args).use { c -> buildList { while (c.moveToNext()) add(c.toPaymentRecord()) } }

private fun Cursor.toPaymentRecord() =
    PaymentRecord(
        id = getLong(0),
        paymentId = getStringOrNull(1),
        paymentType = getString(2),
        direction = getString(3),
        amountMsat = getLong(4),
        amountUSD = getDoubleOrNull(5),
        btcPrice = getDoubleOrNull(6),
        counterparty = getStringOrNull(7),
        status = getString(8),
        createdAt = getLong(9),
        feeMsat = getLong(10),
        txid = getStringOrNull(11),
        address = getStringOrNull(12),
        confirmations = getInt(13),
    )
