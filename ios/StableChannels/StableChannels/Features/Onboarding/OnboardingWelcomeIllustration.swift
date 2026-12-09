import SwiftUI

/// The official mark, level and unaltered, as the launch screen draws it. On appear it fades in and
/// rises a few points; Reduce Motion shows it in place at once.
struct OnboardingMark: View {
    var size: CGFloat = 120

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var hasAppeared = false

    var body: some View {
        let shown = hasAppeared || reduceMotion
        // Level from the first frame: the mark itself never sways here.
        UnifiedBalanceLaunchView(
            isSyncComplete: true,
            size: size,
            kinematics: BalanceScaleKinematics(settleDuration: 0)
        )
        .opacity(shown ? 1 : 0)
        .offset(y: shown ? 0 : 8)
        .accessibilityHidden(true)
        .onAppear {
            withAnimation(OnboardingMotion.calm) { hasAppeared = true }
        }
    }
}

/// The welcome hero: the official mark at the centre with objects from the app's world placed
/// around it, slightly turned and overlapping, popping in one after another once.
struct OnboardingWelcomeHero: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var hasAppeared = false

    /// Accent, height, offset from the centre and turn, laid out on a 320 by 320 canvas.
    private static let pieces: [(OnboardingAccent, CGFloat, CGSize, Double)] = [
        (.bitcoinCoin, 64, CGSize(width: -112, height: -96), -12),
        (.lightning, 52, CGSize(width: 116, height: -104), 10),
        (.priceLine, 40, CGSize(width: 8, height: -136), -6),
        (.shield, 52, CGSize(width: -124, height: 64), -8),
        (.dollarCoin, 48, CGSize(width: 124, height: 60), 8),
        (.link, 32, CGSize(width: -20, height: 124), 14),
        (.qrTile, 40, CGSize(width: 76, height: 128), 12),
        (.sparkle, 16, CGSize(width: -60, height: -140), 0),
        (.sparkle, 12, CGSize(width: 148, height: -24), 0),
        (.sparkle, 16, CGSize(width: -152, height: -8), 0)
    ]
    private static let canvas: CGFloat = 320

    var body: some View {
        OnboardingIllustrationStage {
            GeometryReader { proxy in
                let fit = min(1, min(proxy.size.width, proxy.size.height) / Self.canvas)
                ZStack {
                    ForEach(Self.pieces.indices, id: \.self) { index in
                        let piece = Self.pieces[index]
                        let shown = hasAppeared || reduceMotion
                        OnboardingAccentView(accent: piece.0, size: piece.1)
                            .rotationEffect(.degrees(piece.3))
                            .scaleEffect(shown ? 1 : 0.6)
                            .opacity(shown ? 1 : 0)
                            .animation(
                                OnboardingMotion.quick.delay(Double(index) * 0.06),
                                value: hasAppeared
                            )
                            .offset(piece.2)
                    }
                    OnboardingMark()
                }
                .frame(width: Self.canvas, height: Self.canvas)
                .scaleEffect(fit)
                .frame(width: proxy.size.width, height: proxy.size.height)
            }
        }
        .onAppear { hasAppeared = true }
    }
}

/// A big bell in the brand orange that rings, and with each ring one of the app's notifications drops
/// in below it, in the exact words its notification extension posts; the badge counts them. Reduce
/// Motion shows the bell still with both notifications in place.
struct OnboardingNotificationsIllustration: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var swing: Double = 0
    @State private var arrived = 0

    // Real moves of the $60.53 kept steady on the stability page, from the bundled price history: the
    // close fell from $78,288.60 to $76,542.00 (2.23%) on 2026-09-10, so the LSP paid $1.35; it rose to
    // $77,219.20 (0.88%) on 2026-09-11, so the wallet paid $0.54, 694 sats at that price.
    private static let receivedUSD = 1.35
    private static let sentSats: UInt64 = 694
    private static let sentUSD = 0.54
    private let copy = StabilityNotificationCopy.current

    private var banners: [(title: String, body: String)] {
        [
            // The extension's received body: String(format: "$%.2f received", usd).
            (copy.receivedTitle, String(format: "$%.2f received", Self.receivedUSD)),
            (copy.sentTitle, copy.sentBody(sats: Self.sentSats, dollars: Self.sentUSD))
        ]
    }

    private var shownCount: Int { reduceMotion ? banners.count : arrived }

    var body: some View {
        OnboardingIllustrationStage {
            // A shorter bell on small screens, so both notifications always fit under it.
            ViewThatFits(in: .vertical) {
                scene(bellSize: 110)
                scene(bellSize: 72)
            }
        }
        .task {
            guard !reduceMotion else { return }
            // Swiping away cancels the task; the throwing sleep stops it there, so it never sets
            // state after onDisappear has reset it.
            do {
                for index in banners.indices {
                    try await Task.sleep(for: .seconds(OnboardingMotion.quickSeconds))
                    for angle: Double in [14, -12, 9, -6, 3, 0] {
                        withAnimation(.easeInOut(duration: 0.12)) { swing = angle }
                        try await Task.sleep(for: .milliseconds(120))
                    }
                    withAnimation(OnboardingMotion.calm) { arrived = index + 1 }
                    try await Task.sleep(for: .seconds(1))
                }
            } catch {}
        }
        .onDisappear {
            swing = 0
            arrived = 0
        }
    }

    private func scene(bellSize: CGFloat) -> some View {
        VStack(spacing: 12) {
            bell(size: bellSize)
            VStack(spacing: 8) {
                ForEach(Array(banners.enumerated()), id: \.offset) { index, banner in
                    let shown = index < shownCount
                    OnboardingNotificationBanner(title: banner.title, message: banner.body)
                        .opacity(shown ? 1 : 0)
                        .offset(y: shown ? 0 : -12)
                }
            }
            .padding(.horizontal, 20)
        }
    }

    private func bell(size: CGFloat) -> some View {
        ZStack(alignment: .topTrailing) {
            OnboardingBell()
                .rotationEffect(.degrees(swing), anchor: .top)
            Circle()
                .fill(Color.red)
                .frame(width: size * 0.28, height: size * 0.28)
                .overlay(Text(verbatim: "\(max(shownCount, 1))").font(.subheadline.bold()).foregroundStyle(.white))
                .solidShadow()
                .offset(x: 4, y: 6)
                .scaleEffect(shownCount > 0 ? 1 : 0.01)
        }
        .frame(width: size, height: size)
    }
}

/// The bell drawn from plain shapes: knob, dome, rim and clapper, flat with a soft highlight.
private struct OnboardingBell: View {
    var body: some View {
        GeometryReader { proxy in
            let side = min(proxy.size.width, proxy.size.height)
            ZStack {
                Circle()
                    .fill(Color.brandOrange.opacity(0.85))
                    .frame(width: side * 0.16)
                    .position(x: side * 0.5, y: side * 0.88)
                Circle()
                    .fill(Color.brandOrange)
                    .frame(width: side * 0.12)
                    .position(x: side * 0.5, y: side * 0.1)
                OnboardingBellDome()
                    .fill(Color.brandOrange)
                Capsule()
                    .fill(.white.opacity(0.35))
                    .frame(width: side * 0.07, height: side * 0.3)
                    .rotationEffect(.degrees(18))
                    .position(x: side * 0.34, y: side * 0.4)
                Capsule()
                    .fill(Color.brandOrange)
                    .overlay(Capsule().fill(.black.opacity(0.12)))
                    .frame(width: side * 0.88, height: side * 0.12)
                    .position(x: side * 0.5, y: side * 0.77)
            }
            .frame(width: side, height: side)
        }
        .compositingGroup()
        .solidShadow()
    }
}

/// The bell's dome: rounded on top, flaring out to the rim.
private struct OnboardingBellDome: Shape {
    func path(in rect: CGRect) -> Path {
        let w = rect.width, h = rect.height
        var path = Path()
        path.move(to: CGPoint(x: w * 0.1, y: h * 0.78))
        path.addCurve(
            to: CGPoint(x: w * 0.5, y: h * 0.14),
            control1: CGPoint(x: w * 0.24, y: h * 0.62),
            control2: CGPoint(x: w * 0.18, y: h * 0.14)
        )
        path.addCurve(
            to: CGPoint(x: w * 0.9, y: h * 0.78),
            control1: CGPoint(x: w * 0.82, y: h * 0.14),
            control2: CGPoint(x: w * 0.76, y: h * 0.62)
        )
        path.closeSubpath()
        return path
    }
}

/// One Lock Screen notification in miniature: app icon, app name, time, title and message.
private struct OnboardingNotificationBanner: View {
    let title: String
    let message: String

    var body: some View {
        HStack(alignment: .top, spacing: 12) {
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(Color.appIconCharcoal)
                .frame(width: 36, height: 36)
                .overlay {
                    UnifiedBalanceLaunchView(
                        isSyncComplete: true,
                        size: 24,
                        kinematics: BalanceScaleKinematics(settleDuration: 0)
                    )
                }
            VStack(alignment: .leading, spacing: 2) {
                HStack {
                    Text(String(localized: "app_name", defaultValue: "Stable Channels"))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Spacer()
                    Text(String(localized: "onboarding_notification_time", defaultValue: "now"))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Text(title)
                    .font(.subheadline.weight(.semibold))
                Text(message)
                    .font(.subheadline)
                    .lineLimit(2)
            }
        }
        .padding(12)
        .background(
            Color(uiColor: .secondarySystemBackground),
            in: RoundedRectangle(cornerRadius: 13, style: .continuous)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 13, style: .continuous)
                .strokeBorder(Color.primary.opacity(0.08), lineWidth: 1)
        )
    }
}

#Preview {
    OnboardingMark()
}

#Preview("Notifications") {
    OnboardingNotificationsIllustration()
        .frame(height: 420)
}
