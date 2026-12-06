import Foundation
import Observation

/// One status row in the Home Onchain Account card.
struct HomeOnchainRow: Equatable {
    enum Kind: Equatable {
        case receiving
        case sending
        /// A splice in flight. Outgoing splices read as sends, incoming ones as moves.
        case splice(isOutgoing: Bool)
        case channelClosing
        case channelClosingNoLink
        case channelOpening
        /// Unconfirmed balance with no deposit row to explain it.
        case depositFallback
    }

    enum Sign: String, Equatable {
        case incoming = "+"
        case outgoing = "-"
        case neutral = ""
    }

    /// What the line under the label shows.
    enum Caption: Equatable {
        case progress(confirmations: Int, required: Int)
        case awaitingTxid
        case amountOnly
        case none
    }

    let kind: Kind
    let txid: String?
    var amountSats: UInt64?
    var sign: Sign = .neutral
    var confirmations: Int?
    var requiredConfirmations: Int?

    /// Confirmation fraction, only once a txid is known: before that nothing is counting yet,
    /// and an empty ring would read as stalled rather than not yet detected.
    var progress: Double? {
        guard txid != nil, let confirmations, let requiredConfirmations, requiredConfirmations > 0 else { return nil }
        return min(max(Double(confirmations) / Double(requiredConfirmations), 0), 1)
    }

    var caption: Caption {
        if progress != nil, let confirmations, let requiredConfirmations {
            return .progress(confirmations: confirmations, required: requiredConfirmations)
        }
        // The no-link close label already says it is waiting on confirmation.
        if txid == nil, kind != .channelClosingNoLink { return .awaitingTxid }
        return amountSats == nil ? .none : .amountOnly
    }
}

/// Everything the Onchain Account card renders, decided from wallet state.
struct HomeOnchainCard: Equatable {
    enum MoveButton: Equatable {
        case plain
        /// Names the exact amount Move sweeps, so it is unambiguous beside a pending deposit.
        case amount(sats: UInt64)
    }

    /// One-line gist shown while a busy card is collapsed.
    struct Summary: Equatable {
        enum Lead: Equatable {
            case readyToMove
            case movePending
            case sendPending
        }

        enum Receives: Equatable {
            case none
            case progress(confirmations: Int, required: Int)
            case count(Int)
        }

        let lead: Lead
        let receives: Receives
    }

    /// Non-nil when the card collapses to `summary` and expands to `moveButton` + `rows`.
    var collapsedSummary: Summary?
    var moveButton: MoveButton?
    var rows: [HomeOnchainRow] = []
    var showsActivationHint = false
    /// No channel yet: the balance can open an account itself.
    var offersOpen = false
    /// Why the balance cannot open an account yet, when the user can wait it out.
    var openNote: String?
    /// The open's funding never reached the network, so it can be given up.
    var showsCancelOpen = false
    /// Always visible, below the expandable section.
    var sendRows: [HomeOnchainRow] = []

    var isExpandable: Bool { collapsedSummary != nil }
}

/// Builds the Home Onchain Account card. Pure: wallet state in, card (or nil when hidden) out.
enum HomeOnchainRows {
    struct Inputs {
        var onchainBalanceSats: UInt64 = 0
        var spendableOnchainSats: UInt64 = 0
        var hasReadyChannel = false
        /// A ready channel whose funding has confirmed: Move can splice into it (#467).
        var canMoveToChannel = false
        var isSweeping = false
        var spliceTxid: String?
        var pendingSplice: PendingSplice?
        /// The splice's history row: its direction once `pendingSplice` is cleared (negotiated, relaunched).
        var spliceRow: PaymentRecord?
        var isChannelClosing = false
        var lastCloseTxid: String?
        /// The open rule's answer for the on-chain balance.
        var openDecision: ChannelOpenPolicy.Decision?
        var invoiceSecsLeft: UInt64 = 0
        /// The saved open, while there is one.
        var openProgress: ChannelOpenProgress?
        var lastReceiveTxid: String?
        var pendingReceives: [PaymentRecord] = []
        var pendingSends: [PaymentRecord] = []
    }

    static func card(_ inputs: Inputs) -> HomeOnchainCard? {
        // A send or splice still confirming keeps the card up after the balance reaches zero.
        // So does an open: its funding spends the whole balance.
        guard inputs.onchainBalanceSats > 0 || !inputs.pendingSends.isEmpty || inputs.isSweeping
            || inputs.openProgress != nil else { return nil }

        let receives = inputs.pendingReceives.map(receiveRow)
        var card = HomeOnchainCard(sendRows: inputs.pendingSends.map(sendRow))

        if inputs.isSweeping {
            let isOutgoing = isOutgoingSplice(inputs)
            card.rows = [spliceRow(inputs, isOutgoing: isOutgoing)]
            if !receives.isEmpty {
                // Splice and a new deposit both in flight: show both rather than hide the deposit.
                card.collapsedSummary = .init(
                    lead: isOutgoing ? .sendPending : .movePending,
                    receives: receivesSummary(inputs.pendingReceives)
                )
                card.rows += receives
            }
        } else if inputs.isChannelClosing {
            let closeTxid = nonEmpty(inputs.lastCloseTxid)
            card.rows = [HomeOnchainRow(
                kind: closeTxid == nil ? .channelClosingNoLink : .channelClosing,
                txid: closeTxid
            )]
                + receives
        } else if let progress = inputs.openProgress {
            // A deposit that arrives meanwhile keeps its own row.
            card.rows = [openingRow(progress)] + receives
            card.showsCancelOpen = progress.canCancel
        } else if inputs.canMoveToChannel && inputs.spendableOnchainSats > 0 {
            if receives.isEmpty {
                card.moveButton = .plain
            } else {
                card.collapsedSummary = .init(lead: .readyToMove, receives: receivesSummary(inputs.pendingReceives))
                card.moveButton = .amount(sats: inputs.spendableOnchainSats)
                card.rows = receives
            }
        } else if inputs.onchainBalanceSats == 0 {
            // Only a pending send keeps the card up; show any deposit still confirming.
            card.rows = receives
        } else if inputs.spendableOnchainSats == 0 {
            if !receives.isEmpty {
                card.rows = receives
            } else if inputs.pendingSends.isEmpty {
                // Unconfirmed change from our own send is not a deposit.
                card.rows = [HomeOnchainRow(kind: .depositFallback, txid: nonEmpty(inputs.lastReceiveTxid))]
            }
            card.showsActivationHint = !inputs.hasReadyChannel
            applyOpenDecision(&card, inputs)
        } else {
            // Confirmed funds and no channel to move them into yet; a newer deposit can still be
            // confirming beside them.
            card.rows = receives
            card.showsActivationHint = !inputs.hasReadyChannel
            applyOpenDecision(&card, inputs)
        }
        return card
    }

    /// With no channel the balance can open an account in place of the hint, or a note says why not yet.
    private static func applyOpenDecision(_ card: inout HomeOnchainCard, _ inputs: Inputs) {
        guard !inputs.hasReadyChannel else { return }
        switch inputs.openDecision {
        case .some(.offerOpen):
            card.offersOpen = true
            card.showsActivationHint = false
        case let .some(.none(reason)):
            card.openNote = ChannelOpenPolicy.blockedNote(reason, invoiceSecsLeft: inputs.invoiceSecsLeft)
        case .some(.offerMove), nil:
            break
        }
    }

    private static func openingRow(_ progress: ChannelOpenProgress) -> HomeOnchainRow {
        HomeOnchainRow(
            kind: .channelOpening,
            txid: nonEmpty(progress.fundingTxid),
            amountSats: progress.amountSats,
            confirmations: progress.confirmations,
            requiredConfirmations: progress.requiredConfirmations
        )
    }

    /// Signed amount: USD at `btcPrice`, or spaced BTC when asked for or when the price is unknown.
    static func amountText(sats: UInt64, btcPrice: Double, showBTC: Bool,
                           sign: HomeOnchainRow.Sign = .neutral) -> String {
        let amount = showBTC || btcPrice <= 0
            ? "\(sats.btcSpacedFormatted) BTC"
            : BitcoinUnits.usd(sats: sats, price: btcPrice).usdFormatted
        return sign.rawValue + amount
    }

    private static func receiveRow(_ payment: PaymentRecord) -> HomeOnchainRow {
        HomeOnchainRow(
            kind: .receiving,
            txid: nonEmpty(payment.txid),
            amountSats: payment.amountSats,
            sign: .incoming,
            confirmations: Int(payment.confirmations),
            requiredConfirmations: ConfirmationPolicy.requiredConfirmations(for: payment.paymentType)
        )
    }

    private static func sendRow(_ payment: PaymentRecord) -> HomeOnchainRow {
        HomeOnchainRow(
            kind: .sending,
            txid: nonEmpty(payment.txid),
            amountSats: payment.amountSats,
            sign: .outgoing,
            confirmations: Int(payment.confirmations),
            requiredConfirmations: ConfirmationPolicy.requiredConfirmations(for: payment.paymentType)
        )
    }

    /// The in-memory splice decides while it exists; after negotiation or a relaunch only the row knows.
    private static func isOutgoingSplice(_ inputs: Inputs) -> Bool {
        if let pendingSplice = inputs.pendingSplice { return pendingSplice.paymentType == .spliceOut }
        return spliceRow(inputs)?.paymentType == SplicePaymentType.spliceOut.rawValue
    }

    /// The splice row, ignoring any other row that shares its txid.
    private static func spliceRow(_ inputs: Inputs) -> PaymentRecord? {
        inputs.spliceRow.flatMap { SplicePaymentType(rawValue: $0.paymentType) != nil ? $0 : nil }
    }

    private static func spliceRow(_ inputs: Inputs, isOutgoing: Bool) -> HomeOnchainRow {
        let paymentType = isOutgoing
            ? SplicePaymentType.spliceOut.rawValue
            : SplicePaymentType.spliceIn.rawValue
        return HomeOnchainRow(
            kind: .splice(isOutgoing: isOutgoing),
            txid: nonEmpty(inputs.spliceTxid),
            amountSats: inputs.pendingSplice?.amountSats ?? spliceRow(inputs)?.amountSats,
            sign: isOutgoing ? .outgoing : .neutral,
            confirmations: 0,
            requiredConfirmations: ConfirmationPolicy.requiredConfirmations(for: paymentType)
        )
    }

    private static func receivesSummary(_ receives: [PaymentRecord]) -> HomeOnchainCard.Summary.Receives {
        switch receives.count {
        case 0:
            return .none
        case 1:
            let receive = receives[0]
            return .progress(
                confirmations: Int(receive.confirmations),
                required: ConfirmationPolicy.requiredConfirmations(for: receive.paymentType)
            )
        default:
            return .count(receives.count)
        }
    }

    private static func nonEmpty(_ txid: String?) -> String? {
        guard let txid, !txid.isEmpty else { return nil }
        return txid
    }
}

// MARK: - Open account

extension ChannelOpenWallet {
    /// The open rule's wallet inputs, read from AppState in this one place.
    @MainActor init(_ appState: AppState) {
        self.init(
            presence: appState.channelPresence,
            isChannelClosing: appState.isChannelClosing,
            isMovePending: appState.isSweeping,
            isOnchainSendInFlight: !appState.pendingOutboundSend.entries.isEmpty,
            totalOnchainSats: appState.onchainBalanceSats,
            spendableOnchainSats: appState.spendableOnchainSats
        )
    }
}

extension ChannelOpenSheetModel.Actions {
    /// The sheet wired to the app: on-chain sends' payment confirmation, and the open use case.
    @MainActor static func live(_ appState: AppState) -> Self {
        Self(
            decision: { appState.channelOpenService.decide(ChannelOpenWallet(appState)) },
            requiresAuth: { UserDefaults.standard.bool(forKey: Constants.transactionAuthEnabledKey) },
            authenticate: { await appState.authenticate(reason: $0) },
            authError: { appState.authError },
            open: { await appState.channelOpenService.open(lsp: appState.activeLSP, decision: $0) }
        )
    }
}

/// The confirm sheet of an open from on-chain funds: what it shows, and its one intent.
@MainActor @Observable
final class ChannelOpenSheetModel {
    struct Actions {
        let decision: () -> ChannelOpenPolicy.Decision
        /// The user turned on confirmation for payments, as on-chain sends ask.
        let requiresAuth: () -> Bool
        let authenticate: (String) async -> Bool
        let authError: () -> String?
        let open: (ChannelOpenPolicy.Decision) async -> ChannelOpenOutcome
    }

    static let authReason = "Confirm opening your account"
    static let authRequiredMessage = String(
        localized: "error_channel_open_auth_required",
        defaultValue: "Authentication required to open an account"
    )

    private let actions: Actions
    private var error: String?
    /// The quote confirmed: the saved open ends the offer while the node is asked.
    private var confirmedQuote: ChannelOpenQuote?
    private(set) var isOpening = false
    private(set) var isDone = false

    init(actions: Actions) {
        self.actions = actions
    }

    var quote: ChannelOpenQuote? {
        if isOpening || isDone { return confirmedQuote }
        if case let .offerOpen(quote) = actions.decision() { return quote }
        return nil
    }

    var feeWarning: String? {
        quote?.isHigh == true ? ChannelOpenFee.highFeeWarning : nil
    }

    /// Why the open failed, or why it is no longer on offer.
    var message: String? {
        if let error { return error }
        if isOpening || isDone { return nil }
        switch actions.decision() {
        case .offerOpen: return nil
        case let .none(reason): return ChannelOpenOutcome.notAllowed(reason).message
        case .offerMove: return ChannelOpenOutcome.notAllowed(.channelExists).message
        }
    }

    var canConfirm: Bool {
        !isOpening && !isDone && quote != nil
    }

    func confirm() async {
        guard canConfirm else { return }
        isOpening = true
        error = nil
        confirmedQuote = quote
        defer { isOpening = false }
        if actions.requiresAuth(), await !actions.authenticate(Self.authReason) {
            error = actions.authError() ?? Self.authRequiredMessage
            return
        }
        // Read again: the balance can move while the prompt is up.
        let outcome = await actions.open(actions.decision())
        if let message = outcome.message {
            error = message
        } else {
            isDone = true
        }
    }
}
