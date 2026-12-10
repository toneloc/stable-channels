package com.stablechannels.app.services

import android.content.Context
import java.io.File

/**
 * The seed files that mean a wallet folder already holds a wallet: the recovery phrase, or the raw
 * seed of wallets made before phrases.
 */
object WalletFiles {
    private val SEED_FILES = listOf("keys_seed", "seed_phrase")

    fun exist(walletDir: File): Boolean = SEED_FILES.any { File(walletDir, it).exists() }

    /** A wallet from a legacy folder waiting to move: its seed is there and not in [walletDir]. */
    fun awaitMove(from: File, to: File): Boolean =
        File(from, "keys_seed").exists() && !File(to, "keys_seed").exists()

    fun walletDir(context: Context): File = File(context.filesDir, "stablechannels/user")

    fun legacyDir(context: Context): File = File(context.filesDir, "user")

    fun existInAppWallet(context: Context): Boolean = exist(walletDir(context))

    /** At launch, before the wallet starts: one in the app's folder or waiting in a legacy one. */
    fun existAtLaunch(context: Context, legacyDir: File = legacyDir(context)): Boolean =
        existInAppWallet(context) || awaitMove(legacyDir, walletDir(context))
}
