import SwiftUI

/// The first-launch intro: swipeable pages on how to use the app, a notifications question, then the
/// choice between the new wallet and restoring one.
struct OnboardingIntroView: View {
    private let stabilityEnabled: Bool
    private let store: OnboardingIntroStoring
    private let asksNotifications: () async -> Bool
    /// Creates and starts the wallet; true once its node runs.
    private let createWallet: () async -> Bool
    private let onFinish: (OnboardingIntroExit) -> Void

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var pages: [OnboardingIntroPage]
    @State private var selection: OnboardingIntroPage
    @State private var isFinishing = false
    @State private var isWalletReady = false
    @State private var hasAgreed = false
    @State private var consentNudges = 0

    init(
        stabilityEnabled: Bool = BuildFeatures.stability,
        startPage: OnboardingIntroPage? = nil,
        store: OnboardingIntroStoring = OnboardingIntroStore(),
        asksNotifications: @escaping () async -> Bool = PushPermission.isUndetermined,
        createWallet: @escaping () async -> Bool,
        onFinish: @escaping (OnboardingIntroExit) -> Void
    ) {
        let pages = OnboardingIntro.pages(stabilityEnabled: stabilityEnabled, asksNotifications: true)
        self.stabilityEnabled = stabilityEnabled
        self.store = store
        self.asksNotifications = asksNotifications
        self.createWallet = createWallet
        self.onFinish = onFinish
        _pages = State(initialValue: pages)
        _selection = State(initialValue: startPage.flatMap { pages.contains($0) ? $0 : nil } ?? pages[0])
    }

    private var index: Int {
        pages.firstIndex(of: selection) ?? 0
    }

    var body: some View {
        VStack(spacing: 0) {
            skipButton

            TabView(selection: $selection) {
                ForEach(pages, id: \.self) { page in
                    OnboardingIntroPageView(page: page)
                        .environment(\.onboardingPageIsVisible, page == selection)
                        .tag(page)
                }
            }
            .tabViewStyle(.page(indexDisplayMode: .never))

            VStack(spacing: 16) {
                progressBeam
                consent
                actionButtons
            }
            .padding(.horizontal, 24)
            .padding(.bottom, 8)
        }
        .background(Color(uiColor: .systemBackground).ignoresSafeArea())
        .overlay {
            if isFinishing {
                Group {
                    if isWalletReady {
                        OnboardingFinishMoment()
                    } else {
                        OnboardingCreatingWallet()
                    }
                }
                .transition(.opacity)
            }
        }
        // A swipe on from Welcome before the agreement springs back, like Continue.
        .onChange(of: selection) { old, _ in
            guard !OnboardingIntro.canLeave(old, hasAgreed: hasAgreed) else { return }
            selection = old
            consentNudges += 1
        }
        .task {
            let asks = await asksNotifications()
            pages = OnboardingIntro.pages(stabilityEnabled: stabilityEnabled, asksNotifications: asks)
        }
    }

    private var skipButton: some View {
        let shows = OnboardingIntro.showsSkip(on: selection)
        return HStack {
            Spacer()
            Button(String(localized: "onboarding_skip", defaultValue: "Skip"), action: skip)
                .font(.subheadline.weight(.medium))
                .foregroundStyle(.secondary)
                .frame(minWidth: 44, minHeight: 44, alignment: .trailing)
                .padding(.horizontal, 24)
        }
        // Kept in the layout on the question pages so the pages do not jump.
        .opacity(shows ? 1 : 0)
        .disabled(!shows)
        .accessibilityHidden(!shows)
        .animation(OnboardingMotion.quick(reduceMotion), value: shows)
    }

    /// The signature level beam stands in for page dots.
    private var progressBeam: some View {
        OnboardingProgressBeam(progress: OnboardingIntro.progress(of: selection, in: pages))
            .accessibilityElement()
            .accessibilityLabel(String(
                localized: "onboarding_page_position",
                defaultValue: "Page \(index + 1) of \(pages.count)"
            ))
    }

    /// Kept in the layout on every page so the buttons never move; the help line shares its slot.
    private var consent: some View {
        let shows = OnboardingIntro.showsConsent(on: selection)
        return OnboardingConsentRow(hasAgreed: $hasAgreed, nudges: consentNudges)
            .opacity(shows ? 1 : 0)
            .accessibilityHidden(!shows)
            .allowsHitTesting(shows)
            // Centred on the agreement's 44-point row, not on the row plus its hint.
            .overlay(alignment: .top) {
                OnboardingHelpLine(isShown: OnboardingIntro.showsHelp(on: selection)).frame(minHeight: 44)
            }
    }

    private var actionButtons: some View {
        let secondary = OnboardingIntro.secondaryAction(on: selection)
        return VStack(spacing: 4) {
            Button { perform(OnboardingIntro.primaryAction(on: selection)) } label: {
                Text(label(for: OnboardingIntro.primaryAction(on: selection)))
                    .revealPrimaryButton()
            }
            // Kept in the layout on every page so the primary button never moves.
            Button { secondary.map(perform) } label: {
                Text(secondary.map(label(for:)) ?? " ")
                    .font(.body.weight(.semibold))
                    .foregroundStyle(Color.primary)
                    .frame(maxWidth: .infinity, minHeight: 44)
            }
            .opacity(secondary == nil ? 0 : 1)
            .disabled(secondary == nil)
            .accessibilityHidden(secondary == nil)
        }
        .disabled(isFinishing)
    }

    private func label(for action: OnboardingIntroAction) -> String {
        switch action {
        case .next:
            String(localized: "button_continue", defaultValue: "Continue")
        case .enableNotifications:
            String(localized: "onboarding_enable_notifications", defaultValue: "Turn on notifications")
        case .notNow:
            String(localized: "button_not_now", defaultValue: "Not now")
        case .createWallet:
            String(localized: "onboarding_create_wallet", defaultValue: "Create wallet")
        case .restore:
            String(localized: "onboarding_have_wallet", defaultValue: "I already have a wallet")
        }
    }

    private func perform(_ action: OnboardingIntroAction) {
        switch action {
        case .next, .notNow:
            advance()
        case .enableNotifications:
            Task {
                await PushPermission.request()
                advance()
            }
        case .createWallet:
            finish(.createWallet)
        case .restore:
            finish(.restore)
        }
    }

    private func advance() {
        guard OnboardingIntro.canLeave(selection, hasAgreed: hasAgreed) else { return consentNudges += 1 }
        guard index + 1 < pages.count else { return }
        withAnimation(OnboardingMotion.quick(reduceMotion)) {
            selection = pages[index + 1]
        }
    }

    private func skip() {
        guard OnboardingIntro.canLeave(selection, hasAgreed: hasAgreed) else { return consentNudges += 1 }
        guard let target = OnboardingIntro.skipTarget(from: selection, in: pages) else { return }
        withAnimation(OnboardingMotion.quick(reduceMotion)) {
            selection = target
        }
    }

    /// Restore leaves the intro open behind its screen, so cancelling it comes back here. A new wallet
    /// is created now: "Creating your wallet" shows until the start ends, then "Your wallet is ready" only
    /// if its node runs; a failed or offline start goes straight to the app's own error or offline screen.
    private func finish(_ exit: OnboardingIntroExit) {
        guard exit == .createWallet else { return onFinish(exit) }
        store.markFinished()
        withAnimation(OnboardingMotion.quick(reduceMotion)) { isFinishing = true }
        Task {
            let runs = await createWallet()
            guard OnboardingIntro.showsFinishMoment(after: exit, isWalletRunning: runs) else { return onFinish(exit) }
            withAnimation(OnboardingMotion.quick(reduceMotion)) { isWalletReady = true }
            try? await Task.sleep(for: .seconds(OnboardingIntro.finishMomentSeconds))
            onFinish(exit)
        }
    }
}

/// The intro above the startup screens, and the one place the wallet starts at launch: as before, except
/// while the intro waits for the wallet choice. Then "Create wallet" starts it, and "I already have a
/// wallet" opens the recovery phrase restore over the intro, which starts the restored wallet itself.
struct OnboardingIntroLayer: View {
    @Environment(AppState.self) private var appState
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    private let store: OnboardingIntroStoring
    // Decided once, before anything creates a wallet, so a fresh install still counts as new.
    @State private var showsIntro: Bool
    @State private var hasStarted = false
    @State private var wantsRestore = false
    @State private var showsRestore = false

    init(store: OnboardingIntroStoring = OnboardingIntroStore()) {
        self.store = store
        // Never in the unit-test host: its animations would run on the main thread under timing-sensitive tests.
        _showsIntro = State(initialValue: !Self.isTestHost && OnboardingIntro.showsAtLaunch(
            store: store,
            hasWallet: WalletFiles.existAtLaunch
        ))
    }

    private static let isTestHost = NSClassFromString("XCTestCase") != nil

    private var restoreCanOpen: Bool {
        let busy = appState.isNodeFlowInProgress
        return OnboardingIntro.restoreCanOpen(wantsRestore: wantsRestore, showsIntro: showsIntro, isNodeBusy: busy)
    }

    var body: some View {
        ZStack {
            Color.clear
            if showsIntro {
                OnboardingIntroView(store: store, createWallet: startWallet) { exit in
                    wantsRestore = exit == .restore
                    guard !wantsRestore else { return }
                    withAnimation(OnboardingMotion.quick(reduceMotion)) { showsIntro = false }
                }
                .transition(.opacity)
            }
        }
        .allowsHitTesting(showsIntro)
        .task {
            if showsIntro {
                store.markPending()
            }
            guard OnboardingIntro.runsLaunchStart(
                store: store,
                hasWallet: WalletFiles.existAtLaunch,
                isTestHost: Self.isTestHost
            ) else { return }
            await startWallet()
        }
        // Latched: the restore itself runs a node flow, and must not close its own screen.
        .onChange(of: restoreCanOpen) { _, canOpen in
            guard canOpen else { return }
            wantsRestore = false
            showsRestore = true
        }
        .sheet(isPresented: $showsRestore) {
            OnboardingRestoreSheet {
                store.markFinished()
                withAnimation(OnboardingMotion.quick(reduceMotion)) { showsIntro = false }
            }
        }
    }

    /// One start per launch: "Create wallet" waits for a flow that is still running (the launch start, or an
    /// interrupted restore's retry), then starts only if nothing started and no node runs.
    @discardableResult
    private func startWallet() async -> Bool {
        while appState.isNodeFlowInProgress {
            try? await Task.sleep(for: .milliseconds(200))
        }
        let isRunning = appState.nodeService.isRunning
        guard OnboardingIntro.startsWallet(hasStarted: hasStarted, isNodeRunning: isRunning) else { return isRunning }
        hasStarted = true
        await appState.start()
        return appState.nodeService.isRunning
    }
}

#Preview {
    OnboardingIntroView(createWallet: { false }, onFinish: { _ in })
}
