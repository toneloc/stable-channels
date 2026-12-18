import SwiftUI
import UIKit

struct StablePositionView: View {
    @Environment(AppState.self) private var appState

    var body: some View {
        StablePositionContentView(
            collateralStatus: appState.lspCollateralStatus,
            expectedUSD: appState.stableChannel.expectedUSD,
            backingSats: appState.channelAllocation.stableSats,
            nativeSats: appState.channelAllocation.nativeSats,
            pegStatus: StabilityService.pegStatus(appState.stableChannel, price: appState.btcPrice),
            channelSides: appState.lspLiquidity.stableSides,
            price: appState.spotOrBookedPrice,
            counterparty: appState.stableChannel.counterparty
        )
    }
}

private struct StablePositionContentView: View {
    let collateralStatus: LspCollateralStatus?
    let expectedUSD: USD
    let backingSats: UInt64
    let nativeSats: UInt64
    let pegStatus: StabilityService.StabilityCheckResult?
    let channelSides: ChannelSides?
    let price: Double
    let counterparty: String

    var body: some View {
        List {
            Section {
                VStack(spacing: 12) {
                    CollateralRingView(status: collateralStatus, size: 96, showsPercent: true, animatesIn: true)
                        .padding(.top, 4)

                    if let status = collateralStatus {
                        VStack(spacing: 4) {
                            Text(status.health.label)
                                .font(.subheadline.weight(.medium))
                            Text(status.coverageText)
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                                .multilineTextAlignment(.center)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    } else {
                        Text(String(
                            localized: "empty_collateral_status",
                            defaultValue: "No stabilized USD balance yet"
                        ))
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                    }

                    if let channelSides, let userShare = channelSides.userShare {
                        ChannelLiquidityBar(sides: channelSides, userShare: userShare, price: price)
                            .padding(.top, 4)
                    }
                }
                .frame(maxWidth: .infinity)
                .padding(.vertical, 8)
            } header: {
                Text(String(localized: "section_provider_coverage", defaultValue: "Provider coverage"))
            } footer: {
                Text(
                    collateralStatus?.guidanceText
                        ?? String(
                            localized: "footer_collateral_inactive",
                            defaultValue: "Stabilize part of your channel balance to track provider collateral."
                        )
                )
            }

            Section {
                HStack(alignment: .firstTextBaseline) {
                    Text(String(localized: "label_stabilized", defaultValue: "Stabilized"))
                    Spacer()
                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        Text(expectedUSD.formatted)
                            .fontWeight(.medium)
                            .monospacedDigit()
                        if backingSats > 0 {
                            Text("\u{00B7} \(backingSats.btcSpacedFormatted) BTC")
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                                .monospacedDigit()
                        }
                    }
                }

                HStack {
                    Text(String(localized: "label_native_btc", defaultValue: "Native BTC"))
                    Spacer()
                    Text("\(nativeSats.btcSpacedFormatted) BTC")
                        .foregroundStyle(.secondary)
                        .monospacedDigit()
                }

                if let peg = pegStatus {
                    HStack {
                        Text(String(localized: "label_peg_status", defaultValue: "Peg status"))
                        Spacer()
                        HStack(spacing: 8) {
                            Circle()
                                .fill(peg.action.pegColor)
                                .frame(width: 8, height: 8)
                            Text(
                                "\(peg.action.pegLabel) \u{00B7} \(String(format: "%.2f%%", peg.percentFromPar))"
                            )
                            .fontWeight(.medium)
                            .monospacedDigit()
                        }
                    }
                }

                if !counterparty.isEmpty {
                    CopyableIDRow(
                        label: String(localized: "label_counterparty", defaultValue: "Counterparty"),
                        value: counterparty
                    )
                }
            } header: {
                Text(String(localized: "section_position", defaultValue: "Position"))
            }
        }
        .navigationTitle(String(localized: "title_stable_position", defaultValue: "Stable Position"))
        .navigationBarTitleDisplayMode(.inline)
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

    var pegColor: Color {
        switch self {
        case .stable: return .green
        case .pay: return .orange
        case .checkOnly: return .secondary
        case .highRiskNoAction: return .red
        }
    }
}

/// A label with a shortened id. Only the id and its copy icon copy it; the label is plain text.
struct CopyableIDRow: View {
    let label: String
    let value: String

    @State private var copied = false

    var body: some View {
        HStack {
            Text(label)
            Spacer()
            Button {
                UIPasteboard.general.string = value
                withAnimation(.easeOut(duration: 0.2)) { copied = true }
                DispatchQueue.main.asyncAfter(deadline: .now() + 2) {
                    withAnimation(.easeOut(duration: 0.2)) { copied = false }
                }
            } label: {
                if copied {
                    Label(String(localized: "button_copied", defaultValue: "Copied"), systemImage: "checkmark")
                        .font(.caption)
                        .transition(.opacity)
                } else {
                    HStack(spacing: 8) {
                        Text(value.abbreviatedID)
                            .font(.system(.caption, design: .monospaced))
                        Image(systemName: "doc.on.doc")
                            .font(.caption2)
                    }
                }
            }
            .buttonStyle(.borderless)
            .foregroundStyle(.secondary)
            .sensoryFeedback(.success, trigger: copied)
        }
    }
}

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
