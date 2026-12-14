import SwiftUI

/// The area every intro illustration sits in, right on the page background, so the pages read as one set.
/// It fills the height the page gives it; the content stays centered.
struct OnboardingIllustrationStage<Content: View>: View {
    @ViewBuilder let content: Content

    var body: some View {
        content
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            // A picture of the app, not the app: nothing in it reacts to taps or VoiceOver.
            .allowsHitTesting(false)
            .accessibilityHidden(true)
    }
}

extension EnvironmentValues {
    /// Whether this intro page is the one on screen. The paging view builds the pages beside it ahead of time.
    @Entry var onboardingPageIsVisible = true
}

extension View {
    /// Plays a picture's motion each time its page comes on screen and resets it when the page leaves. The
    /// paging view builds the next page ahead of time, so `onAppear` would play the motion before it is seen.
    func onOnboardingPageShown(play: @escaping () -> Void, reset: @escaping () -> Void) -> some View {
        modifier(OnboardingPageShown(play: play, reset: reset))
    }
}

private struct OnboardingPageShown: ViewModifier {
    @Environment(\.onboardingPageIsVisible) private var isVisible
    let play: () -> Void
    let reset: () -> Void

    func body(content: Content) -> some View {
        content.onChange(of: isVisible, initial: true) { _, visible in
            visible ? play() : reset()
        }
    }
}

extension View {
    /// A piece of an app screen as a raised card: white in light mode, the app's dark card gray in dark
    /// mode, so it stands off the page in both.
    func onboardingScreenCard(cornerRadius: CGFloat = 20) -> some View {
        onboardingHairlineCard(cornerRadius: cornerRadius)
            .shadow(color: .black.opacity(0.08), radius: 18, y: 8)
    }

    /// A filled rounded card edged with a faint hairline, the base of every card in the intro pictures.
    func onboardingHairlineCard(
        fill: Color = Color(uiColor: .secondarySystemGroupedBackground),
        cornerRadius: CGFloat
    ) -> some View {
        background(fill, in: RoundedRectangle(cornerRadius: cornerRadius, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
                    .strokeBorder(Color.primary.opacity(0.08), lineWidth: 1)
            )
    }
}

/// The Total Balance heading of Home, in miniature, rolling its digits the way Home does. The width of
/// `finalUSD` is kept from the start, so the digits roll in place and "USD" never moves.
struct OnboardingMiniBalance: View {
    let usd: Double
    var finalUSD: Double?

    private let font = Font.system(size: 28, weight: .semibold, design: .rounded)

    var body: some View {
        VStack(spacing: 4) {
            Text(String(localized: "label_total_balance", defaultValue: "Total Balance"))
                .font(.caption2)
                .foregroundStyle(.secondary)
            HStack(alignment: .firstTextBaseline, spacing: 4) {
                ZStack(alignment: .trailing) {
                    Text((finalUSD ?? usd).usdFormatted)
                        .font(font.monospacedDigit())
                        .hidden()
                    RollingDigitLabel(text: usd.usdFormatted, value: usd, font: font)
                }
                Text(String(localized: "label_usd", defaultValue: "USD"))
                    .font(.system(size: 13, weight: .semibold, design: .rounded))
                    .foregroundStyle(.secondary)
            }
        }
    }
}

/// The intro moves on one curve at two speeds: quick for steps, calm for settling.
enum OnboardingMotion {
    static let quickSeconds = 0.3
    static let calmSeconds = 0.8
    static let quick = Animation.easeInOut(duration: quickSeconds)
    static let calm = Animation.easeInOut(duration: calmSeconds)

    /// The quick curve, or none with Reduce Motion on.
    static func quick(_ reduceMotion: Bool) -> Animation? {
        reduceMotion ? nil : quick
    }
}

/// The intro's progress as a level beam: a thin line, filled in orange as you go.
struct OnboardingProgressBeam: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    let progress: Double

    var body: some View {
        Capsule()
            .fill(Color.primary.opacity(0.12))
            .overlay(alignment: .leading) {
                GeometryReader { proxy in
                    Capsule()
                        .fill(Color.brandOrange)
                        .frame(width: proxy.size.width * progress)
                }
            }
            .frame(width: 120, height: 4)
            .animation(OnboardingMotion.quick(reduceMotion), value: progress)
    }
}

/// A bold flat object from the app's world, for the collage around the intro pictures.
enum OnboardingAccent {
    case bitcoinCoin, dollarCoin, lightning, link, shield, priceLine, qrTile, sparkle
}

/// One accent object, drawn flat with a small solid shadow; `size` is its height.
struct OnboardingAccentView: View {
    let accent: OnboardingAccent
    let size: CGFloat

    var body: some View {
        switch accent {
        case .bitcoinCoin: coin("bitcoinsign", fill: .brandOrange)
        case .dollarCoin: coin("dollarsign", fill: .green)
        case .lightning: tile("bolt.fill", fill: .sendBlue, width: size)
        case .link: tile("link", fill: .receiveGreen, width: size * 1.6)
        case .shield: tile("lock.shield.fill", fill: .appIconCharcoal, width: size)
        case .priceLine: priceLine
        case .qrTile: card { Image(systemName: "qrcode").font(.system(size: size * 0.6)).foregroundStyle(.primary) }
        case .sparkle:
            Image(systemName: "sparkle")
                .font(.system(size: size, weight: .semibold))
                .foregroundStyle(Color.brandOrange)
        }
    }

    private func coin(_ symbol: String, fill: Color) -> some View {
        Circle()
            .fill(fill)
            .frame(width: size, height: size)
            .overlay { glyph(symbol) }
            .solidShadow()
    }

    private func tile(_ symbol: String, fill: Color, width: CGFloat) -> some View {
        RoundedRectangle(cornerRadius: size * 0.28, style: .continuous)
            .fill(fill)
            .frame(width: width, height: size)
            .overlay { glyph(symbol) }
            .solidShadow()
    }

    private func glyph(_ symbol: String) -> some View {
        Image(systemName: symbol)
            .font(.system(size: size * 0.48, weight: .bold))
            .foregroundStyle(.white)
    }

    private var priceLine: some View {
        card {
            Path { path in
                path.move(to: CGPoint(x: 0, y: 0.8))
                path.addLine(to: CGPoint(x: 0.3, y: 0.55))
                path.addLine(to: CGPoint(x: 0.5, y: 0.65))
                path.addLine(to: CGPoint(x: 1, y: 0.15))
            }
            .applying(CGAffineTransform(scaleX: size, y: size * 0.6))
            .stroke(Color.trendPositive, style: StrokeStyle(lineWidth: 3, lineCap: .round, lineJoin: .round))
            .frame(width: size, height: size * 0.6)
        }
    }

    private func card(@ViewBuilder _ content: () -> some View) -> some View {
        content()
            .padding(size * 0.2)
            .onboardingHairlineCard(cornerRadius: size * 0.28)
            .solidShadow()
    }
}

extension View {
    /// A small hard shadow straight down: depth without a blur or glow.
    func solidShadow() -> some View {
        shadow(color: .black.opacity(0.14), radius: 0, y: 3)
    }

    /// One or two calm accents beside a page's picture, static, in the welcome collage's family.
    func onboardingAccents(_ first: OnboardingAccent, _ second: OnboardingAccent) -> some View {
        overlay(alignment: .topTrailing) {
            OnboardingAccentView(accent: first, size: 40)
                .rotationEffect(.degrees(10))
                .padding(.trailing, 8)
        }
        .overlay(alignment: .bottomLeading) {
            OnboardingAccentView(accent: second, size: 32)
                .rotationEffect(.degrees(-8))
                .padding(.leading, 8)
        }
    }
}

/// "Your wallet is ready": the level beam fills to the end and settles, then a calm check mark
/// appears above it, before the intro fades to the wallet. Reduce Motion shows it complete.
struct OnboardingFinishMoment: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var isComplete = false

    var body: some View {
        let text = String(localized: "onboarding_wallet_ready", defaultValue: "Your wallet is ready")
        let complete = isComplete || reduceMotion
        VStack(spacing: 24) {
            Image(systemName: "checkmark")
                .font(.system(size: 44, weight: .semibold))
                .foregroundStyle(Color.brandOrange)
                .opacity(complete ? 1 : 0)
                .scaleEffect(complete ? 1 : 0.92)
                .accessibilityHidden(true)
            OnboardingProgressBeam(progress: complete ? 1 : 0)
                .accessibilityHidden(true)
            Text(text)
                .font(.title2.weight(.semibold))
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Color(uiColor: .systemBackground).ignoresSafeArea())
        .onAppear {
            AccessibilityNotification.Announcement(text).post()
            withAnimation(OnboardingMotion.calm) { isComplete = true }
        }
    }
}

/// "Creating your wallet": from "Create wallet" until the new seed is on disk, a calm spinner, then
/// the finish moment takes over.
struct OnboardingCreatingWallet: View {
    var body: some View {
        let text = String(localized: "onboarding_creating_wallet", defaultValue: "Creating your wallet")
        VStack(spacing: 24) {
            ProgressView()
                .controlSize(.large)
            Text(text)
                .font(.title2.weight(.semibold))
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Color(uiColor: .systemBackground).ignoresSafeArea())
        .accessibilityElement(children: .combine)
        .onAppear { AccessibilityNotification.Announcement(text).post() }
    }
}
