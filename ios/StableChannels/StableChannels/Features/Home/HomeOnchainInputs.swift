import Foundation

extension HomeOnchainRows.Inputs {
    /// The card's inputs read from the wallet, with the rows Home loaded from history.
    @MainActor init(
        _ appState: AppState,
        spliceRow: PaymentRecord?,
        pendingReceives: [PaymentRecord],
        pendingSends: [PaymentRecord]
    ) {
        self.init(
            onchainBalanceSats: appState.onchainBalanceSats,
            spendableOnchainSats: appState.spendableOnchainSats,
            hasReadyChannel: appState.hasReadyChannel,
            canMoveToChannel: appState.canMoveToChannel,
            isSweeping: appState.isSweeping,
            spliceTxid: appState.spliceTxid,
            pendingSplice: appState.pendingSplice,
            spliceRow: spliceRow,
            isChannelClosing: appState.isChannelClosing,
            lastCloseTxid: appState.transactionLinkService.lastCloseTxid,
            openDecision: appState.channelOpenService.decide(ChannelOpenWallet(appState)),
            invoiceSecsLeft: appState.channelOpenService.invoiceSecsLeft(),
            openProgress: appState.channelOpenService.progress,
            lastReceiveTxid: appState.transactionLinkService.lastReceiveTxid,
            pendingReceives: pendingReceives,
            pendingSends: pendingSends
        )
    }
}

/// What Home reloads its pending onchain rows on.
struct HomeOnchainReloadKey: Hashable {
    let confirmationEpoch: Int
    let paymentFlash: Bool
    let onchainSats: UInt64
    let spendableSats: UInt64
    let spliceTxid: String?

    @MainActor init(_ appState: AppState) {
        confirmationEpoch = appState.confirmationUpdateEpoch
        paymentFlash = appState.paymentFlash
        onchainSats = appState.onchainBalanceSats
        spendableSats = appState.spendableOnchainSats
        spliceTxid = appState.spliceTxid
    }
}
