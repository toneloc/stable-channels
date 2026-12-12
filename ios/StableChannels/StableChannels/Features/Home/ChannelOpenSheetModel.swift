import Foundation
import Observation

extension ChannelOpenWallet {
    /// The open rule's wallet inputs, read from AppState in this one place.
    @MainActor init(_ appState: AppState) {
        self.init(
            presence: appState.channelPresence,
            isChannelClosing: appState.isChannelClosing,
            isMovePending: appState.isSweeping,
            isOnchainSendInFlight: !appState.pendingOutboundSend.entries.isEmpty,
            totalOnchainSats: appState.onchainBalanceSats,
            spendableOnchainSats: appState.spendableOnchainSats,
            lightningSats: appState.lightningBalanceSats
        )
    }
}

extension ChannelOpenSheetModel.Actions {
    /// The sheet wired to the app: on-chain sends' payment confirmation, and the open use case.
    @MainActor static func live(_ appState: AppState) -> Self {
        Self(
            decision: { appState.channelOpenService.decide(ChannelOpenWallet(appState)) },
            refreshQuote: { await appState.channelOpenService.refreshFee(balanceSats: appState.spendableOnchainSats) },
            requiresAuth: { UserDefaults.standard.bool(forKey: Constants.transactionAuthEnabledKey) },
            authenticate: { await appState.authenticate(reason: $0) },
            authError: { appState.authError },
            open: { decision in
                // A message left by an earlier refusal or cancel would read as news about this open.
                appState.statusMessage = ""
                return await appState.channelOpenService.open(lsp: appState.activeLSP, decision: decision)
            }
        )
    }
}

/// The confirm sheet of an open from on-chain funds: what it shows, and its one intent.
@MainActor @Observable
final class ChannelOpenSheetModel {
    struct Actions {
        let decision: () -> ChannelOpenPolicy.Decision
        /// Estimates the fee again, so the sheet never shows an hours-old quote.
        let refreshQuote: () async -> Void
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

    static let quoteChangedMessage = String(
        localized: "error_channel_open_quote_changed",
        defaultValue: "The amount or network fee changed. Check it and tap Open account again."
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

    func load() async {
        await actions.refreshQuote()
    }

    var canConfirm: Bool {
        !isOpening && !isDone && quote != nil
    }

    func confirm() async {
        guard canConfirm else { return }
        // Read before opening starts: from then on `quote` is the confirmed one.
        confirmedQuote = quote
        isOpening = true
        error = nil
        defer { isOpening = false }
        if actions.requiresAuth(), await !actions.authenticate(Self.authReason) {
            error = actions.authError() ?? Self.authRequiredMessage
            return
        }
        // Read again: the balance or the fee can move while the prompt is up. Open only what was confirmed.
        let decision = actions.decision()
        guard let confirmed = confirmedQuote, decision == .offerOpen(confirmed) else {
            confirmedQuote = nil
            // A new quote asks for another tap; no open on offer any more says why through `message`.
            if case .offerOpen = decision { error = Self.quoteChangedMessage }
            return
        }
        let outcome = await actions.open(decision)
        if let message = outcome.message {
            error = message
        } else {
            isDone = true
        }
    }
}
