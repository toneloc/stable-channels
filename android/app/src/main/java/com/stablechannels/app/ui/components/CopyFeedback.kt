package com.stablechannels.app.ui.components

import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.text.AnnotatedString
import kotlinx.coroutines.delay

private const val COPIED_MILLIS = 2_000L

/** Copies [value], and says so for two seconds. */
internal class CopyFeedback(val copied: Boolean, val copy: () -> Unit)

@Composable
internal fun rememberCopyFeedback(value: String): CopyFeedback {
    val clipboard = LocalClipboardManager.current
    var copied by remember { mutableStateOf(false) }
    LaunchedEffect(copied) {
        if (copied) {
            delay(COPIED_MILLIS)
            copied = false
        }
    }
    return CopyFeedback(copied) {
        clipboard.setText(AnnotatedString(value))
        copied = true
    }
}
