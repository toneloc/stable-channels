import SwiftUI

/// The Home balance and stability bar, in the app's own colours: the pill slides once from a small
/// dollar share to 70%, so the $86.47 received on the Add bitcoin page ends as $60.53 steady and
/// $25.94 in bitcoin.
struct OnboardingStabilityIllustration: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var fraction: CGFloat = Self.startFraction

    /// Under the first-payment cap, Constants.maxChannelUSD.
    private static let balanceUSD = 86.47
    private static let startFraction: CGFloat = 0.3
    private static let endFraction: CGFloat = 0.7
    private let barWidth: CGFloat = 248
    private let barHeight: CGFloat = 20
    private let thumbDiameter = BalanceBarTradeCalculator.defaultThumbDiameter

    var body: some View {
        OnboardingIllustrationStage {
            VStack(spacing: 20) {
                OnboardingMiniBalance(usd: Self.balanceUSD)
                VStack(spacing: 8) {
                    BalanceBarHeaderView(
                        visFrac: fraction,
                        isPressing: false,
                        hasSelectedFraction: true,
                        isAwakening: false,
                        atSellLimit: false,
                        maxSellUSD: 0,
                        showDepositPrompt: false
                    )
                    bar
                    sideLabels
                }
            }
            .padding(.vertical, 20)
            .padding(.horizontal, 24)
            .onboardingScreenCard()
            .padding(20)
        }
        .onOnboardingPageShown {
            guard !reduceMotion else { return fraction = Self.endFraction }
            withAnimation(OnboardingMotion.calm.delay(OnboardingMotion.calmSeconds)) {
                fraction = Self.endFraction
            }
        } reset: {
            fraction = Self.startFraction
        }
    }

    /// The Home bar drawn flat: dollars on the left, bitcoin on the right, split at the thumb.
    private var bar: some View {
        let thumbX = BalanceBarTradeCalculator.calculateThumbPosition(
            fraction: fraction,
            barWidth: barWidth,
            thumbDiameter: thumbDiameter
        )
        return ZStack(alignment: .leading) {
            Color.orange.opacity(0.85)
            Color.green.opacity(0.85)
                .frame(width: thumbX)
        }
        .frame(width: barWidth, height: barHeight)
        .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
        .frame(height: thumbDiameter)
        .overlay(alignment: .leading) {
            Circle()
                .fill(.white)
                .overlay(Circle().strokeBorder(Color.black.opacity(0.08), lineWidth: 1))
                .shadow(color: .black.opacity(0.16), radius: 4, y: 2)
                .frame(width: thumbDiameter, height: thumbDiameter)
                .offset(x: thumbX - thumbDiameter / 2)
        }
    }

    private var sideLabels: some View {
        HStack {
            HStack(spacing: 4) {
                Image(systemName: "shield.fill")
                Text(String(localized: "label_usd", defaultValue: "USD"))
            }
            .foregroundStyle(.green)
            Spacer()
            HStack(spacing: 4) {
                Text(String(localized: "label_btc", defaultValue: "BTC"))
                Image(systemName: "bitcoinsign.circle.fill")
            }
            .foregroundStyle(.orange)
        }
        .font(.caption.weight(.semibold))
        .frame(width: barWidth)
    }
}

#Preview {
    OnboardingStabilityIllustration()
        .padding(24)
}
