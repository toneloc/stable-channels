package com.stablechannels.app.ui.transfer

/** A late photo result must not replace a newer destination or its feedback. */
internal data class PhotoImportState(
    val id: Int = 0,
    val loading: Boolean = false,
    val error: String? = null,
) {
    fun begin() = PhotoImportState(id = id + 1, loading = true)

    fun replace() = PhotoImportState(id = id + 1)

    fun fail(importId: Int, message: String) = if (importId == id) copy(error = message) else this

    fun finish(importId: Int) = if (importId == id) copy(loading = false) else this
}
