@testable import StableChannels
import XCTest

final class WalletRestorePolicyTests: XCTestCase {
    /// A running restore wipes and starts the wallet, so neither Cancel nor a swipe may close its screen.
    func testRestoreScreenStaysUpWhileTheRestoreRuns() {
        XCTAssertFalse(WalletRestorePolicy.canLeave(isRestoring: true))
        XCTAssertTrue(WalletRestorePolicy.canLeave(isRestoring: false))
    }
}
