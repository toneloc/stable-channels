import Foundation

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
    /// The last open that ended with nothing moved, so its close event is not taken for a channel close.
    private var ended: EndedOpen?
    /// A cancel was asked for in this run: no second one until its close arrives.
    private var cancelInFlight = false
    /// The on-chain wallet lists the saved open's funding, so its balance no longer counts the coins it spent.
    private var walletListsFunding = false
    /// Read on each reconcile, which runs once the node is up; before that `open` cannot reach the node anyway.
    private var newestDepositConfirmations: Int?
    /// When the saved open was read: only a wallet sync after it can show an unreadable open has no channel.
    private let loadedAt = Date()
    /// The network fee of an open with the whole balance; nil until first estimated.
    private(set) var quotedFeeSats: UInt64?
    /// The saved open's channel and funding as the last reconcile found them.
    private var openChannel: ChannelSnapshot?
    private var fundingSight: FundingSight?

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
            ended: ended,
            fundingInWallet: fundingInWallet(),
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
            walletSyncedSinceLoad: opener.lastOnchainSyncEndedAt().map { $0 > loadedAt } ?? false,
            fundingInWallet: fundingInWallet(),
            lspPubkey: lspPubkey,
            now: now
        )
        commit(step, userChannelId: pendingOpen?.userChannelId)
        openChannel = pendingOpen.flatMap { open in listedChannels.first { open.owns($0, lspPubkey: lspPubkey) } }
        fundingSight = pendingOpen.flatMap(sight)
        walletListsFunding = fundingInWallet()
        newestDepositConfirmations = opener.newestDepositConfirmations()
    }

    /// Read live: whether the wallet lists the saved open's funding.
    private func fundingInWallet() -> Bool {
        pendingOpen?.fundingTxid.map { !$0.isEmpty && opener.listsOnchainTx($0) } ?? false
    }

    func onchainHoldsFunding(nodeListsChannel: Bool) -> Bool {
        ChannelOpenPolicy.onchainHoldsFunding(
            pendingOpen,
            walletListsFunding: walletListsFunding,
            nodeListsChannel: nodeListsChannel
        )
    }

    /// The open rule on the wallet's state and the open's own.
    func decide(_ wallet: ChannelOpenWallet, now: Date = Date()) -> ChannelOpenPolicy.Decision {
        ChannelOpenPolicy.decide(ChannelOpenPolicy.Inputs(
            presence: wallet.presence,
            isChannelClosing: wallet.isChannelClosing,
            isMovePending: wallet.isMovePending,
            hasPendingOpen: pendingOpen != nil,
            isOnchainSendInFlight: wallet.isOnchainSendInFlight,
            totalOnchainSats: wallet.totalOnchainSats,
            spendableOnchainSats: wallet.spendableOnchainSats,
            invoiceSecsLeft: invoiceSecsLeft(now: now),
            feeSats: quotedFeeSats,
            newestDepositConfirmations: newestDepositConfirmations
        ))
    }

    func refreshFee(balanceSats: UInt64) async {
        quotedFeeSats = await feeSats(balanceSats: balanceSats, depositsNewestFirst: opener.depositSatsNewestFirst())
    }

    var canCancel: Bool {
        ChannelOpenPolicy.canCancel(pendingOpen, sight: fundingSight, cancelInFlight: cancelInFlight)
    }

    var progress: ChannelOpenProgress? {
        guard let open = pendingOpen else { return nil }
        return ChannelOpenProgress(
            amountSats: open.amountSats > 0 ? open.amountSats : nil,
            fundingTxid: open.fundingTxid?.isEmpty == false ? open.fundingTxid : nil,
            confirmations: openChannel?.confirmations.map(Int.init),
            requiredConfirmations: openChannel?.confirmationsRequired.map(Int.init),
            canCancel: canCancel
        )
    }

    /// Gives up an open whose funding never reached the network by closing its channel. The funding stays
    /// saved, so on-chain sends stay held, until the close arrives.
    func cancel() -> ChannelOpenCancelOutcome {
        // Read again now: the funding can reach the wallet after the row offering Cancel was shown.
        guard var open = pendingOpen, let channel = openChannel,
              ChannelOpenPolicy.canCancel(open, sight: sight(open), cancelInFlight: cancelInFlight) else {
            log("CHANNEL_OPEN_CANCEL_REFUSED", [:])
            return .tooLate
        }
        let wasRequested = open.cancelRequested
        open.cancelRequested = true
        // Saved before the node is asked: its close can arrive before the call returns.
        save(open)
        cancelInFlight = true
        do {
            try opener.closeChannel(
                userChannelId: channel.userChannelId,
                counterpartyNodeId: channel.counterpartyNodeId
            )
        } catch {
            // The channel is still there, so the open goes on as it was, with a cancel from before a relaunch kept.
            open.cancelRequested = wasRequested
            save(open)
            cancelInFlight = false
            log("CHANNEL_OPEN_CANCEL_FAILED", ["error": "\(error)"])
            return .failed
        }
        log("CHANNEL_OPEN_CANCEL_REQUESTED", ["user_channel_id": channel.userChannelId])
        return .requested
    }

    private func sight(_ open: PendingChannelOpen) -> FundingSight? {
        guard let txid = open.fundingTxid, !txid.isEmpty else { return nil }
        return ChannelOpenPolicy.fundingSight(
            walletListsFunding: opener.listsOnchainTx(txid),
            confirmations: openChannel?.confirmations ?? 0,
            fundedAt: open.fundedAt,
            lastSyncEndedAt: opener.lastOnchainSyncEndedAt()
        )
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
        case .unrelated, .endedEarlier:
            return
        case let .save(open):
            save(open)
        case .ready, .fundedClose, .released:
            save(nil)
        case .cancelled:
            save(nil)
            ended = userChannelId.map { EndedOpen(userChannelId: $0, wasCancelled: true) } ?? ended
        case .refused:
            save(nil)
            wasRefusedInFlight = isOpenInFlight
            ended = userChannelId.map { EndedOpen(userChannelId: $0, wasCancelled: false) } ?? ended
        }
        // Read for the open as it was; the next reconcile reads it again.
        fundingSight = nil
        walletListsFunding = false
        if pendingOpen == nil { cancelInFlight = false }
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
