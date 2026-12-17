import Foundation

protocol ChannelOpening: AnyObject {
    /// A stopped node lists no channels.
    var isRunning: Bool { get }
    /// Node failures the use case can act on arrive as `ChannelOpenFailure` from `connect` and the open.
    func connect(pubkey: String, address: String) async throws
    /// Opens a channel with all spendable on-chain funds; returns the user channel id.
    func openChannelWithAll(pubkey: String, address: String) async throws -> String
    /// What the on-chain wallet can spend now.
    func spendableOnchainSats() -> UInt64
    /// Syncs the wallets, then reads the node's channels again.
    func syncOnchainAndListChannels() async throws -> [ChannelSnapshot]
    /// The node's channels read now, without a sync; none while it is stopped.
    func listChannels() -> [ChannelSnapshot]
    /// Whether the on-chain wallet has a record of the transaction `txid`.
    func listsOnchainTx(_ txid: String) throws -> Bool
    /// When the last on-chain wallet sync ended; nil before the first.
    func lastOnchainSyncEndedAt() -> Date?
    /// The amounts of the wallet's on-chain deposits, newest first.
    func depositSatsNewestFirst() throws -> [UInt64]
    /// Confirmations of the wallet's newest confirmed on-chain deposit; nil without one or while the node is down.
    func newestDepositConfirmations() -> Int?
    func closeChannel(userChannelId: String, counterpartyNodeId: String) throws
}

extension ChannelOpening {
    /// Read live: whether the wallet lists the open's funding; false with no open or nothing sent yet.
    func listsFunding(of open: PendingChannelOpen?) throws -> Bool {
        guard let txid = open?.fundingTxid, !txid.isEmpty else { return false }
        return try listsOnchainTx(txid)
    }

    /// What the wallet knows of the open's funding, with the confirmations its channel has; nil before it is sent.
    /// `walletListsFunding`, when the caller already read it, saves another scan of every payment.
    func fundingSight(
        _ open: PendingChannelOpen,
        confirmations: UInt32,
        walletListsFunding: Bool? = nil
    ) -> FundingSight? {
        guard let txid = open.fundingTxid, !txid.isEmpty else { return nil }
        guard let listed = walletListsFunding ?? (try? listsOnchainTx(txid)) else { return nil }
        return ChannelOpenPolicy.fundingSight(
            walletListsFunding: listed,
            confirmations: confirmations,
            fundedAt: open.fundedAt,
            lastSyncEndedAt: lastOnchainSyncEndedAt()
        )
    }
}

/// The wallet's side of the open rule; the service adds the open's own state.
struct ChannelOpenWallet: Equatable {
    let presence: ChannelPresence
    let isChannelClosing: Bool
    let isMovePending: Bool
    let isOnchainSendInFlight: Bool
    let totalOnchainSats: UInt64
    let spendableOnchainSats: UInt64
    /// LDK's Lightning total less what it still counts for cancelled opens.
    var lightningSats: UInt64 = 0
}

/// Where the saved open and the first-payment invoice marker live; each write is done when it returns.
protocol ChannelOpenStore: AnyObject {
    /// The saved open as stored: the service reads it, so an unreadable record is caught there.
    var pendingOpenData: Data? { get set }
    var firstPaymentInvoiceAt: Date? { get set }
    /// Funding txids of cancelled opens by channel id, whose amount the node goes on counting.
    var cancelledOpens: [String: String] { get set }
    /// The last open that ended with nothing moved, so its close is still known after a relaunch.
    var endedOpen: EndedOpen? { get set }
}

extension ChannelOpenStore {
    /// Fails closed: an unreadable record still holds receive, a second open and on-chain sends.
    func readPendingOpen(log: (String, [String: Any]) -> Void) -> PendingChannelOpen? {
        guard let data = pendingOpenData else { return nil }
        do {
            return try JSONCoding.decode(PendingChannelOpen.self, from: data)
        } catch {
            log("CHANNEL_OPEN_UNREADABLE", ["error": "\(error)"])
            return .unreadable
        }
    }

    /// An open that cannot be written keeps the last saved record rather than erasing it.
    func writePendingOpen(_ open: PendingChannelOpen?, log: (String, [String: Any]) -> Void) {
        guard let open else {
            pendingOpenData = nil
            return
        }
        do { pendingOpenData = try JSONCoding.encode(open) } catch {
            log("CHANNEL_OPEN_UNSAVED", ["error": "\(error)"])
        }
    }
}

protocol RecommendedFeesProviding: Sendable {
    func recommendedFees() async -> RecommendedFees
}

extension FeeRateService: RecommendedFeesProviding {}

final class UserDefaultsChannelOpenStore: ChannelOpenStore {
    private static let pendingOpenKey = "pending_channel_open"
    private static let invoiceAtKey = "first_payment_invoice_at"
    private static let cancelledOpensKey = "cancelled_channel_opens"
    private static let endedOpenKey = "ended_channel_open"

    private let defaults: UserDefaults?

    init(defaults: UserDefaults? = UserDefaults(suiteName: Constants.appGroupIdentifier)) {
        self.defaults = defaults
    }

    var pendingOpenData: Data? {
        get { defaults?.data(forKey: Self.pendingOpenKey) }
        set { defaults?.set(newValue, forKey: Self.pendingOpenKey) }
    }

    var firstPaymentInvoiceAt: Date? {
        get { defaults?.object(forKey: Self.invoiceAtKey) as? Date }
        set { defaults?.set(newValue, forKey: Self.invoiceAtKey) }
    }

    var cancelledOpens: [String: String] {
        get { defaults?.dictionary(forKey: Self.cancelledOpensKey) as? [String: String] ?? [:] }
        set { defaults?.set(newValue, forKey: Self.cancelledOpensKey) }
    }

    var endedOpen: EndedOpen? {
        get {
            guard let data = defaults?.data(forKey: Self.endedOpenKey) else { return nil }
            do {
                return try JSONCoding.decode(EndedOpen.self, from: data)
            } catch {
                AuditService.log("CHANNEL_OPEN_ENDED_UNREADABLE", data: ["error": "\(error)"])
                return nil
            }
        }
        set { defaults?.set(newValue.flatMap { try? JSONCoding.encode($0) }, forKey: Self.endedOpenKey) }
    }
}
