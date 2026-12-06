import Foundation

protocol ChannelOpening: AnyObject {
    /// Connects to the LSP and opens a channel with all spendable on-chain funds; returns the user channel id.
    /// Node failures the use case can act on arrive as `ChannelOpenFailure`.
    func connectAndOpenChannelWithAll(pubkey: String, address: String) async throws -> String
}

/// Where the saved open and the first-payment invoice marker live; each write is done when it returns.
protocol ChannelOpenStore: AnyObject {
    var pendingOpen: PendingChannelOpen? { get set }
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

    var pendingOpen: PendingChannelOpen? {
        get {
            defaults?.data(forKey: Self.pendingOpenKey)
                .flatMap { try? JSONDecoder().decode(PendingChannelOpen.self, from: $0) }
        }
        set {
            if let newValue, let data = try? JSONEncoder().encode(newValue) {
                defaults?.set(data, forKey: Self.pendingOpenKey)
            } else {
                defaults?.removeObject(forKey: Self.pendingOpenKey)
            }
        }
    }

    var firstPaymentInvoiceAt: Date? {
        get { defaults?.object(forKey: Self.invoiceAtKey) as? Date }
        set { defaults?.set(newValue, forKey: Self.invoiceAtKey) }
    }
}

enum ChannelOpenFailure: Error, Equatable {
    case insufficientFunds, lspUnreachable, refused(String)

    static let fallbackMessage = "The account could not be opened. Nothing was spent. Try again."

    /// Any failure the opener did not type gets the wallet's usual copy.
    static func from(_ error: Error) -> ChannelOpenFailure {
        error as? ChannelOpenFailure ?? .refused(WalletErrorMessages.operation(error, fallback: fallbackMessage))
    }
}

enum ChannelOpenOutcome: Equatable {
    case started(userChannelId: String)
    case notAllowed(ChannelOpenPolicy.Reason)
    case failed(ChannelOpenFailure)
}

@MainActor @Observable
final class ChannelOpenService {
    private let opener: any ChannelOpening
    private let store: any ChannelOpenStore
    private let feeRates: any RecommendedFeesProviding
    private let log: (String, [String: Any]) -> Void
    /// The saved open, mirrored from the store so views follow it.
    private(set) var pendingOpen: PendingChannelOpen?

    init(
        opener: any ChannelOpening,
        store: any ChannelOpenStore,
        feeRates: any RecommendedFeesProviding,
        log: @escaping (String, [String: Any]) -> Void = AuditService.log
    ) {
        self.opener = opener
        self.store = store
        self.feeRates = feeRates
        self.log = log
        pendingOpen = store.pendingOpen
    }

    func open(lsp: LSPConfig, decision: ChannelOpenPolicy.Decision, now: Date = Date()) async -> ChannelOpenOutcome {
        let quote: ChannelOpenQuote
        switch decision {
        case let .offerOpen(offered):
            quote = offered
        case .offerMove:
            return refuse(.channelExists)
        case let .none(reason):
            return refuse(reason)
        }
        // Checked and saved with no suspension between, so a second tap finds the first open.
        if pendingOpen != nil {
            return refuse(.openPending)
        }
        save(PendingChannelOpen(startedAt: now, amountSats: quote.amountSats))

        do {
            let userChannelId = try await opener.connectAndOpenChannelWithAll(
                pubkey: lsp.pubkey,
                address: lsp.address
            )
            // Nil when the LSP's answer already ended the open during the call.
            if var open = pendingOpen, open.userChannelId == nil {
                open.userChannelId = userChannelId
                save(open)
            }
            log("CHANNEL_OPEN_STARTED", ["user_channel_id": userChannelId, "amount_sats": quote.amountSats])
            return .started(userChannelId: userChannelId)
        } catch {
            // Once funded the coins have left the wallet, whatever failed after that.
            if pendingOpen?.fundingTxid == nil {
                save(nil)
            }
            log("CHANNEL_OPEN_FAILED", ["error": "\(error)"])
            return .failed(ChannelOpenFailure.from(error))
        }
    }

    /// Moves the saved open on with a node channel event and says what the event was to it.
    func apply(_ event: ChannelOpenEvent, lspPubkey: String, now: Date = Date()) -> ChannelOpenStep {
        let step = ChannelOpenPolicy.step(open: pendingOpen, event: event, lspPubkey: lspPubkey, now: now)
        switch step {
        case .unrelated:
            return step
        case let .save(open):
            save(open)
        case .ready, .refused, .fundedClose:
            save(nil)
        }
        log("CHANNEL_OPEN_STEP", ["step": "\(step)", "user_channel_id": event.userChannelId])
        return step
    }

    /// Paying a first-payment invoice opens a channel, so no open starts until it expires.
    func noteFirstPaymentInvoice(now: Date = Date()) {
        store.firstPaymentInvoiceAt = now
    }

    func invoiceSecsLeft(now: Date = Date()) -> UInt64 {
        ChannelOpenPolicy.invoiceSecsLeft(createdAt: store.firstPaymentInvoiceAt, now: now)
    }

    /// The estimated network fee of an open with the whole balance.
    func feeSats(balanceSats: UInt64, depositsNewestFirst: [UInt64]) async -> UInt64 {
        let rate = await ChannelOpenFee.fundingRate(feeRates.recommendedFees())
        let inputs = ChannelOpenFee.estimateInputs(balanceSats: balanceSats, depositsNewestFirst: depositsNewestFirst)
        return ChannelOpenFee.estimateSats(rateSatVb: rate, inputs: inputs)
    }

    /// The wallet was replaced: its open and invoice are gone with it.
    func reset() {
        save(nil)
        store.firstPaymentInvoiceAt = nil
    }

    private func refuse(_ reason: ChannelOpenPolicy.Reason) -> ChannelOpenOutcome {
        log("CHANNEL_OPEN_REFUSED", ["reason": "\(reason)"])
        return .notAllowed(reason)
    }

    /// The store first: the open is on disk before anything acts on it.
    private func save(_ open: PendingChannelOpen?) {
        store.pendingOpen = open
        pendingOpen = open
    }
}
