import Foundation

/// The user's inbound capacity is what the LSP can still send.
enum LspBackingPolicy {
    static let minLspSpendableSats: UInt64 = 10_000

    static func lspSpendableSats(inboundCapacityMsat: UInt64) -> UInt64 {
        inboundCapacityMsat / 1_000
    }

    static func lspSpendableSats(channels: [ChannelSnapshot]) -> UInt64 {
        guard let readyChannel = channels.first(where: \.isChannelReady) else {
            return 0
        }
        return lspSpendableSats(inboundCapacityMsat: readyChannel.inboundCapacityMsat)
    }

    static func allowsStabilityIncrease(lspSpendableSats: UInt64) -> Bool {
        lspSpendableSats >= minLspSpendableSats
    }

    static func allowsReceive(amountSats: UInt64, lspSpendableSats: UInt64) -> Bool {
        amountSats > 0 && amountSats <= lspSpendableSats
    }
}
