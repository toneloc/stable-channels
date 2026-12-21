import Foundation
import LDKNode
@testable import StableChannels

enum ChannelDetailsFixture {
    static func channel(
        id: String = "c1",
        isReady: Bool = true,
        confirmations: UInt32? = 6,
        outboundSats: UInt64 = 50_000,
        inboundSats: UInt64 = 50_000,
        counterparty: String = "020202020202020202020202020202020202020202020202020202020202020202",
        isOutbound: Bool = false,
        fundingTxid: String? = nil,
        shutdown: ChannelShutdownState? = nil
    ) -> ChannelDetails {
        ChannelDetails(
            channelId: id,
            counterparty: ChannelCounterparty(
                nodeId: counterparty,
                features: InitFeatures.fromBytes(bytes: Data()),
                unspendablePunishmentReserve: 1_000,
                forwardingInfo: CounterpartyForwardingInfo(
                    feeBaseMsat: 1_000,
                    feeProportionalMillionths: 0,
                    cltvExpiryDelta: 144
                ),
                outboundHtlcMinimumMsat: 1_000,
                outboundHtlcMaximumMsat: 200_000_000
            ),
            fundingTxo: fundingTxid.map { OutPoint(txid: $0, vout: 0) },
            fundingRedeemScript: nil,
            shortChannelId: nil,
            outboundScidAlias: nil,
            inboundScidAlias: nil,
            channelValueSats: outboundSats + inboundSats,
            unspendablePunishmentReserve: 1_000,
            userChannelId: id,
            feerateSatPer1000Weight: 253,
            outboundCapacityMsat: outboundSats * 1_000,
            inboundCapacityMsat: inboundSats * 1_000,
            confirmationsRequired: 1,
            confirmations: confirmations,
            isOutbound: isOutbound,
            isChannelReady: isReady,
            isUsable: isReady,
            isAnnounced: false,
            cltvExpiryDelta: 144,
            nextOutboundHtlcLimitMsat: outboundSats * 1_000,
            nextOutboundHtlcMinimumMsat: 1_000,
            nextSpliceOutMaximumSat: 0,
            forceCloseSpendDelay: 144,
            inboundHtlcMinimumMsat: 1_000,
            inboundHtlcMaximumMsat: 200_000_000,
            config: ChannelConfig(
                forwardingFeeProportionalMillionths: 100,
                forwardingFeeBaseMsat: 1000,
                cltvExpiryDelta: 144,
                maxDustHtlcExposure: .fixedLimit(limitMsat: 5_000_000),
                forceCloseAvoidanceMaxFeeSatoshis: 10_000,
                acceptUnderpayingHtlcs: false
            ),
            channelShutdownState: shutdown,
            reserveType: nil,
            channelType: nil,
            pendingInboundHtlcs: [],
            pendingOutboundHtlcs: [],
            currentDustExposureMsat: nil
        )
    }
}
