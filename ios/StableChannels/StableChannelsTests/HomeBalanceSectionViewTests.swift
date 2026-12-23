import SwiftUI
import XCTest
@testable import StableChannels

@MainActor
final class HomeBalanceSectionViewTests: XCTestCase {
    private func height(showBTC: Bool, appState: AppState) -> CGFloat {
        let view = HomeBalanceSectionView(showBTC: .constant(showBTC), flashScale: 1).environment(appState)
        let host = UIHostingController(rootView: view)
        return host.sizeThatFits(in: CGSize(width: 390, height: CGFloat.greatestFiniteMagnitude)).height
    }

    /// Switching USD and BTC must not change the header's height, or the bar and buttons below it jump.
    func testSwitchingUSDAndBTCKeepsTheHeaderHeight() {
        let appState = AppState()
        appState.priceService.setPriceForTesting(100_000)
        appState.stableChannel = StableChannel.default
        appState.stableChannel.expectedUSD = USD(amount: 67.43)
        appState.lightningBalanceSats = 215_237

        let usd = height(showBTC: false, appState: appState)
        let btc = height(showBTC: true, appState: appState)

        XCTAssertGreaterThan(usd, 0)
        XCTAssertEqual(btc, usd, accuracy: 0.5)
    }
}
