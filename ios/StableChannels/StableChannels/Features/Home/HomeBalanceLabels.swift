import SwiftUI

/// The USD and BTC labels under the balance bar, with the provider collateral badge right of USD.
struct HomeBalanceLabels: View {
    let allocation: ChannelAllocation
    @Binding var showBTC: Bool

    @Environment(AppState.self) private var appState

    var body: some View {
        HStack(alignment: .center, spacing: 8) {
            VStack(alignment: .leading, spacing: 1) {
                HStack(spacing: 4) {
                    Image(systemName: "dollarsign.circle.fill")
                        .font(.caption2)
                    Text(String(localized: "label_usd", defaultValue: "USD"))
                        .font(.caption.bold())
                }
                .foregroundStyle(.green)
                // Sized to the wider of the two values, so switching USD to BTC never moves the gauge.
                ZStack(alignment: .leading) {
                    Text("\(allocation.stableSats.btcSpacedFormatted) BTC").font(.caption).hidden()
                    Text(appState.stableUSD.usdFormatted).font(.caption).hidden()
                    RollingDigitLabel(
                        text: showBTC ? "\(allocation.stableSats.btcSpacedFormatted) BTC" : appState.stableUSD
                            .usdFormatted,
                        value: showBTC ? Double(allocation.stableSats) : appState.stableUSD,
                        font: .caption,
                        baseColor: .primary
                    )
                }
            }
            .contentShape(Rectangle())
            .onTapGesture(perform: toggleCurrencyDisplay)

            // Right of USD: the gauge is about the stable balance, not the slider.
            if let status = appState.lspCollateralStatus {
                HomeCollateralBadge(status: status)
                    .layoutPriority(1)
                    // The 44 pt tap area is wider than the ring; keep the ring 8 pt from USD.
                    .padding(.leading, -10)
            }

            Spacer(minLength: 4)

            VStack(alignment: .trailing, spacing: 1) {
                HStack(spacing: 4) {
                    Text(String(localized: "label_btc", defaultValue: "BTC"))
                        .font(.caption.bold())
                    Image(systemName: "bitcoinsign.circle.fill")
                        .font(.caption2)
                }
                .foregroundStyle(.orange)
                RollingDigitLabel(
                    text: showBTC ? "\(allocation.nativeSats.btcSpacedFormatted) BTC" : allocation.nativeUSD
                        .usdFormatted,
                    value: showBTC ? Double(allocation.nativeSats) : allocation.nativeUSD,
                    font: .caption,
                    baseColor: .primary
                )
            }
            .contentShape(Rectangle())
            .onTapGesture(perform: toggleCurrencyDisplay)
        }
    }

    private func toggleCurrencyDisplay() {
        withAnimation(.easeInOut(duration: 0.2)) {
            showBTC.toggle()
        }
    }
}

/// The ring with its percent under it, linking to Stable Position.
/// The percent sits under the ring so the tier never reads from colour alone.
struct HomeCollateralBadge: View {
    let status: LspCollateralStatus

    var body: some View {
        NavigationLink {
            StablePositionView()
        } label: {
            CollateralRingView(status: status, size: 24, showsPercent: false)
                .frame(minWidth: 44, minHeight: 44)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(String(
            localized: "a11y_home_collateral_button",
            defaultValue: "Provider collateral \(status.collateralPercent) percent, \(status.health.label)"
        ))
        .accessibilityHint(String(
            localized: "a11y_home_collateral_hint",
            defaultValue: "Opens Stable Position"
        ))
    }
}

// MARK: - Previews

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
