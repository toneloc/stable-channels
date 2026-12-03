import SwiftUI

struct HomeBalanceSectionView: View {
    @Environment(AppState.self) private var appState
    @Binding var showBTC: Bool
    let flashScale: CGFloat

    private var displaySats: UInt64 {
        appState.totalBalanceSats > 0
            ? appState.totalBalanceSats
            : appState.stableChannel.stableReceiverBTC.sats
    }

    private var displayUSD: Double {
        if appState.totalBalanceUSD > 0 {
            return appState.totalBalanceUSD
        }
        if appState.btcPrice > 0 && displaySats > 0 {
            return BitcoinUnits.usd(sats: displaySats, price: appState.btcPrice)
        }
        return appState.stableUSD
    }

    private var hasBalance: Bool {
        displayUSD > 0 || displaySats > 0
    }

    /// Launch shows the saved balance while the node is still starting; dim it until the node
    /// is up and the live balance replaces it.
    private var isBalanceStale: Bool {
        hasBalance && appState.isSyncing && !appState.nodeService.isRunning
    }

    var body: some View {
        VStack(spacing: 4) {
            Text(String(localized: "label_total_balance", defaultValue: "Total Balance"))
                .font(.caption)
                .foregroundStyle(.secondary)

            Group {
                if !hasBalance && appState.isSyncing {
                    Text(String(localized: "label_dash", defaultValue: "—"))
                        .font(.system(size: 42, weight: .bold, design: .rounded))
                        .foregroundStyle(.secondary)

                    Text(String(localized: "loading_balance", defaultValue: "Loading balance..."))
                        .font(.caption)
                        .foregroundStyle(.tertiary)
                } else if showBTC {
                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                        RollingDigitLabel(
                            text: displaySats.btcSpacedFormatted,
                            value: Double(displaySats),
                            font: .system(size: 32, weight: .bold, design: .monospaced),
                            baseColor: appState.paymentFlash ? .green : .primary
                        )
                        Text(String(localized: "label_btc", defaultValue: "BTC"))
                            .font(.system(size: 18, weight: .semibold, design: .rounded))
                            .foregroundStyle(.secondary)
                    }

                    RollingDigitLabel(
                        text: displayUSD.usdFormatted,
                        value: displayUSD,
                        font: .caption,
                        baseColor: .secondary
                    )
                } else {
                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                        RollingDigitLabel(
                            text: displayUSD.usdFormatted,
                            value: displayUSD,
                            font: .system(size: 42, weight: .bold, design: .rounded),
                            baseColor: appState.paymentFlash ? .green : .primary
                        )
                        Text(String(localized: "label_usd", defaultValue: "USD"))
                            .font(.system(size: 18, weight: .semibold, design: .rounded))
                            .foregroundStyle(.secondary)
                    }

                    HStack(spacing: 3) {
                        RollingDigitLabel(
                            text: displaySats.btcSpacedFormatted,
                            value: Double(displaySats),
                            font: .caption,
                            baseColor: .secondary
                        )
                        Text(String(localized: "label_btc", defaultValue: "BTC"))
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
            }
            .opacity(isBalanceStale ? 0.45 : 1)
            .animation(.easeInOut(duration: 0.25), value: isBalanceStale)

            if isBalanceStale {
                Text(String(localized: "balance_updating", defaultValue: "Updating…"))
                    .font(.caption)
                    .foregroundStyle(.tertiary)
                    .transition(.opacity)
            }
        }
        .scaleEffect(flashScale)
        .padding(.top, 8)
        .onTapGesture {
            withAnimation(.easeInOut(duration: 0.2)) {
                showBTC.toggle()
            }
        }
    }
}
