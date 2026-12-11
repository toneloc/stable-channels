package com.stablechannels.app.services

import android.content.Context
import com.stablechannels.app.util.Constants
import java.io.File

/**
 * The seed files that mean a wallet folder already holds a wallet: the recovery phrase, or the raw
 * seed of wallets made before phrases. Android has always kept the wallet in one folder, so there
 * is no older folder to check at launch.
 */
object WalletFiles {
    private val SEED_FILES = listOf("keys_seed", "seed_phrase")

    fun exist(walletDir: File): Boolean = SEED_FILES.any { File(walletDir, it).exists() }

    fun existInAppWallet(context: Context): Boolean = exist(Constants.userDataDir(context))
}
