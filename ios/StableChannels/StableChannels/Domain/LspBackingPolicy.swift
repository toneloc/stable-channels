import Foundation

/// The user's inbound capacity is what the LSP can still send.
enum LspBackingPolicy {
    /// The price fall the LSP side must still be able to pay out. A placeholder until the operator sets it.
    static let coveredDrop = 0.30

    static func lspSpendableSats(inboundCapacityMsat: UInt64) -> UInt64 {
        inboundCapacityMsat / 1_000
    }

    static func lspSpendableSats(channels: [ChannelSnapshot]) -> UInt64 {
        guard let readyChannel = channels.first(where: \.isChannelReady) else {
            return 0
        }
        return lspSpendableSats(inboundCapacityMsat: readyChannel.inboundCapacityMsat)
    }

    /// The largest stable amount the LSP side can back: after a `coveredDrop` fall it pays the lost value from its
    /// side.
    static func maxBackedUSD(lspSpendableSats: UInt64, price: Double) -> Double {
        guard price.isFinite, price > 0 else { return 0 }
        return BitcoinUnits.usd(sats: lspSpendableSats, price: price) * (1 - coveredDrop) / coveredDrop
    }

    /// How many more cents can be stabilized on top of `expectedUSD`; 0 once the position uses all the backing.
    static func headroomCents(expectedUSD: Double, lspSpendableSats: UInt64, price: Double) -> UInt64 {
        let headroom = maxBackedUSD(lspSpendableSats: lspSpendableSats, price: price) - expectedUSD
        guard headroom.isFinite, headroom > 0 else { return 0 }
        return UInt64((headroom * 100).rounded(.down))
    }

    static func allowsReceive(amountSats: UInt64, lspSpendableSats: UInt64) -> Bool {
        amountSats > 0 && amountSats <= lspSpendableSats
    }
}
