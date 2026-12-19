import Foundation
import LDKNode
import SCForceClose

struct StanContact: Codable, Equatable, Identifiable {
    let name: String
    let destination: String
    var id: String { name }

    init?(name: String, destination: String, network: Network?) {
        let name = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty, name.count <= 64,
              name.contains(where: \.isLetter),
              name.allSatisfy({ $0.isLetter || " .'-".contains($0) }),
              let network,
              case .valid(let target) = PaymentDestinationClassifier.classify(destination, network: network)
        else { return nil }

        switch target {
        case .lightningAddress, .bolt12, .onchain(_, nil):
            self.name = name
            self.destination = target.rawDestination
        default:
            return nil
        }
    }
}

struct StanBasis: Codable, Identifiable {
    let id: Int64
    let usd: Double
    let date: String
}

/// Only explicit saves persist. Keeping the file alongside the wallet scopes its lifetime to a wallet wipe.
struct StanProfile: Codable {
    static let filename = "stan-profile.json"
    var contacts: [StanContact] = []
    var basis: [StanBasis] = []

    static func load(in folder: URL) throws -> Self {
        let file = folder.appendingPathComponent(filename)
        do {
            return try JSONDecoder().decode(Self.self, from: Data(contentsOf: file))
        } catch CocoaError.fileReadNoSuchFile {
            return Self()
        }
    }

    func save(in folder: URL) throws {
        var file = folder.appendingPathComponent(Self.filename)
        try JSONEncoder().encode(self).write(to: file, options: [.atomic, .completeFileProtection])
        var flags = URLResourceValues()
        flags.isExcludedFromBackup = true
        try file.setResourceValues(flags)
    }
}

struct StanReview: Decodable, Identifiable {
    let id: Int64
    let received: String
    let date: String
    let label: String
    let usd: Double?
}

struct StanReply: Decodable {
    let text: String
    let context: String
    let action: String
    let amount: String
    let destination: String
    let csv: String
    let review: [StanReview]
    let generated: Bool?
}

struct StanPayment: Encodable {
    let id: Int64
    let date: String
    let createdAt: Int64
    let paymentType: String
    let direction: String
    let amountMsat: Int64
    let amountUSD: Double?
    let btcPrice: Double?
    let feeMsat: Int64
    let status: String
    let paymentId: String?
    let address: String?
    let counterparty: String?
    let selfSend: Bool
}

struct StanTrade: Encodable {
    let id: Int64
    let date: String
    let createdAt: Int64
    let amountUSD: Double
    let btcPrice: Double
    let feeUSD: Double
    let feeMsat: Int64
    let status: String
    let paymentId: String?
    let action: String
}

struct StanRequest: Encodable {
    let question: String
    let context: String
    let today: String
    let stabilityEnabled: Bool
    let online: Bool
    let ready: Bool
    let synced: Bool
    let price: Double
    let balanceSats: UInt64
    let spendableSats: UInt64
    let onchainSats: UInt64
    let stableUsd: Double
    let contacts: [StanContact]
    let basis: [StanBasis]
    var payments: [StanPayment]?
    var trades: [StanTrade]?
    private var modelPath: String?

    @MainActor
    init(question: String, context: String, profile: StanProfile, wallet: AppState) {
        self.question = question
        self.context = context
        today = Self.localDay.string(from: Date())
        stabilityEnabled = BuildFeatures.stability
        online = wallet.isOnline
        ready = wallet.hasReadyChannel
        synced = wallet.hasCompletedInitialSync && !wallet.isSyncing
        price = wallet.accountingBTCPrice
        balanceSats = wallet.totalBalanceSats
        spendableSats = ready ? SendChannelSpendPolicy.availableLightningSats(
            channels: wallet.nodeService.channels,
            lightningBalanceSats: wallet.lightningBalanceSats
        ) : 0
        onchainSats = wallet.spendableOnchainSats
        stableUsd = stabilityEnabled ? wallet.stableUSD : 0
        contacts = profile.contacts
        basis = profile.basis
    }

    static var localDay: DateFormatter {
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.timeZone = .current
        formatter.dateFormat = "yyyy-MM-dd"
        return formatter
    }

    private func run() throws -> StanReply {
        let encoded = try JSONEncoder().encode(self)
        let output = stanReply(request: String(decoding: encoded, as: UTF8.self))
        return try JSONDecoder().decode(StanReply.self, from: Data(output.utf8))
    }

    /// Keep the synchronous native calls and local history reads off the main actor.
    nonisolated func answer(database: DatabaseService?) async throws -> StanReply {
        try Task.checkCancellation()
        let result = try run()
        try Task.checkCancellation()
        var request = self
        switch result.action {
        case "ledger":
            guard let database else { throw DatabaseError.openFailed("History unavailable") }
            try request.readLedger(database.rawSQL)
        case "languageModel":
            // Only the app bundle can supply the path. An empty path requests the built-in fallback.
            let model = Bundle.main.url(forResource: "stan", withExtension: "gguf")
            request.modelPath = model?.path ?? ""
        default:
            return result
        }
        try Task.checkCancellation()
        let answer = try request.run()
        try Task.checkCancellation()
        return answer
    }

    /// Take one consistent snapshot, independent of the History screen's 50-row page.
    mutating func readLedger(_ sql: RawSQL) throws {
        let (paymentRows, tradeRows) = try sql.inTransaction(mode: "DEFERRED") {
            let payments = try sql.query("""
            SELECT p.id, date(p.created_at, 'unixepoch', 'localtime'), p.created_at,
                   p.payment_type, p.direction, p.amount_msat, p.amount_usd, p.btc_price,
                   p.fee_msat, p.status, p.payment_id, p.address, p.counterparty, s.self_send
            FROM payments p LEFT JOIN splice_operations s ON s.payment_row_id = p.id
            WHERE p.is_placeholder = 0
            ORDER BY p.created_at, p.id
            """)
            let trades = try sql.query("""
            SELECT id, date(created_at, 'unixepoch', 'localtime'), created_at, amount_usd,
                   btc_price, fee_usd, fee_msat, status, payment_id, action
            FROM trades ORDER BY created_at, id
            """)
            return (payments, trades)
        }
        payments = paymentRows.map { row in
            StanPayment(
                id: row.int64(0), date: row.string(1), createdAt: row.int64(2),
                paymentType: row.string(3), direction: row.string(4), amountMsat: row.int64(5),
                amountUSD: row.optDouble(6), btcPrice: row.optDouble(7), feeMsat: row.int64(8),
                status: row.string(9), paymentId: row.optString(10), address: row.optString(11),
                counterparty: row.optString(12), selfSend: row.bool(13)
            )
        }
        trades = tradeRows.map { row in
            StanTrade(
                id: row.int64(0), date: row.string(1), createdAt: row.int64(2),
                amountUSD: row.double(3), btcPrice: row.double(4), feeUSD: row.double(5),
                feeMsat: row.int64(6), status: row.string(7), paymentId: row.optString(8), action: row.string(9)
            )
        }
    }
}
