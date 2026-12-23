import SwiftUI

/// The USD and BTC labels under the balance bar. Tapping anywhere on the row switches USD and BTC.
struct HomeBalanceLabels: View {
    let allocation: ChannelAllocation
    @Binding var showBTC: Bool

    @Environment(AppState.self) private var appState

    var body: some View {
        let stable = BalanceLabelContent.stable(
            allocation: allocation,
            stableUSD: appState.stableUSD,
            showBTC: showBTC
        )
        let native = BalanceLabelContent.native(allocation: allocation, showBTC: showBTC)

        HStack(alignment: .center, spacing: 8) {
            VStack(alignment: .leading, spacing: 1) {
                HStack(spacing: 4) {
                    Image(systemName: "dollarsign.circle.fill")
                        .font(.caption2)
                    Text(String(localized: "label_usd", defaultValue: "USD"))
                        .font(.caption.bold())
                }
                .foregroundStyle(.green)
                RollingDigitLabel(
                    text: stable.text,
                    value: stable.value,
                    font: .caption,
                    baseColor: .primary
                )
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
                    text: native.text,
                    value: native.value,
                    font: .caption,
                    baseColor: .primary
                )
            }
        }
        .contentShape(Rectangle())
        .onTapGesture(perform: toggleCurrencyDisplay)
    }

    func toggleCurrencyDisplay() {
        withAnimation(.easeInOut(duration: 0.2)) {
            showBTC.toggle()
        }
    }
}

/// The small ring beside USD, linking to Stable Position.
/// It shows an i instead of the percent; VoiceOver reads the percent and tier, and Stable Position shows both.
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
