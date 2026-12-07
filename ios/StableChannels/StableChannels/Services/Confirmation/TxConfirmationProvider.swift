import Foundation

/// The explorer's confirmation status for one transaction.
struct TxStatus: Equatable, Sendable {
    /// Height of the confirming block, or nil while the transaction is unconfirmed.
    let blockHeight: UInt32?
}

/// Whether a transaction pays an address, plus the status embedded in the same `/tx` response.
struct ReceiveTxCheck: Equatable, Sendable {
    let paysToAddress: Bool
    /// Nil when the response carried no usable `status` object.
    let status: TxStatus?
}

/// Lookups rethrow cancellation only; every other failure is `.unavailable`.
protocol TxConfirmationProvider: Sendable {
    func status(for txid: String) async throws -> EsploraLookup<TxStatus>
    func receiveCheck(for txid: String, paysTo address: String) async throws -> EsploraLookup<ReceiveTxCheck>
    func sendAmounts(for txid: String, paysTo address: String) async -> OnchainSendAmounts?
}

extension TxConfirmationProvider {
    func sendAmounts(for txid: String, paysTo address: String) async -> OnchainSendAmounts? { nil }
}

/// Whether the block explorer still knows a transaction, in its mempool or in a block.
protocol TxPresenceProviding: Sendable {
    /// true: an explorer knows it. false: every explorer that answered says it does not exist.
    /// nil: no explorer answered.
    func isKnown(txid: String) async -> Bool?
}
