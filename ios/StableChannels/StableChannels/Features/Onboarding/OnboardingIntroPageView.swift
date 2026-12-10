import SafariServices
import SwiftUI

/// One intro page: illustration on top, then a short centered title and a line or two on how to use the app.
struct OnboardingIntroPageView: View {
    let page: OnboardingIntroPage

    /// Room under the panel for the tallest page's text (title over two lines, two lines of text) at
    /// the default size; it grows with Dynamic Type so the panel gives way before the text does.
    @ScaledMetric(relativeTo: .body) private var textRoom: CGFloat = 232

    private static let panelHeights: ClosedRange<CGFloat> = 240...420

    var body: some View {
        GeometryReader { proxy in
            // Same panel height on every page, so the picture never moves as you swipe.
            let panelHeight = min(
                max(proxy.size.height - textRoom, Self.panelHeights.lowerBound),
                Self.panelHeights.upperBound
            )
            // One screen when it fits; scrolls at large text sizes instead of truncating.
            ViewThatFits(in: .vertical) {
                content(panelHeight: panelHeight)
                    .frame(maxHeight: .infinity, alignment: .top)
                ScrollView {
                    content(panelHeight: panelHeight)
                        .padding(.vertical, 24)
                }
            }
        }
    }

    private func content(panelHeight: CGFloat) -> some View {
        VStack(spacing: 28) {
            illustration
                .frame(height: panelHeight)

            VStack(spacing: 12) {
                Text(title)
                    .font(.largeTitle.weight(.semibold))
                    .foregroundStyle(.primary)
                Text(subtitle)
                    .font(.body)
                    .foregroundStyle(.secondary)
                    .lineSpacing(4)
            }
            .multilineTextAlignment(.center)
            .fixedSize(horizontal: false, vertical: true)
            .accessibilityElement(children: .combine)
        }
        .frame(maxWidth: .infinity)
        .padding(.horizontal, 24)
        .padding(.top, 8)
    }

    @ViewBuilder
    private var illustration: some View {
        switch page {
        case .welcome: OnboardingWelcomeHero()
        case .addFunds: OnboardingAddFundsIllustration().onboardingAccents(.lightning, .bitcoinCoin)
        case .stability: OnboardingStabilityIllustration().onboardingAccents(.dollarCoin, .bitcoinCoin)
        case .control: OnboardingControlIllustration().onboardingAccents(.shield, .sparkle)
        case .notifications: OnboardingNotificationsIllustration().onboardingAccents(.sparkle, .lightning)
        // A new wallet's Home balance, still empty.
        case .ready:
            OnboardingIllustrationStage {
                OnboardingMiniBalance(usd: 0)
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 20)
                    .onboardingScreenCard()
                    .padding(.horizontal, 20)
            }
            .onboardingAccents(.bitcoinCoin, .dollarCoin)
        }
    }

    private var title: String {
        switch page {
        case .welcome:
            String(localized: "onboarding_welcome_title", defaultValue: "Stable Money. Your Bitcoin.")
        case .addFunds:
            String(localized: "onboarding_add_funds_title", defaultValue: "Add bitcoin")
        case .stability:
            String(localized: "onboarding_stability_title", defaultValue: "Keep some steady")
        case .control:
            String(localized: "onboarding_control_title", defaultValue: "You stay in control")
        case .notifications:
            Self.notificationsCopy(stabilityEnabled: BuildFeatures.stability).title
        case .ready:
            String(localized: "onboarding_ready_title", defaultValue: "Ready when you are")
        }
    }

    /// The notifications page in the build's own words: only a build with stability makes the small, frequent
    /// payments that keep a dollar balance steady.
    static func notificationsCopy(stabilityEnabled: Bool) -> (title: String, subtitle: String) {
        guard stabilityEnabled else {
            return (
                String(localized: "onboarding_notifications_title_payments", defaultValue: "Know when bitcoin arrives"),
                String(
                    localized: "onboarding_notifications_subtitle_payments",
                    defaultValue: "Turn on notifications to hear about payments as they come in, even with the app closed."
                )
            )
        }
        return (
            String(localized: "onboarding_notifications_title", defaultValue: "Stay connected to stay stable"),
            String(
                localized: "onboarding_notifications_subtitle",
                defaultValue: "Small, frequent payments keep your dollar balance steady. Turn on notifications to stay updated."
            )
        )
    }

    /// One-line captions end without a period; the two-sentence paragraph keeps its periods.
    private var subtitle: String {
        switch page {
        case .welcome:
            String(
                localized: "onboarding_welcome_subtitle",
                defaultValue: "Your keys, your bitcoin. No account needed."
            )
        case .addFunds:
            String(
                localized: "onboarding_add_funds_subtitle",
                defaultValue: "Tap Receive on Home for a Lightning invoice or a bitcoin address."
            )
        case .stability:
            String(
                localized: "onboarding_stability_target",
                defaultValue: "Slide the bar on Home to set your target in dollars."
            )
        case .control:
            String(
                localized: "onboarding_control_subtitle",
                defaultValue: "Back up your recovery phrase in Settings. Anyone with it can spend your bitcoin."
            )
        case .notifications:
            Self.notificationsCopy(stabilityEnabled: BuildFeatures.stability).subtitle
        case .ready:
            String(
                localized: "onboarding_ready_subtitle",
                defaultValue: "Create a new wallet, or restore one you already have."
            )
        }
    }
}

/// "I already have a wallet": only the recovery phrase screen, with the state it needs, not all of Backup.
/// It opens before any wallet exists; cancelling it leaves nothing behind.
struct OnboardingRestoreSheet: View {
    let onSuccess: () -> Void

    @State private var entry = RecoveryPhraseEntry()

    var body: some View {
        RestoreSeedSheet(
            entry: $entry,
            warnsAboutReplacing: false,
            onCancel: {},
            onSuccess: onSuccess
        )
    }
}

/// The Welcome page's agreement: a box that draws its check mark when tapped, then the policy link, which opens
/// in a sheet without ticking the box. Each rise of `nudges` (Continue tapped unticked) shifts the box briefly
/// and shows a one-line hint, also announced to VoiceOver.
struct OnboardingConsentRow: View {
    @Binding var hasAgreed: Bool
    let nudges: Int

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var offset: CGFloat = 0
    @State private var showsPolicy = false
    @State private var nudgeTask: Task<Void, Never>?

    private static let hint = String(localized: "onboarding_consent_hint", defaultValue: "Tick the box to continue")
    /// Parsed once: the row redraws on every frame of the nudge.
    private static let label: AttributedString = {
        let text = String(
            localized: "onboarding_consent",
            defaultValue: "I agree to the [privacy policy and terms of service](\(Constants.privacyPolicyURL))."
        )
        return (try? AttributedString(markdown: text)) ?? AttributedString(text)
    }()

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 4) {
                // The 44-point square around the box takes the tap, not just the 22-point box drawn in it.
                Button(action: toggle) {
                    box
                        .frame(width: 44, height: 44)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .offset(x: offset)
                .accessibilityLabel(String(
                    localized: "onboarding_consent_box",
                    defaultValue: "I agree to the privacy policy and terms of service"
                ))
                .accessibilityAddTraits(hasAgreed ? .isSelected : [])
                Text(Self.label)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .tint(.primary)
                    .environment(\.openURL, OpenURLAction { _ in
                        showsPolicy = true
                        return .handled
                    })
            }
            Text(Self.hint)
                .font(.footnote)
                .foregroundStyle(.secondary)
                .opacity(nudges > 0 && !hasAgreed ? 1 : 0)
                .accessibilityHidden(nudges == 0 || hasAgreed)
        }
        .onChange(of: nudges) { nudge() }
        .sheet(isPresented: $showsPolicy) {
            if let url = URL(string: Constants.privacyPolicyURL) {
                OnboardingPolicySheet(url: url).ignoresSafeArea()
            }
        }
    }

    private var box: some View {
        let shape = RoundedRectangle(cornerRadius: 6, style: .continuous)
        return shape
            .fill(hasAgreed ? Color.brandOrange : .clear)
            .overlay(shape.strokeBorder(hasAgreed ? Color.brandOrange : Color.secondary, lineWidth: 1.5))
            .overlay {
                OnboardingCheckMark()
                    .trim(from: 0, to: hasAgreed ? 1 : 0)
                    .stroke(.white, style: StrokeStyle(lineWidth: 2, lineCap: .round, lineJoin: .round))
                    .padding(6)
            }
            .frame(width: 22, height: 22)
    }

    private func toggle() {
        withAnimation(OnboardingMotion.quick(reduceMotion)) { hasAgreed.toggle() }
    }

    private func nudge() {
        AccessibilityNotification.Announcement(Self.hint).post()
        guard !reduceMotion else { return }
        // One shake at a time: a quick second tap restarts it instead of running two over each other.
        nudgeTask?.cancel()
        nudgeTask = Task {
            for shift: CGFloat in [6, -6, 0] {
                withAnimation(.easeInOut(duration: 0.08)) { offset = shift }
                guard await (try? Task.sleep(for: .milliseconds(80))) != nil else { return }
            }
        }
    }
}

/// The check mark drawn as one stroke, so trimming it draws it in.
private struct OnboardingCheckMark: Shape {
    func path(in rect: CGRect) -> Path {
        var path = Path()
        path.move(to: CGPoint(x: rect.minX, y: rect.midY))
        path.addLine(to: CGPoint(x: rect.minX + rect.width * 0.38, y: rect.maxY))
        path.addLine(to: CGPoint(x: rect.maxX, y: rect.minY))
        return path
    }
}

/// The policy page inside the app, with Safari's own Done button, so reading it never leaves onboarding.
private struct OnboardingPolicySheet: UIViewControllerRepresentable {
    let url: URL

    func makeUIViewController(context _: Context) -> SFSafariViewController { SFSafariViewController(url: url) }

    func updateUIViewController(_: SFSafariViewController, context _: Context) {}
}

/// The last page's help line under the beam, styled like the agreement; hidden, it keeps its room.
struct OnboardingHelpLine: View {
    let isShown: Bool
    private static let text: AttributedString = {
        let text = String(
            localized: "onboarding_ready_help",
            defaultValue: "Need help? Email [\(Constants.supportEmail)](mailto:\(Constants.supportEmail))"
        )
        return (try? AttributedString(markdown: text)) ?? AttributedString(text)
    }()

    var body: some View {
        Text(Self.text)
            .font(.footnote)
            .foregroundStyle(.secondary)
            .tint(.primary)
            .multilineTextAlignment(.center)
            .opacity(isShown ? 1 : 0)
            .accessibilityHidden(!isShown)
            .allowsHitTesting(isShown)
    }
}
