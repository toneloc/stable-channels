package com.stablechannels.app.domain

/** The channel fields the backing rules read. */
data class ChannelSnapshot(
    val userChannelId: String,
    val isChannelReady: Boolean,
    val outboundCapacityMsat: Long,
    val inboundCapacityMsat: Long,
)

/** The two sides of one channel: what the user can send and what the LSP can send. */
data class ChannelSides(val userSats: Long, val providerSats: Long) {
    /** The user's share of the liquidity in `[0, 1]`, null when the channel holds nothing. */
    val userShare: Double?
        get() {
            val total = userSats.toDouble() + providerSats.toDouble()
            return if (total > 0) userSats / total else null
        }

    companion object {
        fun of(channel: ChannelSnapshot) =
            ChannelSides(
                userSats = channel.outboundCapacityMsat / 1_000,
                providerSats = channel.inboundCapacityMsat / 1_000,
            )
    }
}

object LspBackingPolicy {
    /** The ready stable channel's two sides, null until it is ready. */
    fun stableSides(channels: List<ChannelSnapshot>, stableChannelId: String): ChannelSides? =
        channels
            .firstOrNull { it.userChannelId == stableChannelId && it.isChannelReady }
            ?.let(ChannelSides::of)
}
