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

struct StablePositionContentView: View {
    let collateralStatus: LspCollateralStatus?
    let expectedUSD: USD
    let backingSats: UInt64
    let nativeSats: UInt64
    let pegStatus: StabilityService.StabilityCheckResult?
    let channelSides: ChannelSides?
    let price: Double
    let counterparty: String

    private var coverage: CollateralCoverage {
        CollateralCoverage(status: collateralStatus, stabilizedUSD: expectedUSD.amount)
    }

    var body: some View {
        List {
            Section {
                VStack(spacing: 12) {
                    CollateralRingView(status: collateralStatus, size: 96, showsPercent: true, animatesIn: true)
                        .padding(.top, 4)

                    VStack(spacing: 4) {
                        Text(coverage.headline)
                            .font(coverage.status == nil ? .subheadline : .subheadline.weight(.medium))
                            .foregroundStyle(coverage.status == nil ? .secondary : .primary)
                        if let detail = coverage.detail {
                            Text(detail)
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                                .multilineTextAlignment(.center)
                                .fixedSize(horizontal: false, vertical: true)
                        }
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
                Text(coverage.footer)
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
                            Text(peg.pegText)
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

    static let copiedDuration: TimeInterval = 2

    @State private var copied = false

    var body: some View {
        HStack {
            Text(label)
            Spacer()
            Button(action: copy) {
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

    func copy() {
        UIPasteboard.general.string = value
        withAnimation(.easeOut(duration: 0.2)) { copied = true }
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.copiedDuration) {
            withAnimation(.easeOut(duration: 0.2)) { copied = false }
        }
    }
}
