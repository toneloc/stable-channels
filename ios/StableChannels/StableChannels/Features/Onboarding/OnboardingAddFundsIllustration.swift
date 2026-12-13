import SwiftUI

/// Home with its Send and Receive buttons above the two Receive screens, each labeled with its way in.
/// The balance fills in once, to show that what you receive lands on Home.
struct OnboardingAddFundsIllustration: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var hasArrived = false

    /// Under the first-payment cap, Constants.maxChannelUSD.
    private static let receivedUSD = 86.47

    var body: some View {
        OnboardingIllustrationStage {
            // Tighter on shorter screens, so the whole picture and its corner accents stay in the panel.
            ViewThatFits(in: .vertical) {
                layout(compact: false)
                layout(compact: true)
            }
        }
        .onOnboardingPageShown {
            guard !reduceMotion else { return hasArrived = true }
            withAnimation(OnboardingMotion.calm.delay(OnboardingMotion.calmSeconds)) {
                hasArrived = true
            }
        } reset: {
            hasArrived = false
        }
    }

    private func layout(compact: Bool) -> some View {
        VStack(spacing: compact ? 12 : 20) {
            home
            HStack(spacing: 12) {
                receiveScreen(
                    way: String(localized: "payment_type_lightning", defaultValue: "Lightning"),
                    title: String(localized: "title_receive", defaultValue: "Receive"),
                    caption: String(localized: "label_your_invoice", defaultValue: "Your Lightning Invoice"),
                    showsOnchainLink: true,
                    compact: compact
                )
                receiveScreen(
                    way: String(localized: "payment_type_on_chain", defaultValue: "Onchain"),
                    title: String(localized: "title_on_chain_receive", defaultValue: "Onchain Receive"),
                    caption: String(localized: "label_your_address", defaultValue: "Your Bitcoin Address"),
                    showsOnchainLink: false,
                    compact: compact
                )
            }
        }
        .padding(.horizontal, 20)
        .padding(.vertical, compact ? 4 : 20)
    }

    private var home: some View {
        VStack(spacing: 16) {
            OnboardingMiniBalance(usd: hasArrived ? Self.receivedUSD : 0, finalUSD: Self.receivedUSD)
            HomeActionButtonsView(
                hasReadyChannel: false,
                onSend: {},
                onReceive: {},
                onBuy: nil,
                onSell: nil
            )
        }
        .padding(16)
        .onboardingScreenCard()
    }

    private func receiveScreen(
        way: String,
        title: String,
        caption: String,
        showsOnchainLink: Bool,
        compact: Bool
    ) -> some View {
        VStack(spacing: 8) {
            Text(way)
                .font(.caption2.weight(.semibold))
                .foregroundStyle(.secondary)
                .textCase(.uppercase)
                .tracking(0.6)
            screen(title: title, caption: caption, showsOnchainLink: showsOnchainLink, compact: compact)
        }
    }

    private func screen(title: String, caption: String, showsOnchainLink: Bool, compact: Bool) -> some View {
        VStack(spacing: 8) {
            Text(title)
                .font(.caption2.weight(.semibold))
                .frame(maxWidth: .infinity)
                .overlay(alignment: .trailing) {
                    // The Receive toolbar's way to onchain.
                    if showsOnchainLink {
                        Image(systemName: "link")
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(Color.accentColor)
                    }
                }
            Image(systemName: "qrcode")
                .font(.system(size: compact ? 40 : 56, weight: .light))
                .foregroundStyle(.primary)
            Text(caption)
                .font(.system(size: 10))
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .minimumScaleFactor(0.8)
        }
        .padding(12)
        .onboardingScreenCard()
    }
}

#Preview {
    OnboardingAddFundsIllustration()
        .padding(24)
}
