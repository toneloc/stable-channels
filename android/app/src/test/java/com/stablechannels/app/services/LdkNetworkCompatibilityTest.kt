package com.stablechannels.app.services

import com.stablechannels.app.domain.send.BitcoinNetwork
import org.junit.Assert.*
import org.junit.Test
import org.lightningdevkit.ldknode.Network

class LdkNetworkCompatibilityTest {
    @Test
    fun anOfferWithOnlyUnrecognizedChainsIsNotTreatedAsMainnet() {
        assertNull(decodedOfferNetworks(emptyList()))
    }

    @Test
    fun testnet4OffersRetainTheirDistinctChainIdentity() {
        val offer = decodedOfferNetworks(listOf(Network.TESTNET4))!!
        assertEquals(setOf(BitcoinNetwork.TESTNET4), offer.chains)
        assertFalse(offer.chains.contains(BitcoinNetwork.TESTNET))
        assertFalse(offer.chains.contains(BitcoinNetwork.BITCOIN))
        assertEquals(BitcoinNetwork.TESTNET4, Network.TESTNET4.toDomain())
    }

    @Test
    fun recognizedOfferNetworksRemainAvailable() {
        assertEquals(
            setOf(BitcoinNetwork.BITCOIN, BitcoinNetwork.SIGNET),
            decodedOfferNetworks(listOf(Network.BITCOIN, Network.SIGNET))!!.chains,
        )
    }
}
