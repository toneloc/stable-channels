import Foundation

/// The network fee of the funding transaction.
enum ChannelOpenFee {
    /// Above this share of the amount the fee is flagged; the user still decides.
    static let highFeePercent: UInt64 = 2

    /// Shown with the fee when it is high; the open is still allowed.
    static let highFeeWarning = String(
        localized: "channel_open_fee_high",
        defaultValue: "Network fees are currently high relative to your balance. You may want to wait for lower fees."
    )

    /// P2WPKH inputs and one channel output; an open with the whole balance has no change.
    static func fundingVbytes(inputs: Int) -> UInt64 {
        54 + 68 * UInt64(max(inputs, 1))
    }

    /// The rate for about six blocks, the tier the funding transaction is quoted at.
    static func fundingRate(_ fees: RecommendedFees) -> Double {
        fees.hourFee
    }

    /// Rounded up, and never at a rate under the network's minimum.
    static func estimateSats(rateSatVb: Double, inputs: Int) -> UInt64 {
        let floor = Constants.minAllowedFeeRateSatVb
        let rate = rateSatVb.isFinite ? max(rateSatVb, floor) : floor
        return UInt64((rate * Double(fundingVbytes(inputs: inputs))).rounded(.up))
    }

    /// How many coins make up the balance: the node does not list its coins, so the newest deposits
    /// are counted until they cover it.
    static func estimateInputs(balanceSats: UInt64, depositsNewestFirst: [UInt64]) -> Int {
        var covered: UInt64 = 0
        var inputs = 0
        for deposit in depositsNewestFirst where deposit > 0 {
            if covered >= balanceSats { break }
            covered += deposit
            inputs += 1
        }
        return max(inputs, 1)
    }

    /// Multiplied out: a division would round the share down and miss fees just over the limit.
    static func isHigh(feeSats: UInt64, amountSats: UInt64) -> Bool {
        amountSats == 0 || feeSats * 100 > amountSats * highFeePercent
    }
}

/// What an open would move: the whole spendable balance, less the network fee.
struct ChannelOpenQuote: Equatable {
    let amountSats: UInt64
    let feeSats: UInt64

    /// What lands in the channel.
    var amountAfterFee: UInt64 {
        amountSats > feeSats ? amountSats - feeSats : 0
    }

    var isHigh: Bool {
        ChannelOpenFee.isHigh(feeSats: feeSats, amountSats: amountSats)
    }
}
