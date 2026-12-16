import SwiftUI

/// Channel liquidity split between the user side and the provider side.
struct ChannelLiquidityBar: View {
    let sides: ChannelSides
    let userShare: Double
    let price: Double

    /// Paired with the cyan user side, like Health pairs sleep stages: one cool family, told apart by lightness.
    /// System indigo adapts to light, dark and increased contrast.
    private let providerFill = Color(.systemIndigo)

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var isRevealed = false

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 4, style: .continuous)

        VStack(spacing: 8) {
            GeometryReader { proxy in
                let gap: CGFloat = userShare > 0 && userShare < 1 ? 2 : 0
                let usableWidth = max(proxy.size.width - gap, 0)
                let leftWidth = usableWidth * userShare
                let rightWidth = max(usableWidth - leftWidth, 0)

                // Each side grows from its own edge and they meet at the split.
                ZStack {
                    Rectangle()
                        .fill(Color.stablePrimary)
                        .frame(width: leftWidth)
                        .scaleEffect(x: isRevealed ? 1 : 0, anchor: .leading)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    Rectangle()
                        .fill(providerFill)
                        .frame(width: rightWidth)
                        .scaleEffect(x: isRevealed ? 1 : 0, anchor: .trailing)
                        .frame(maxWidth: .infinity, alignment: .trailing)
                }
                .clipShape(shape)
                .overlay(shape.strokeBorder(Color.primary.opacity(0.08), lineWidth: 0.5))
            }
            .frame(height: 12)
            .onAppear {
                guard !isRevealed else { return }
                withAnimation(reduceMotion ? nil : .easeOut(duration: 0.6).delay(0.15)) { isRevealed = true }
            }

            HStack(alignment: .top) {
                LiquiditySideSummary(
                    title: String(localized: "label_your_side", defaultValue: "Your side"),
                    sats: sides.userSats,
                    price: price,
                    swatchColor: Color.stablePrimary,
                    alignment: .leading
                )

                Spacer()

                LiquiditySideSummary(
                    title: String(localized: "label_provider_side", defaultValue: "Provider"),
                    sats: sides.providerSats,
                    price: price,
                    swatchColor: providerFill,
                    alignment: .trailing
                )
            }
        }
        .accessibilityElement(children: .combine)
    }
}

private struct LiquiditySideSummary: View {
    let title: String
    let sats: UInt64
    let price: Double
    let swatchColor: Color
    let alignment: HorizontalAlignment

    var body: some View {
        VStack(alignment: alignment, spacing: 2) {
            HStack(spacing: 4) {
                if alignment == .leading {
                    swatch
                }
                Text(title)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                if alignment == .trailing {
                    swatch
                }
            }
            Text("\(sats.btcSpacedFormatted) BTC")
                .font(.caption.weight(.medium))
                .monospacedDigit()
            if price > 0 {
                Text(USD(amount: BitcoinUnits.usd(sats: sats, price: price)).formatted)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .monospacedDigit()
            }
        }
    }

    private var swatch: some View {
        RoundedRectangle(cornerRadius: 2, style: .continuous)
            .fill(swatchColor)
            .frame(width: 6, height: 6)
    }
}
