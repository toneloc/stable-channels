import Foundation

protocol ChannelOpening: AnyObject {
    /// Connects to the LSP and opens a channel with all spendable on-chain funds; returns the user channel id.
    /// Node failures the use case can act on arrive as `ChannelOpenFailure`.
    func connectAndOpenChannelWithAll(pubkey: String, address: String) async throws -> String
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

enum ChannelOpenFailure: Error, Equatable {
    case insufficientFunds, lspUnreachable, refused(String)

    static let fallbackMessage = "The account could not be opened. Nothing was spent. Try again."
    static let fundedMessage = String(
        localized: "error_channel_open_failed_funded",
        defaultValue: "Your account is being opened. Your bitcoin is in the opening channel."
    )

    /// Once funded the coins are in the opening channel, whatever failed after that. Before, any failure
    /// the opener did not type gets the wallet's usual copy.
    static func from(_ error: Error, funded: Bool) -> ChannelOpenFailure {
        if funded {
            return .refused(fundedMessage)
        }
        return error as? ChannelOpenFailure ?? .refused(WalletErrorMessages.operation(error, fallback: fallbackMessage))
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
    /// The node call runs: its open may still be funded, so the node's list must not drop it.
    private var isOpenInFlight = false
    /// A refusal ended the open while its call ran.
    private var wasRefusedInFlight = false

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
        pendingOpen = Self.load(store.pendingOpenData, log: log)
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
        isOpenInFlight = true
        wasRefusedInFlight = false
        defer { isOpenInFlight = false }

        do {
            let userChannelId = try await opener.connectAndOpenChannelWithAll(
                pubkey: lsp.pubkey,
                address: lsp.address
            )
            if wasRefusedInFlight {
                log("CHANNEL_OPEN_FAILED", ["error": "refused", "user_channel_id": userChannelId])
                return .failed(.refused(ChannelOpenStep.refusedMessage))
            }
            // Nil when the channel was already ready; set when the node's list already named it.
            if var open = pendingOpen, open.userChannelId == nil {
                open.userChannelId = userChannelId
                save(open)
            }
            log("CHANNEL_OPEN_STARTED", ["user_channel_id": userChannelId, "amount_sats": quote.amountSats])
            return .started(userChannelId: userChannelId)
        } catch {
            // Once funded the coins have left the wallet, whatever failed after that.
            let funded = pendingOpen?.locksOnchainSpend == true
            if !funded {
                save(nil)
            }
            log("CHANNEL_OPEN_FAILED", ["error": "\(error)"])
            return .failed(ChannelOpenFailure.from(error, funded: funded))
        }
    }

    /// Moves the saved open on with a node channel event and says what the event was to it. The event's
    /// direction comes from the node's list; `knownChannelIds` are channels the wallet already had.
    func handle(
        _ kind: ChannelOpenEvent.Kind,
        userChannelId: String,
        counterparty: String?,
        listedChannels: [ChannelSnapshot],
        knownChannelIds: Set<String>,
        lspPubkey: String,
        now: Date = Date()
    ) -> ChannelOpenStep {
        let event = ChannelOpenEvent(
            kind: kind,
            userChannelId: userChannelId,
            counterpartyNodeId: counterparty,
            isOutbound: listedChannels.first { $0.userChannelId == userChannelId }?.isOutbound
        )
        let step = ChannelOpenPolicy.step(
            open: pendingOpen,
            event: event,
            lspPubkey: lspPubkey,
            knownChannelIds: knownChannelIds,
            now: now
        )
        commit(step, userChannelId: userChannelId)
        return step
    }

    /// Settles the saved open against the node's channels, for the events the app never saw.
    func reconcile(listedChannels: [ChannelSnapshot], lspPubkey: String, now: Date = Date()) {
        let step = ChannelOpenPolicy.reconcile(
            open: pendingOpen,
            listed: listedChannels,
            isOpenInFlight: isOpenInFlight,
            lspPubkey: lspPubkey,
            now: now
        )
        commit(step, userChannelId: pendingOpen?.userChannelId)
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

    private func commit(_ step: ChannelOpenStep, userChannelId: String?) {
        switch step {
        case .unrelated:
            return
        case let .save(open):
            save(open)
        case .ready, .fundedClose:
            save(nil)
        case .refused:
            save(nil)
            wasRefusedInFlight = isOpenInFlight
        }
        log("CHANNEL_OPEN_STEP", ["step": "\(step)", "user_channel_id": userChannelId ?? ""])
    }

    /// The store first: the open is on disk before anything acts on it.
    private func save(_ open: PendingChannelOpen?) {
        if let open {
            // An open that cannot be written keeps the last saved record rather than erasing it.
            do { store.pendingOpenData = try JSONEncoder().encode(open) } catch {
                log("CHANNEL_OPEN_UNSAVED", ["error": "\(error)"])
            }
        } else {
            store.pendingOpenData = nil
        }
        pendingOpen = open
    }

    /// Fails closed: an unreadable record still holds receive, a second open and on-chain sends.
    private static func load(_ data: Data?, log: (String, [String: Any]) -> Void) -> PendingChannelOpen? {
        guard let data else { return nil }
        do {
            return try JSONDecoder().decode(PendingChannelOpen.self, from: data)
        } catch {
            log("CHANNEL_OPEN_UNREADABLE", ["error": "\(error)"])
            return .unreadable
        }
    }
}
