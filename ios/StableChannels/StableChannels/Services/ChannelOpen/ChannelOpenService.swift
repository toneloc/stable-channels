import Foundation
import LDKNode

@MainActor @Observable
final class ChannelOpenService {
    private let opener: any ChannelOpening
    private let store: any ChannelOpenStore
    private let feeRates: any RecommendedFeesProviding
    private let makeChainServers: ([String]) -> any TxPresenceProviding
    private let log: (String, [String: Any]) -> Void
    /// Cancelled opens the node goes on counting a channel amount for.
    let cancelledOpens: CancelledChannelOpens
    /// The saved open, mirrored from the store so views follow it.
    private(set) var pendingOpen: PendingChannelOpen?
    /// The node call runs: its open may still be funded, so the node's list must not drop it.
    private var isOpenInFlight = false
    /// A refusal ended the open while its call ran.
    private var wasRefusedInFlight = false
    /// When a cancel was asked for in this run: no second one until its close arrives or `cancelRetrySecs` pass.
    private var cancelAskedAt: Date?
    /// The funding of a cancelled open the last reconcile found the wallet lists: it reached the network after all.
    private(set) var cancelledFundingSeen: String?
    /// The on-chain wallet lists the saved open's funding, so its balance no longer counts the coins it spent.
    private var walletListsFunding = false
    /// Read by a reconcile with no channel and no saved open, the only state the open rule uses it in.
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
        makeChainServers: @escaping ([String])
            -> any TxPresenceProviding = { TxConfirmationResolver.singlePass(chainURLs: $0) },
        log: @escaping (String, [String: Any]) -> Void = AuditService.log
    ) {
        self.opener = opener
        self.store = store
        self.feeRates = feeRates
        self.makeChainServers = makeChainServers
        self.log = log
        cancelledOpens = CancelledChannelOpens(store: store, opener: opener, log: log)
        pendingOpen = store.readPendingOpen(log: log)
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
            try await opener.connect(pubkey: lsp.pubkey, address: lsp.address)
            // The open spends all that is spendable: coins that arrived while connecting were never reviewed.
            guard opener.spendableOnchainSats() == quote.amountSats else { throw ChannelOpenFailure.insufficientFunds }
            let userChannelId = try await opener.openChannelWithAll(pubkey: lsp.pubkey, address: lsp.address)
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
        closeReason: ClosureReason? = nil,
        now: Date = Date()
    ) -> ChannelOpenStep {
        guard let fundingInWallet = try? opener.listsFunding(of: pendingOpen) else { return .unrelated }
        let step = ChannelOpenPolicy.step(
            open: pendingOpen,
            event: ChannelOpenEvent(
                kind, userChannelId: userChannelId, counterparty: counterparty, listed: listedChannels,
                closeReason: closeReason
            ),
            lspPubkey: lspPubkey,
            knownChannelIds: knownChannelIds,
            ended: store.endedOpen,
            fundingInWallet: fundingInWallet,
            now: now
        )
        commit(step, userChannelId: userChannelId)
        return step
    }

    /// Settles the saved open against the node's channels, for the events the app never saw, and says what
    /// the list was to it.
    @discardableResult
    func reconcile(listedChannels: [ChannelSnapshot], lspPubkey: String, now: Date = Date()) -> ChannelOpenStep {
        // A stopped node lists no channels, which would read as the open's channel closing.
        guard opener.isRunning else { return .unrelated }
        let syncEndedAt = opener.lastOnchainSyncEndedAt()
        // Each read scans every payment, so it is read once and again only if the step changed the open.
        let openBefore = pendingOpen
        guard let listsFundingBefore = try? opener.listsFunding(of: pendingOpen) else {
            fundingSight = nil
            return .unrelated
        }
        let step = ChannelOpenPolicy.reconcile(
            open: pendingOpen,
            listed: listedChannels,
            isOpenInFlight: isOpenInFlight,
            walletSyncedSinceLoad: syncEndedAt.map { $0 > loadedAt } ?? false,
            lastSyncEndedAt: syncEndedAt,
            fundingInWallet: listsFundingBefore,
            lspPubkey: lspPubkey,
            now: now
        )
        commit(step, userChannelId: pendingOpen?.userChannelId)
        if !ChannelOpenPolicy.cancelInFlight(askedAt: cancelAskedAt, now: now) { cancelAskedAt = nil }
        let listsNow = pendingOpen == openBefore ? listsFundingBefore : (try? opener.listsFunding(of: pendingOpen))
        guard let listsFunding = listsNow else {
            fundingSight = nil
            return step
        }
        openChannel = pendingOpen.flatMap { open in listedChannels.first { open.owns($0, lspPubkey: lspPubkey) } }
        fundingSight = pendingOpen.flatMap {
            opener.fundingSight($0, confirmations: openChannel?.confirmations ?? 0, walletListsFunding: listsFunding)
        }
        walletListsFunding = listsFunding
        cancelledFundingSeen = cancelledOpens.dropFundingsSeen().first
        // The scan reads every payment, and only an open with no channel and no saved open uses it.
        if listedChannels.isEmpty, pendingOpen == nil {
            newestDepositConfirmations = opener.newestDepositConfirmations()
        }
        return step
    }

    func onchainHoldsFunding(listedChannels: [ChannelSnapshot]) -> Bool {
        ChannelOpenPolicy.onchainHoldsFunding(
            pendingOpen,
            walletListsFunding: walletListsFunding,
            listed: listedChannels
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
            newestDepositConfirmations: newestDepositConfirmations,
            isNodeRunning: opener.isRunning,
            lightningSats: wallet.lightningSats
        ))
    }

    func refreshFee(balanceSats: UInt64) async {
        guard let deposits = try? opener.depositSatsNewestFirst() else {
            quotedFeeSats = nil
            return
        }
        quotedFeeSats = await feeSats(balanceSats: balanceSats, depositsNewestFirst: deposits)
    }

    var canCancel: Bool {
        ChannelOpenPolicy.canCancel(pendingOpen, sight: fundingSight, cancelInFlight: cancelAskedAt != nil)
    }

    var progress: ChannelOpenProgress? {
        ChannelOpenProgress.of(pendingOpen, channel: openChannel, canCancel: canCancel)
    }

    /// Gives up an open whose funding never reached the network by closing its channel, once a fresh wallet
    /// sync and every chain server at `chainURLs` agree. The funding stays saved, so on-chain sends stay held,
    /// until the close arrives.
    func cancel(chainURLs: [String], now: Date = Date()) async -> ChannelOpenCancelOutcome {
        guard let asked = pendingOpen, canCancel else {
            log("CHANNEL_OPEN_CANCEL_REFUSED", [:])
            return .tooLate
        }
        // Held through the checks, so a second tap does not ask again.
        cancelAskedAt = now
        let checker = ChannelOpenCancelCheck(opener: opener, chainServers: makeChainServers(chainURLs))
        let (check, channel) = await checker.run(asked)
        guard check == .allowed, let channel, var open = pendingOpen, open == asked else {
            cancelAskedAt = nil
            log("CHANNEL_OPEN_CANCEL_REFUSED", ["check": "\(check)"])
            return ChannelOpenCancelOutcome(notCancelled: check)
        }
        open.cancelRequested = true
        open.cancelChannelId = channel.channelId
        // Saved before the node is asked: its close can arrive before the call returns.
        save(open)
        do {
            try opener.closeChannel(
                userChannelId: channel.userChannelId,
                counterpartyNodeId: channel.counterpartyNodeId
            )
        } catch {
            // The channel is still there, so the open goes on as it was, with a cancel from before a relaunch kept.
            save(asked)
            cancelAskedAt = nil
            log("CHANNEL_OPEN_CANCEL_FAILED", ["error": "\(error)"])
            return .failed
        }
        log("CHANNEL_OPEN_CANCEL_REQUESTED", ["user_channel_id": channel.userChannelId])
        return .requested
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

    /// The wallet was replaced: its open, invoice and cancelled opens are gone with it.
    func reset() {
        save(nil)
        store.firstPaymentInvoiceAt = nil
        store.cancelledOpens = [:]
        store.endedOpen = nil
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
            // Booked before the open is cleared, so a relaunch between the two still leaves its amount out.
            if let open = pendingOpen { cancelledOpens.book(open) }
            store.endedOpen = userChannelId.map { EndedOpen(userChannelId: $0, wasCancelled: true) } ?? store.endedOpen
            save(nil)
        case .refused:
            store.endedOpen = userChannelId.map { EndedOpen(userChannelId: $0, wasCancelled: false) } ?? store.endedOpen
            save(nil)
            wasRefusedInFlight = isOpenInFlight
        }
        // Read for the open as it was; the next reconcile reads it again.
        fundingSight = nil
        walletListsFunding = false
        if pendingOpen == nil { cancelAskedAt = nil }
        log("CHANNEL_OPEN_STEP", ["step": "\(step)", "user_channel_id": userChannelId ?? ""])
    }

    /// The store first: the open is on disk before anything acts on it.
    private func save(_ open: PendingChannelOpen?) {
        store.writePendingOpen(open, log: log)
        pendingOpen = open
    }
}
