package com.stablechannels.app.services

import java.time.Duration
import org.lightningdevkit.ldknode.AnchorChannelsConfig
import org.lightningdevkit.ldknode.Config
import org.lightningdevkit.ldknode.ForwardedPaymentTrackingMode
import org.lightningdevkit.ldknode.HrnResolverConfig
import org.lightningdevkit.ldknode.HumanReadableNamesConfig
import org.lightningdevkit.ldknode.Network
import org.lightningdevkit.ldknode.Retry

/** Absolute LSPS2 opening-fee ceiling, shared with the desktop and iOS clients. */
internal const val MAX_LSP_FEE_MSAT = 20_000_000UL

/** Keep foreground, background, and seed-probe builders on the same explicit node policy. */
internal fun walletNodeConfig(
    storageDirPath: String,
    network: Network,
    trustedLsp: String? = null,
): Config {
    val trustedPeers = listOfNotNull(trustedLsp)
    return Config(
        storageDirPath = storageDirPath,
        network = network,
        listeningAddresses = null,
        disableLightningConnections = false,
        announcementAddresses = null,
        nodeAlias = null,
        trustedPeers0conf = trustedPeers,
        probingLiquidityLimitMultiplier = 3UL,
        // Previously fixed-amount JIT invoices had no absolute cap. LDK additionally rejects
        // an opening fee that exceeds the payment amount.
        lsps2MaxTotalLspFeeLimitMsat = MAX_LSP_FEE_MSAT,
        paymentRetryStrategy = Retry.Timeout(Duration.ofSeconds(10)),
        manuallyHandleUnknownBolt11Payments = false,
        forwardedPaymentTrackingMode = ForwardedPaymentTrackingMode.STATS,
        anchorChannelsConfig =
            AnchorChannelsConfig(
                trustedPeersNoReserve = trustedPeers,
                perChannelReserveSats = 25_000UL,
                // The Esplora path and emergency-close helper use existing anchor channel types.
                enableZeroFeeCommitments = false,
            ),
        routeParameters = null,
        torConfig = null,
        hrnConfig =
            HumanReadableNamesConfig(
                HrnResolverConfig.Dns(
                    dnsServerAddress = "8.8.8.8:53",
                    enableHrnResolutionService = false,
                )
            ),
    )
}
