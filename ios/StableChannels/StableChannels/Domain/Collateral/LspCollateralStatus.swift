import Foundation

/// Health tier of the provider's collateral backing a stabilized USD balance.
enum LspCollateralHealth: Equatable, Sendable {
    case healthy
    case caution
    case low
}

/// How well the provider's channel side covers the user's stabilized USD balance.
struct LspCollateralStatus: Equatable, Sendable {
    let stabilizedUSD: Double
    let providerUSD: Double
    /// Provider USD divided by stabilized USD (e.g. `1.0` = 100%, `0.5` = 50%, `1.5` = 150%).
    let collateralRatio: Double
    /// Ring circumference progress clamped to `[0, 1]`.
    let ringProgress: Double
    let collateralPercent: Int
    let health: LspCollateralHealth
}

/// Evaluates provider collateral ratio and health from the live ready channel without altering settlement logic.
enum LspCollateralPolicy {
    /// At or above 75%, minor BTC fluctuations keep the status Healthy instead of flickering.
    static let healthyRatioThreshold = 0.75
    /// Below 25% (approaching `LspBackingPolicy.minLspShareOfStable`), collateral is Low.
    static let lowRatioThreshold = 0.25
    /// The percent shown stops here, so a dust stabilized balance cannot overflow `Int`.
    static let maxPercent = 9_999

    /// The status of the ready stable channel's sides, nil until that channel is ready or where this build hides
    /// stability.
    static func evaluate(
        sides: ChannelSides?,
        stabilizedUSD: Double,
        price: Double,
        stabilityShown: Bool = StabilitySurface.current.showsStablePosition
    ) -> LspCollateralStatus? {
        guard let sides else { return nil }
        return evaluate(
            stabilizedUSD: stabilizedUSD,
            providerSats: sides.providerSats,
            price: price,
            stabilityShown: stabilityShown
        )
    }

    static func evaluate(
        stabilizedUSD: Double,
        providerSats: UInt64,
        price: Double,
        stabilityShown: Bool = true
    ) -> LspCollateralStatus? {
        guard stabilityShown,
              stabilizedUSD.isFinite, stabilizedUSD > 0,
              price.isFinite, price > 0
        else {
            return nil
        }

        let providerUSD = BitcoinUnits.usd(sats: providerSats, price: price)
        let rawRatio = providerUSD / stabilizedUSD
        let ratio = rawRatio.isFinite ? max(0, rawRatio) : 0
        let rawPercent = (ratio * 100).rounded()

        return LspCollateralStatus(
            stabilizedUSD: stabilizedUSD,
            providerUSD: providerUSD,
            collateralRatio: ratio,
            ringProgress: min(ratio, 1),
            collateralPercent: Int(min(rawPercent, Double(maxPercent))),
            health: health(forRatio: ratio)
        )
    }

    static func health(forRatio ratio: Double) -> LspCollateralHealth {
        guard ratio.isFinite, ratio > 0 else { return .low }
        if ratio >= healthyRatioThreshold { return .healthy }
        if ratio >= lowRatioThreshold { return .caution }
        return .low
    }
}
