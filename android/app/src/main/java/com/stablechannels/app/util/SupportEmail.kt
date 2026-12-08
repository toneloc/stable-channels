package com.stablechannels.app.util

import android.content.ActivityNotFoundException
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.widget.Toast

/**
 * Opens the user's email app addressed to support. Without an email app, copies the address and
 * says so, so the tap is never a dead end.
 */
fun Context.emailSupport() {
    val intent =
        Intent(Intent.ACTION_SENDTO, Uri.parse("mailto:")).apply {
            putExtra(Intent.EXTRA_EMAIL, arrayOf(Constants.SUPPORT_EMAIL))
            putExtra(Intent.EXTRA_SUBJECT, "Stable Channels support")
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
    try {
        startActivity(intent)
    } catch (_: ActivityNotFoundException) {
        val clipboard = getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
        clipboard?.setPrimaryClip(ClipData.newPlainText("Support email", Constants.SUPPORT_EMAIL))
        Toast.makeText(
                this,
                "No email app found. Copied ${Constants.SUPPORT_EMAIL}.",
                Toast.LENGTH_LONG,
            )
            .show()
    }
}
