import CoreGraphics
import Foundation

extension LspCollateralHealth {
    var label: String {
        switch self {
        case .healthy: return String(localized: "collateral_health_healthy", defaultValue: "Healthy")
        case .caution: return String(localized: "collateral_health_caution", defaultValue: "Caution")
        case .low: return String(localized: "collateral_health_low", defaultValue: "Low")
        }
    }
}

extension LspCollateralStatus {
    var percentText: String {
        "\(collateralPercent)%"
    }

    var coverageText: String {
        let provider = USD(amount: providerUSD).formatted
        let stabilized = USD(amount: stabilizedUSD).formatted
        return String(
            localized: "collateral_coverage",
            defaultValue: "\(provider) provider backing for \(stabilized) stabilized"
        )
    }

    /// Healthy starts at 75%, so its text must not promise full coverage.
    var guidanceText: String {
        switch health {
        case .healthy:
            return String(
                localized: "collateral_guidance_healthy",
                defaultValue: "Provider liquidity covers most or all of your stabilized balance at the current price."
            )
        case .caution:
            return String(
                localized: "collateral_guidance_caution",
                defaultValue: "Provider liquidity is moderate. Sharp price drops could test the reserve limit."
            )
        case .low:
            return String(
                localized: "collateral_guidance_low",
                defaultValue: "Provider liquidity is low. Sharp price drops may hit the reserve limit."
            )
        }
    }

    var accessibilityValue: String {
        String(
            localized: "a11y_collateral_ring_value",
            defaultValue: "\(collateralPercent) percent, \(health.label)"
        )
    }
}

/// What the Provider coverage section on Stable Position says.
enum CollateralCoverage: Equatable {
    case active(LspCollateralStatus)
    /// The user holds stabilized USD, but no ready stable channel is loaded to measure it against.
    case unavailable
    case notStabilized

    init(status: LspCollateralStatus?, stabilizedUSD: Double) {
        if let status {
            self = .active(status)
        } else if stabilizedUSD > 0 {
            self = .unavailable
        } else {
            self = .notStabilized
        }
    }

    var status: LspCollateralStatus? {
        if case let .active(status) = self { return status }
        return nil
    }

    var headline: String {
        switch self {
        case let .active(status):
            return status.health.label
        case .unavailable:
            return String(localized: "collateral_unavailable", defaultValue: "Coverage unavailable right now")
        case .notStabilized:
            return String(localized: "empty_collateral_status", defaultValue: "No stabilized USD balance yet")
        }
    }

    var detail: String? {
        status?.coverageText
    }

    var footer: String {
        switch self {
        case let .active(status):
            return status.guidanceText
        case .unavailable:
            return String(
                localized: "footer_collateral_unavailable",
                defaultValue: "Coverage shows again once your channel is connected and ready."
            )
        case .notStabilized:
            return String(
                localized: "footer_collateral_inactive",
                defaultValue: "Stabilize part of your channel balance to track provider collateral."
            )
        }
    }
}

/// What the collateral ring draws for a status.
struct CollateralRingContent: Equatable {
    let status: LspCollateralStatus?
    let showsPercent: Bool
    let animatesIn: Bool

    /// The percent needs a wider hole than the small badge's info glyph.
    var innerFraction: CGFloat {
        showsPercent ? 0.54 : 0.44
    }

    var centerText: String {
        status?.percentText ?? "\u{2014}"
    }

    /// Starts empty until it appears when it sweeps in.
    func fillProgress(hasAppeared: Bool) -> Double {
        guard let status else { return 0 }
        return animatesIn && !hasAppeared ? 0 : status.ringProgress
    }

    var accessibilityValue: String {
        status?.accessibilityValue
            ?? String(localized: "a11y_collateral_ring_inactive", defaultValue: "Not active")
    }
}

/// Widths of the two sides of the channel liquidity bar.
struct ChannelLiquidityLayout: Equatable {
    static let splitGap: CGFloat = 2

    let gap: CGFloat
    let userWidth: CGFloat
    let providerWidth: CGFloat

    /// The gap only shows when both sides hold something.
    init(totalWidth: CGFloat, userShare: Double) {
        let share = min(max(userShare, 0), 1)
        gap = share > 0 && share < 1 ? Self.splitGap : 0
        let usable = max(totalWidth - gap, 0)
        userWidth = usable * share
        providerWidth = max(usable - userWidth, 0)
    }

    /// The USD value under a side, nil until there is a price.
    static func usdText(sats: UInt64, price: Double) -> String? {
        guard price > 0 else { return nil }
        return USD(amount: BitcoinUnits.usd(sats: sats, price: price)).formatted
    }
}

/// The text and rolling value of one Home balance label.
struct BalanceLabelContent: Equatable {
    let text: String
    let value: Double

    static func stable(allocation: ChannelAllocation, stableUSD: Double, showBTC: Bool) -> BalanceLabelContent {
        showBTC
            ? BalanceLabelContent(
                text: "\(allocation.stableSats.btcSpacedFormatted) BTC",
                value: Double(allocation.stableSats)
            )
            : BalanceLabelContent(text: stableUSD.usdFormatted, value: stableUSD)
    }

    static func native(allocation: ChannelAllocation, showBTC: Bool) -> BalanceLabelContent {
        showBTC
            ? BalanceLabelContent(
                text: "\(allocation.nativeSats.btcSpacedFormatted) BTC",
                value: Double(allocation.nativeSats)
            )
            : BalanceLabelContent(text: allocation.nativeUSD.usdFormatted, value: allocation.nativeUSD)
    }
}

extension StabilityService.StabilityAction {
    var pegLabel: String {
        switch self {
        case .stable:
            return String(localized: "peg_status_on_peg", defaultValue: "On peg")
        case .pay:
            return String(localized: "peg_status_settling", defaultValue: "Settling")
        case .checkOnly:
            return String(localized: "peg_status_checking", defaultValue: "Checking")
        case .highRiskNoAction:
            return String(localized: "peg_status_paused", defaultValue: "Paused")
        }
    }
}

extension StabilityService.StabilityCheckResult {
    var pegText: String {
        "\(action.pegLabel) \u{00B7} \(String(format: "%.2f%%", percentFromPar))"
    }
}
