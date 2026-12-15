import Foundation
import LDKNode

/// Bridges `AppState`'s `@Observable` properties and DB pointer to `SpliceStateHost`.
@MainActor
final class AppStateSpliceHost: SpliceStateHost {
    private weak var appState: AppState?
    private var cachedDb: DatabaseService?
    private var cachedAdapter: LiveSpliceStoreAdapter?

    init(appState: AppState) { self.appState = appState }

    var isSweeping: Bool {
        get { appState?.isSweeping ?? false }
        set { appState?.isSweeping = newValue }
    }

    var spliceTxid: String? {
        get { appState?.spliceTxid }
        set { appState?.spliceTxid = newValue }
    }

    var pendingSplice: PendingSplice? {
        get { appState?.pendingSplice }
        set { appState?.pendingSplice = newValue }
    }

    var sweepOnchainStart: UInt64 {
        get { appState?.sweepOnchainStart ?? 0 }
        set { appState?.sweepOnchainStart = newValue }
    }

    var statusMessage: String {
        get { appState?.statusMessage ?? "" }
        set { appState?.statusMessage = newValue }
    }

    var hasReadyChannel: Bool { appState?.channelPresence.hasReadyChannel ?? false }
    var accountingBTCPrice: Double { appState?.accountingBTCPrice ?? 0 }
    var spotOrBookedPrice: Double { appState?.spotOrBookedPrice ?? 0 }
    var stableChannel: StableChannel {
        get { appState?.stableChannel ?? .default }
        set { appState?.stableChannel = newValue }
    }

    var onchainBalanceSats: UInt64 { appState?.onchainBalanceSats ?? 0 }
    var onchainReceiveAddress: String? { appState?.transactionLinkService.onchainReceiveAddress }
    var depositBaseline: OnchainDepositBaseline { appState?.depositBaseline ?? OnchainDepositBaseline(
        sats: 0,
        txids: nil
    ) }

    func expectsLspSplice(moveInFlight: Bool) -> Bool {
        SpliceOwnership.expectsLspSplice(appState?.lspSpliceDefaults, moveInFlight: moveInFlight)
    }

    func currentStore() -> (any SpliceStorePort)? {
        guard let appState, let db = appState.databaseService else {
            cachedDb = nil
            cachedAdapter = nil
            return nil
        }
        if cachedDb === db, let cachedAdapter {
            return cachedAdapter
        }
        let adapter = LiveSpliceStoreAdapter(databaseService: db, nodeService: appState.nodeService)
        cachedDb = db
        cachedAdapter = adapter
        return adapter
    }

    func saveFunding(_ outpoint: SpliceOutpoint) {
        appState?.saveFunding(OutPoint(txid: outpoint.txid, vout: outpoint.vout))
    }

    func refreshBalancesAndPosition() {
        appState?.refreshBalances()
        appState?.updateStableBalances()
    }

    func saveChannelToDB(preserveBacking: Bool) {
        appState?.saveChannelToDB(preserveBacking: preserveBacking)
    }

    func absorbSelfSendBaseline(txid: String, sats: UInt64) {
        appState?.depositBaseline.absorbSelfSend(txid: txid, sats: sats)
    }

    func notifyPaymentsChanged() {
        appState?.notifyPaymentsChanged()
    }

    func scheduleClearConfirmedStatus() {
        Task { @MainActor [weak appState] in
            try? await Task.sleep(nanoseconds: 4_000_000_000)
            if appState?.statusMessage == "Move confirmed" {
                appState?.statusMessage = ""
            }
        }
    }
}
