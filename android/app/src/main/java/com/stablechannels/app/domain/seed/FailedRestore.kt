package com.stablechannels.app.domain.seed

/** What a restore that failed leaves on disk. */
object FailedRestore {
    /**
     * A restore saves the typed phrase before its node starts. When it fails where no wallet was
     * before (a first launch) and no node runs, that seed and its node data are removed, so the
     * next start makes a new wallet instead of opening the typed phrase's. Over a wallet that
     * existed, nothing changes.
     */
    fun removesSavedWallet(hadWallet: Boolean, isNodeRunning: Boolean): Boolean =
        !hadWallet && !isNodeRunning
}
