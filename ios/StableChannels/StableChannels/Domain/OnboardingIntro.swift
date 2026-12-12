import Foundation

/// One page of the first-launch intro, in the order the user swipes through them.
enum OnboardingIntroPage: CaseIterable, Hashable {
    case welcome, addFunds, stability, notifications, control, ready
}

/// What a button at the bottom of an intro page does.
enum OnboardingIntroAction: Equatable {
    case next, enableNotifications, notNow, createWallet, restore
}

/// How the user leaves the intro.
enum OnboardingIntroExit: Equatable {
    case createWallet, restore
}

/// Decides which intro pages a build shows, what each page offers, and whether the intro opens at launch.
enum OnboardingIntro {
    /// How long "Your wallet is ready" stays before the intro fades to the app.
    static let finishMomentSeconds = 1.2

    /// The stability page only appears in builds that have stability; the notifications page only
    /// while the app has not yet asked for notification permission.
    static func pages(stabilityEnabled: Bool, asksNotifications: Bool) -> [OnboardingIntroPage] {
        OnboardingIntroPage.allCases.filter {
            ($0 != .stability || stabilityEnabled) && ($0 != .notifications || asksNotifications)
        }
    }

    /// How far along the beam fills on a page: a share of the pages, full on the last one.
    static func progress(of page: OnboardingIntroPage, in pages: [OnboardingIntroPage]) -> Double {
        guard let index = pages.firstIndex(of: page) else { return 0 }
        return Double(index + 1) / Double(pages.count)
    }

    static func primaryAction(on page: OnboardingIntroPage) -> OnboardingIntroAction {
        switch page {
        case .notifications: .enableNotifications
        case .ready: .createWallet
        default: .next
        }
    }

    /// Restoring is offered on the last page, next to creating: no wallet exists until one is chosen.
    static func secondaryAction(on page: OnboardingIntroPage) -> OnboardingIntroAction? {
        switch page {
        case .notifications: .notNow
        case .ready: .restore
        default: nil
        }
    }

    /// The agreement to the Privacy Policy sits under the first page only.
    static func showsConsent(on page: OnboardingIntroPage) -> Bool {
        page == .welcome
    }

    /// The last page offers a way to reach a person before choosing create or restore.
    static func showsHelp(on page: OnboardingIntroPage) -> Bool {
        page == .ready
    }

    /// Continue, Skip and swiping on from Welcome wait for the ticked agreement. It is not stored, so a
    /// relaunch mid-intro asks again.
    static func canLeave(_ page: OnboardingIntroPage, hasAgreed: Bool) -> Bool {
        !showsConsent(on: page) || hasAgreed
    }

    /// Pages with a question on them must be answered, so Skip is only on the pages that explain.
    static func showsSkip(on page: OnboardingIntroPage) -> Bool {
        secondaryAction(on: page) == nil
    }

    /// Skip jumps to the next page with a question, so permission and the wallet choice are still asked.
    static func skipTarget(from page: OnboardingIntroPage, in pages: [OnboardingIntroPage]) -> OnboardingIntroPage? {
        guard let index = pages.firstIndex(of: page) else { return nil }
        return pages[(index + 1)...].first { !showsSkip(on: $0) }
    }

    /// "Your wallet is ready" only when it is true: a new wallet was chosen and its node runs. A seed on
    /// disk is not enough, since it is saved before a start that can still fail.
    static func showsFinishMoment(after exit: OnboardingIntroExit, isWalletRunning: Bool) -> Bool {
        exit == .createWallet && isWalletRunning
    }

    /// Never once finished or skipped. Shows on a fresh install, and again if the app was closed
    /// mid-intro (pending), but never for a wallet that existed before the intro, so updaters skip it.
    static func shouldShow(hasFinished: Bool, isPending: Bool, hasWallet: Bool) -> Bool {
        !hasFinished && (isPending || !hasWallet)
    }

    /// The launch request for notification permission waits while the intro shows, since the intro
    /// asks on its own page; every other launch asks as before.
    static func asksNotificationsAtLaunch(store: OnboardingIntroStoring, hasWallet: Bool) -> Bool {
        !showsAtLaunch(store: store, hasWallet: hasWallet)
    }

    /// The wallet starts at launch unless the intro is waiting for the wallet choice: until the user
    /// creates or restores one, nothing is created and no node runs. A wallet on disk always starts,
    /// and so does a finished intro, since "Create wallet" finished it before the seed was saved.
    static func startsWalletAtLaunch(store: OnboardingIntroStoring, hasWallet: Bool) -> Bool {
        hasWallet || store.hasFinished
    }

    /// The layer's own launch start: as `startsWalletAtLaunch`, never in the unit-test host, where a running
    /// node and the intro's animations would disturb timing-sensitive tests.
    static func runsLaunchStart(store: OnboardingIntroStoring, hasWallet: Bool, isTestHost: Bool) -> Bool {
        !isTestHost && startsWalletAtLaunch(store: store, hasWallet: hasWallet)
    }

    /// One wallet start per launch, and none over a node already running: an interrupted restore's retry
    /// can start one without the layer.
    static func startsWallet(hasStarted: Bool, isNodeRunning: Bool) -> Bool {
        !hasStarted && !isNodeRunning
    }

    /// "I already have a wallet" waits while a node flow runs (a launch start), so restore never races it,
    /// and is dropped once the intro closed: Create wallet ended it, and Home must not get the sheet.
    static func restoreCanOpen(wantsRestore: Bool, showsIntro: Bool, isNodeBusy: Bool) -> Bool {
        wantsRestore && showsIntro && !isNodeBusy
    }

    /// Whether the intro shows at this launch, read from the store. Only a query: the layer marks the
    /// intro pending itself, before anything creates a wallet, so a launch killed mid-intro shows it again.
    static func showsAtLaunch(store: OnboardingIntroStoring, hasWallet: Bool) -> Bool {
        shouldShow(hasFinished: store.hasFinished, isPending: store.isPending, hasWallet: hasWallet)
    }
}

/// Where the app remembers the intro is under way or done; the app stores it in UserDefaults.
protocol OnboardingIntroStoring: AnyObject {
    var hasFinished: Bool { get }
    var isPending: Bool { get }
    func markPending()
    /// Finished or skipped: also clears pending.
    func markFinished()
}
