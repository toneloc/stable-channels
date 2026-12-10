@testable import StableChannels
import XCTest

final class OnboardingIntroTests: XCTestCase {
    // MARK: - Pages per build

    func testStabilityBuildShowsAllSixPagesInOrder() {
        XCTAssertEqual(
            OnboardingIntro.pages(stabilityEnabled: true, asksNotifications: true),
            [.welcome, .addFunds, .stability, .notifications, .control, .ready]
        )
    }

    func testBuildWithoutStabilityLeavesOutOnlyTheStabilityPage() {
        XCTAssertEqual(
            OnboardingIntro.pages(stabilityEnabled: false, asksNotifications: true),
            [.welcome, .addFunds, .notifications, .control, .ready]
        )
    }

    func testNotificationsPageLeftOutOnceThePermissionIsAnswered() {
        XCTAssertEqual(
            OnboardingIntro.pages(stabilityEnabled: true, asksNotifications: false),
            [.welcome, .addFunds, .stability, .control, .ready]
        )
    }

    // MARK: - Progress beam

    func testBeamFillsAShareOfThePagesSoFar() {
        let pages = OnboardingIntro.pages(stabilityEnabled: false, asksNotifications: false)
        XCTAssertEqual(OnboardingIntro.progress(of: .welcome, in: pages), 0.25)
        XCTAssertEqual(OnboardingIntro.progress(of: .control, in: pages), 0.75)
    }

    func testBeamIsFullOnTheLastPage() {
        let pages = OnboardingIntro.pages(stabilityEnabled: true, asksNotifications: true)
        XCTAssertEqual(OnboardingIntro.progress(of: .ready, in: pages), 1)
    }

    func testBeamIsEmptyForAPageNotShown() {
        let pages = OnboardingIntro.pages(stabilityEnabled: false, asksNotifications: false)
        XCTAssertEqual(OnboardingIntro.progress(of: .stability, in: pages), 0)
    }

    // MARK: - Buttons per page

    func testExplainingPagesOnlyContinue() {
        for page in [OnboardingIntroPage.welcome, .addFunds, .stability, .control] {
            XCTAssertEqual(OnboardingIntro.primaryAction(on: page), .next)
            XCTAssertNil(OnboardingIntro.secondaryAction(on: page))
        }
    }

    func testNotificationsPageAsksWithNotNowBeside() {
        XCTAssertEqual(OnboardingIntro.primaryAction(on: .notifications), .enableNotifications)
        XCTAssertEqual(OnboardingIntro.secondaryAction(on: .notifications), .notNow)
    }

    func testLastPageCreatesTheWalletOrOpensRestore() {
        XCTAssertEqual(OnboardingIntro.primaryAction(on: .ready), .createWallet)
        XCTAssertEqual(OnboardingIntro.secondaryAction(on: .ready), .restore)
    }

    // MARK: - Consent

    func testConsentOnlyOnTheWelcomePage() {
        XCTAssertTrue(OnboardingIntro.showsConsent(on: .welcome))
        for page in OnboardingIntroPage.allCases where page != .welcome {
            XCTAssertFalse(OnboardingIntro.showsConsent(on: page))
        }
    }

    func testOnlyTheLastPageOffersHelp() {
        XCTAssertTrue(OnboardingIntro.showsHelp(on: .ready))
        for page in OnboardingIntroPage.allCases where page != .ready {
            XCTAssertFalse(OnboardingIntro.showsHelp(on: page))
        }
    }

    func testWelcomeWaitsForTheTickedAgreement() {
        XCTAssertFalse(OnboardingIntro.canLeave(.welcome, hasAgreed: false))
        XCTAssertTrue(OnboardingIntro.canLeave(.welcome, hasAgreed: true))
    }

    func testLaterPagesNeverWaitForTheAgreement() {
        for page in OnboardingIntroPage.allCases where page != .welcome {
            XCTAssertTrue(OnboardingIntro.canLeave(page, hasAgreed: false))
        }
    }

    // MARK: - Skip

    func testSkipOnlyOnExplainingPages() {
        XCTAssertTrue(OnboardingIntro.showsSkip(on: .welcome))
        XCTAssertTrue(OnboardingIntro.showsSkip(on: .control))
        XCTAssertFalse(OnboardingIntro.showsSkip(on: .notifications))
        XCTAssertFalse(OnboardingIntro.showsSkip(on: .ready))
    }

    func testSkipLandsOnTheNotificationsQuestionFirst() {
        let pages = OnboardingIntro.pages(stabilityEnabled: true, asksNotifications: true)
        XCTAssertEqual(OnboardingIntro.skipTarget(from: .welcome, in: pages), .notifications)
    }

    func testSkipLandsOnTheWalletChoiceOnceNotificationsAreAnswered() {
        let pages = OnboardingIntro.pages(stabilityEnabled: true, asksNotifications: false)
        XCTAssertEqual(OnboardingIntro.skipTarget(from: .welcome, in: pages), .ready)
    }

    /// Skip after the notifications question goes on to the wallet choice, never back to the question.
    func testSkipAfterTheNotificationsQuestionGoesToTheWalletChoice() {
        let pages = OnboardingIntro.pages(stabilityEnabled: true, asksNotifications: true)
        XCTAssertEqual(OnboardingIntro.skipTarget(from: .control, in: pages), .ready)
    }

    // MARK: - Finish moment

    func testWalletReadyMomentAfterCreatingAWallet() {
        XCTAssertTrue(OnboardingIntro.showsFinishMoment(after: .createWallet, hasWallet: true))
    }

    func testNoWalletReadyMomentWhenTheWalletIsNotOnDiskYet() {
        XCTAssertFalse(OnboardingIntro.showsFinishMoment(after: .createWallet, hasWallet: false))
    }

    func testNoWalletReadyMomentBeforeRestoring() {
        XCTAssertFalse(OnboardingIntro.showsFinishMoment(after: .restore, hasWallet: true))
    }

    func testWalletReadyMomentLastsAboutASecond() {
        XCTAssertEqual(OnboardingIntro.finishMomentSeconds, 1.2)
    }

    // MARK: - Wallet start at launch

    /// Either order of the two launch decisions: before and after the intro marks itself pending.
    func testFreshInstallShowingTheIntroStartsNothing() {
        let store = OnboardingIntroStore(defaults: makeIsolatedDefaults())
        XCTAssertFalse(OnboardingIntro.startsWalletAtLaunch(store: store, hasWallet: false))
        XCTAssertTrue(OnboardingIntro.showsAtLaunch(store: store, hasWallet: false))
        store.markPending()
        XCTAssertFalse(OnboardingIntro.startsWalletAtLaunch(store: store, hasWallet: false))
    }

    func testExistingWalletStartsAtLaunchAsBefore() {
        let store = OnboardingIntroStore(defaults: makeIsolatedDefaults())
        XCTAssertTrue(OnboardingIntro.startsWalletAtLaunch(store: store, hasWallet: true))
    }

    func testRelaunchMidIntroWithNoWalletStillStartsNothing() {
        let store = OnboardingIntroStore(defaults: makeIsolatedDefaults())
        store.markPending()
        XCTAssertFalse(OnboardingIntro.startsWalletAtLaunch(store: store, hasWallet: false))
    }

    func testRelaunchMidIntroAfterARestoreSavedTheSeedStartsIt() {
        let store = OnboardingIntroStore(defaults: makeIsolatedDefaults())
        store.markPending()
        XCTAssertTrue(OnboardingIntro.startsWalletAtLaunch(store: store, hasWallet: true))
    }

    func testCreateKilledBeforeTheSeedWasSavedStartsOnTheNextLaunch() {
        let store = OnboardingIntroStore(defaults: makeIsolatedDefaults())
        store.markFinished()
        XCTAssertTrue(OnboardingIntro.startsWalletAtLaunch(store: store, hasWallet: false))
    }

    // MARK: - Notification permission at launch

    func testFreshInstallLeavesThePermissionToTheIntro() {
        let store = OnboardingIntroStore(defaults: makeIsolatedDefaults())
        XCTAssertFalse(OnboardingIntro.asksNotificationsAtLaunch(store: store, hasWallet: false))
    }

    func testExistingWalletIsAskedAtLaunchAsBefore() {
        let store = OnboardingIntroStore(defaults: makeIsolatedDefaults())
        XCTAssertTrue(OnboardingIntro.asksNotificationsAtLaunch(store: store, hasWallet: true))
    }

    func testLaunchesAfterTheIntroAskAgain() {
        let store = OnboardingIntroStore(defaults: makeIsolatedDefaults())
        store.markFinished()
        XCTAssertTrue(OnboardingIntro.asksNotificationsAtLaunch(store: store, hasWallet: true))
    }

    func testRelaunchMidIntroStillLeavesThePermissionToTheIntro() {
        let store = OnboardingIntroStore(defaults: makeIsolatedDefaults())
        store.markPending()
        XCTAssertFalse(OnboardingIntro.asksNotificationsAtLaunch(store: store, hasWallet: true))
    }

    // MARK: - When the intro shows

    func testShowsOnFreshInstall() {
        XCTAssertTrue(OnboardingIntro.shouldShow(hasFinished: false, isPending: false, hasWallet: false))
    }

    func testHiddenOnceFinishedOrSkipped() {
        XCTAssertFalse(OnboardingIntro.shouldShow(hasFinished: true, isPending: true, hasWallet: true))
    }

    func testHiddenForExistingWalletAfterUpdate() {
        XCTAssertFalse(OnboardingIntro.shouldShow(hasFinished: false, isPending: false, hasWallet: true))
    }

    func testShowsAgainAfterKillMidIntro() {
        XCTAssertTrue(OnboardingIntro.shouldShow(hasFinished: false, isPending: true, hasWallet: true))
    }

    // MARK: - Launch decision with the store

    func testAPendingIntroShowsAgainAfterAKillMidIntro() {
        let store = OnboardingIntroStore(defaults: makeIsolatedDefaults())
        XCTAssertTrue(OnboardingIntro.showsAtLaunch(store: store, hasWallet: false))
        store.markPending()
        // Killed mid-intro: the wallet now exists.
        XCTAssertTrue(OnboardingIntro.showsAtLaunch(store: store, hasWallet: true))
    }

    func testTheLaunchQueryMarksNothing() {
        let store = OnboardingIntroStore(defaults: makeIsolatedDefaults())
        XCTAssertTrue(OnboardingIntro.showsAtLaunch(store: store, hasWallet: false))
        XCTAssertFalse(store.isPending)
        XCTAssertFalse(OnboardingIntro.showsAtLaunch(store: store, hasWallet: true))
    }

    func testHiddenAtLaunchOnceFinished() {
        let store = OnboardingIntroStore(defaults: makeIsolatedDefaults())
        store.markPending()
        store.markFinished()
        XCTAssertFalse(OnboardingIntro.showsAtLaunch(store: store, hasWallet: true))
    }

    // MARK: - Store

    func testStoreStartsUnfinishedAndNotPending() {
        let store = OnboardingIntroStore(defaults: makeIsolatedDefaults())
        XCTAssertFalse(store.hasFinished)
        XCTAssertFalse(store.isPending)
    }

    func testFinishingClearsPending() {
        let store = OnboardingIntroStore(defaults: makeIsolatedDefaults())
        store.markPending()
        store.markFinished()
        XCTAssertFalse(store.isPending)
    }

    func testFinishedAndPendingSurviveRelaunch() {
        let defaults = makeIsolatedDefaults()
        OnboardingIntroStore(defaults: defaults).markPending()
        XCTAssertTrue(OnboardingIntroStore(defaults: defaults).isPending)
        OnboardingIntroStore(defaults: defaults).markFinished()
        XCTAssertTrue(OnboardingIntroStore(defaults: defaults).hasFinished)
    }

    /// A build without stability makes no stability payments, so its notifications page says nothing of them.
    func testTheNotificationsPageMentionsStabilityOnlyInABuildWithIt() {
        let plain = OnboardingIntroPageView.notificationsCopy(stabilityEnabled: false)
        XCTAssertFalse((plain.title + plain.subtitle).localizedCaseInsensitiveContains("stab"))
        XCTAssertFalse(plain.subtitle.localizedCaseInsensitiveContains("dollar"))
        let stable = OnboardingIntroPageView.notificationsCopy(stabilityEnabled: true)
        XCTAssertEqual(stable.title, "Stay connected to stay stable")
    }

    // MARK: - Existing wallet on disk

    func testEmptyWalletFolderIsNotAWallet() throws {
        let dir = try makeTemporaryDirectory()
        XCTAssertFalse(WalletFiles.exist(in: dir))
    }

    func testRecoveryPhraseFileMeansAWallet() throws {
        let dir = try makeTemporaryDirectory()
        try Data("words".utf8).write(to: dir.appendingPathComponent("seed_phrase"))
        XCTAssertTrue(WalletFiles.exist(in: dir))
    }

    /// A wallet still in the folder from before the App Group is moved by the next start, so the launch
    /// must count it as a wallet; once moved, or with a wallet already in place, nothing waits.
    func testAWalletInTheOldFolderWaitsToBeMoved() throws {
        let legacy = try makeTemporaryDirectory()
        let wallet = try makeTemporaryDirectory()
        XCTAssertFalse(WalletFiles.awaitMove(from: legacy, to: wallet))

        try Data([0x01]).write(to: legacy.appendingPathComponent("keys_seed"))
        XCTAssertTrue(WalletFiles.awaitMove(from: legacy, to: wallet))

        try Data([0x01]).write(to: wallet.appendingPathComponent("keys_seed"))
        XCTAssertFalse(WalletFiles.awaitMove(from: legacy, to: wallet))
    }

    func testRawSeedFileOfOlderWalletsMeansAWallet() throws {
        let dir = try makeTemporaryDirectory()
        try Data([0x01]).write(to: dir.appendingPathComponent("keys_seed"))
        XCTAssertTrue(WalletFiles.exist(in: dir))
    }
}
