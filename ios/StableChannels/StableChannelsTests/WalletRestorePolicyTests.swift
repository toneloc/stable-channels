@testable import StableChannels
import XCTest

final class WalletRestorePolicyTests: XCTestCase {
    /// A running restore wipes and starts the wallet, so neither Cancel nor a swipe may close its screen.
    func testRestoreScreenStaysUpWhileTheRestoreRuns() {
        XCTAssertFalse(WalletRestorePolicy.canLeave(isRestoring: true))
        XCTAssertTrue(WalletRestorePolicy.canLeave(isRestoring: false))
    }

    /// With no wallet on the phone before it (the intro's restore), a failed restore takes back the phrase it saved,
    /// so "Create wallet" makes a new wallet instead of opening the typed one.
    func testFailedRestoreWithNoEarlierWallet_removesWhatItSaved() {
        XCTAssertTrue(WalletRestorePolicy.removesFailedRestore(hadWallet: false, isNodeRunning: false))
    }

    /// Over a wallet it replaced, the restored phrase stays, so no later start makes a new wallet in its place.
    func testFailedRestoreOverAWallet_keepsTheRestoredPhrase() {
        XCTAssertFalse(WalletRestorePolicy.removesFailedRestore(hadWallet: true, isNodeRunning: false))
    }

    /// A node that runs owns its wallet files, so nothing is removed under it.
    func testFailedRestoreWithARunningNode_removesNothing() {
        XCTAssertFalse(WalletRestorePolicy.removesFailedRestore(hadWallet: false, isNodeRunning: true))
        XCTAssertFalse(WalletRestorePolicy.removesFailedRestore(hadWallet: true, isNodeRunning: true))
    }

    /// The halt screen is gone once the wipe ran; the restored wallet opens from the offline page instead.
    func testPausedRestoreFromTheHaltScreen_goesToTheOfflinePage() {
        XCTAssertEqual(WalletRestorePolicy.phaseAfterPausedRestore(prior: .storeHalt), .offline)
    }

    func testPausedRestoreFromAnyOtherScreen_goesBackToIt() {
        for prior: AppState.Phase in [.wallet, .offline, .syncing, .onboarding] {
            XCTAssertEqual(WalletRestorePolicy.phaseAfterPausedRestore(prior: prior), prior)
        }
    }
}
