import Foundation

protocol ChannelOpening: AnyObject {
    /// Connects to the LSP and opens a channel with all spendable on-chain funds; returns the user channel id.
    /// Node failures the use case can act on arrive as `ChannelOpenFailure`.
    func connectAndOpenChannelWithAll(pubkey: String, address: String) async throws -> String
    /// Whether the on-chain wallet has a record of the transaction `txid`.
    func listsOnchainTx(_ txid: String) -> Bool
    /// When the last on-chain wallet sync ended; nil before the first.
    func lastOnchainSyncEndedAt() -> Date?
    /// The amounts of the wallet's on-chain deposits, newest first.
    func depositSatsNewestFirst() -> [UInt64]
    /// Confirmations of the wallet's newest confirmed on-chain deposit; nil without one or while the node is down.
    func newestDepositConfirmations() -> Int?
    func closeChannel(userChannelId: String, counterpartyNodeId: String) throws
}

/// The wallet's side of the open rule; the service adds the open's own state.
struct ChannelOpenWallet: Equatable {
    let presence: ChannelPresence
    let isChannelClosing: Bool
    let isMovePending: Bool
    let isOnchainSendInFlight: Bool
    let totalOnchainSats: UInt64
    let spendableOnchainSats: UInt64
}

/// Where the saved open and the first-payment invoice marker live; each write is done when it returns.
protocol ChannelOpenStore: AnyObject {
    /// The saved open as stored: the service reads it, so an unreadable record is caught there.
    var pendingOpenData: Data? { get set }
    var firstPaymentInvoiceAt: Date? { get set }
}

protocol RecommendedFeesProviding: Sendable {
    func recommendedFees() async -> RecommendedFees
}

extension FeeRateService: RecommendedFeesProviding {}

final class UserDefaultsChannelOpenStore: ChannelOpenStore {
    private static let pendingOpenKey = "pending_channel_open"
    private static let invoiceAtKey = "first_payment_invoice_at"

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
}
