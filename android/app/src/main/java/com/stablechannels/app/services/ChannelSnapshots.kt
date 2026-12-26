package com.stablechannels.app.services

import com.stablechannels.app.domain.ChannelSnapshot
import org.lightningdevkit.ldknode.ChannelDetails

fun ChannelDetails.toSnapshot() =
    ChannelSnapshot(
        userChannelId = userChannelId,
        isChannelReady = isChannelReady,
        outboundCapacityMsat = outboundCapacityMsat.toLong(),
        inboundCapacityMsat = inboundCapacityMsat.toLong(),
    )
