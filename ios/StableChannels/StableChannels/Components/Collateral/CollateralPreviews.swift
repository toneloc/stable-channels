import SwiftUI

// Previews for the collateral gauge, Home badge and Stable Position.
// Kept apart from the views so the view files hold only code that runs in the app.

// MARK: - Collateral ring

#Preview("Collateral Health Tiers (Light)") {
    CollateralHealthPreviewGallery()
        .preferredColorScheme(.light)
}

#Preview("Collateral Health Tiers (Dark)") {
    CollateralHealthPreviewGallery()
        .preferredColorScheme(.dark)
}

private struct CollateralHealthPreviewGallery: View {
    private let samples: [LspCollateralStatus] = [
        LspCollateralPolicy.evaluate(
            stabilizedUSD: 1_000,
            providerSats: 1_000_000,
            price: 100_000
        )!,
        LspCollateralPolicy.evaluate(
            stabilizedUSD: 1_000,
            providerSats: 500_000,
            price: 100_000
        )!,
        LspCollateralPolicy.evaluate(
            stabilizedUSD: 1_000,
            providerSats: 150_000,
            price: 100_000
        )!
    ]

    var body: some View {
        VStack(spacing: 24) {
            HStack(spacing: 20) {
                ForEach(samples, id: \.collateralPercent) { status in
                    VStack(spacing: 8) {
                        CollateralRingView(status: status, size: 104, showsPercent: true)
                        Text(status.health.label)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
            }
            HStack(spacing: 24) {
                ForEach(samples, id: \.collateralPercent) { status in
                    CollateralRingView(status: status, size: 30, showsPercent: false)
                }
            }
        }
        .padding(24)
    }
}

// MARK: - Home badge

/// $1,000 stabilized at $100,000/BTC; provider sats set the tier (1,000,000 sats = $1,000 = 100%).
private func previewStatus(providerSats: UInt64) -> LspCollateralStatus? {
    LspCollateralPolicy.evaluate(
        stabilizedUSD: 1000,
        providerSats: providerSats,
        price: 100_000
    )
}

private struct HomeCollateralBadgePreviewRow: View {
    let title: String
    let providerSats: UInt64

    var body: some View {
        HStack {
            Text(verbatim: title)
                .font(.caption)
                .foregroundStyle(.secondary)
            Spacer()
            if let status = previewStatus(providerSats: providerSats) {
                HomeCollateralBadge(status: status)
            }
        }
    }
}

private struct HomeCollateralBadgePreviews: View {
    var body: some View {
        NavigationStack {
            VStack(spacing: 16) {
                HomeCollateralBadgePreviewRow(title: "Healthy 150%", providerSats: 1_500_000)
                HomeCollateralBadgePreviewRow(title: "Healthy 100%", providerSats: 1_000_000)
                HomeCollateralBadgePreviewRow(title: "Caution 50%", providerSats: 500_000)
                HomeCollateralBadgePreviewRow(title: "Low 15%", providerSats: 150_000)
            }
            .padding(24)
        }
        .environment(AppState())
    }
}

#Preview("Collateral badge (Light)") {
    HomeCollateralBadgePreviews()
        .preferredColorScheme(.light)
}

#Preview("Collateral badge (Dark)") {
    HomeCollateralBadgePreviews()
        .preferredColorScheme(.dark)
}

// MARK: - Stable Position

private func positionPreview(
    providerSats: UInt64,
    stabilized: Double = 1_000,
    peg: (action: StabilityService.StabilityAction, percentFromPar: Double)?
) -> some View {
    let status = LspCollateralPolicy.evaluate(stabilizedUSD: stabilized, providerSats: providerSats, price: 100_000)
    return NavigationStack {
        StablePositionContentView(
            collateralStatus: status,
            expectedUSD: USD(amount: stabilized),
            backingSats: status == nil ? 0 : 1_000_000,
            nativeSats: 200_000,
            pegStatus: peg.map {
                StabilityService.StabilityCheckResult(
                    action: $0.action, percentFromPar: $0.percentFromPar,
                    stableUSDValue: stabilized, targetUSD: stabilized, dollarsFromPar: 0
                )
            },
            channelSides: ChannelSides(userSats: 1_200_000, providerSats: providerSats),
            price: 100_000,
            counterparty: "039cbce63839c4b5aabbccdd11223344556677889900aabbccddeeff00112233"
        )
    }
}

#Preview("Healthy (Light)") {
    positionPreview(providerSats: 1_000_000, peg: (.stable, 0.04)).preferredColorScheme(.light)
}

#Preview("Caution (Dark)") {
    positionPreview(providerSats: 500_000, peg: (.pay, 0.42)).preferredColorScheme(.dark)
}

#Preview("Low (Light)") {
    positionPreview(providerSats: 150_000, peg: (.highRiskNoAction, 1.85)).preferredColorScheme(.light)
}

#Preview("Empty / Unstabilized") {
    positionPreview(providerSats: 500_000, stabilized: 0, peg: nil)
}
