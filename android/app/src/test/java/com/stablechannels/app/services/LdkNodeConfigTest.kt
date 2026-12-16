package com.stablechannels.app.services

import org.junit.Assert.*
import org.junit.Test
import org.lightningdevkit.ldknode.Network

class LdkNodeConfigTest {
    private val lsp = "02" + "ab".repeat(32)

    @Test
    fun walletBuildersRetainTrustedLspSplicesAndBoundOpeningFees() {
        val config = walletNodeConfig("/wallet", Network.BITCOIN, lsp)
        assertEquals(listOf(lsp), config.trustedPeers0conf)
        assertEquals(listOf(lsp), config.anchorChannelsConfig.trustedPeersNoReserve)
        assertEquals(20_000_000UL, config.lsps2MaxTotalLspFeeLimitMsat)
        assertFalse(config.anchorChannelsConfig.enableZeroFeeCommitments)
        assertFalse(config.disableLightningConnections)
        assertFalse(config.manuallyHandleUnknownBolt11Payments)
    }

    @Test
    fun seedProbeHasAnAnchorConfigWithoutTrustingAPeer() {
        val config = walletNodeConfig("/probe", Network.SIGNET)
        assertEquals("/probe", config.storageDirPath)
        assertEquals(Network.SIGNET, config.network)
        assertTrue(config.trustedPeers0conf.isEmpty())
        assertTrue(config.anchorChannelsConfig.trustedPeersNoReserve.isEmpty())
        assertFalse(config.anchorChannelsConfig.enableZeroFeeCommitments)
    }
}
