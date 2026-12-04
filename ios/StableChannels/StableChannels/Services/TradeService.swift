import Foundation
import LDKNode

struct TradeExecutionResult {
    let paymentId: String
    let newExpectedUSD: Double
    let btcAmount: Double
    let tradeDbId: Int64
}

/// Builds a durable, correlated TRADE_V1 request and sends its non-refundable fee.
final class TradeService {
    private let nodeService: any AppNodeService
    private let databaseService: DatabaseService

    /// The app-group balance cache, read when no live channel is available.
    private let balanceCache: UserDefaults?
    private let stabilityEnabled: Bool

    init(
        nodeService: any AppNodeService,
        databaseService: DatabaseService,
        balanceCache: UserDefaults? = UserDefaults(suiteName: Constants.appGroupIdentifier),
        stabilityEnabled: Bool = BuildFeatures.stability
    ) {
        self.nodeService = nodeService
        self.databaseService = databaseService
        self.balanceCache = balanceCache
        self.stabilityEnabled = stabilityEnabled
    }

    private func liveSnapshot(sc: StableChannel, price: Double,
                              refresh: Bool) -> (snapshot: StabilizationSnapshot, lspSpendableSats: UInt64)? {
        if refresh {
            nodeService.refreshChannels()
        }
        if let channel = ChannelSnapshot.readyStable(
            in: nodeService.channels.map(ChannelSnapshot.init),
            userChannelId: sc.userChannelId
        ) {
            let capacity = channel.outboundCapacityMsat / 1000
            let lspSpendable = LspBackingPolicy.lspSpendableSats(inboundCapacityMsat: channel.inboundCapacityMsat)
            let snapshot = StabilizationSnapshot(receiverSats: capacity + (channel.unspendablePunishmentReserve ?? 0),
                                                 spendableSats: capacity, backingSats: sc.backingSats,
                                                 expectedUSD: sc.expectedUSD.amount, price: price)
            return (snapshot: snapshot, lspSpendableSats: lspSpendable)
        }
        let ud = balanceCache
        let cachedSats = UInt64(bitPattern: Int64(ud?.integer(forKey: AppState.BalanceCacheKey.lightning) ?? 0))
        let hasReady = ud?.bool(forKey: AppState.BalanceCacheKey.hasReadyChannel) ?? false
        guard hasReady, cachedSats > 0 else { return nil }
        let snapshot = StabilizationSnapshot(receiverSats: cachedSats,
                                             spendableSats: cachedSats, backingSats: sc.backingSats,
                                             expectedUSD: sc.expectedUSD.amount, price: price)
        // A cache written before the LSP side was recorded counts it as unfunded.
        let lspSpendable = UInt64(bitPattern: Int64(ud?.integer(forKey: AppState.BalanceCacheKey.lspSpendable) ?? 0))
        return (snapshot: snapshot, lspSpendableSats: lspSpendable)
    }

    func maxSellCents(sc: StableChannel, price: Double) -> UInt64 {
        guard stabilityEnabled else { return 0 }
        guard let live = liveSnapshot(sc: sc, price: price, refresh: false) else { return 0 }
        let headroom = LspBackingPolicy.headroomCents(
            expectedUSD: sc.expectedUSD.amount, lspSpendableSats: live.lspSpendableSats, price: price
        )
        let capped = min(live.snapshot.maxOrderCents(), headroom)
        // Too little headroom can leave an amount the trade itself refuses (the fee rounds it away).
        return live.snapshot.accepts(capped) ? capped : 0
    }

    func executeBuy(
        sc: StableChannel,
        amountUSD: Double,
        feeUSD: Double,
        price: Double
    ) throws -> TradeExecutionResult {
        guard stabilityEnabled else { throw TradeValidationError.unavailableInThisBuild }
        guard price.isFinite, price > 0 else { throw TradeValidationError.invalidPrice }
        guard amountUSD.isFinite, amountUSD > 0 else { throw TradeValidationError.invalidAmount }
        guard amountUSD <= sc.expectedUSD.amount else {
            throw TradeValidationError.exceedsStableBalance
        }
        let netAmount = amountUSD - feeUSD
        return try preparePersistAndSend(
            sc: sc,
            action: "buy",
            amountUSD: amountUSD,
            amountBTC: netAmount / price,
            feeUSD: feeUSD,
            newExpectedUSD: max(sc.expectedUSD.amount - amountUSD, 0),
            price: price
        )
    }

    func executeSell(
        sc: StableChannel,
        amountUSD: Double,
        feeUSD: Double,
        price: Double
    ) throws -> TradeExecutionResult {
        guard stabilityEnabled else { throw TradeValidationError.unavailableInThisBuild }
        guard price.isFinite, price > 0 else { throw TradeValidationError.invalidPrice }
        guard amountUSD.isFinite, amountUSD > 0 else { throw TradeValidationError.invalidAmount }
        let netAmount = amountUSD - feeUSD
        return try preparePersistAndSend(
            sc: sc,
            action: "sell",
            amountUSD: amountUSD,
            amountBTC: netAmount / price,
            feeUSD: feeUSD,
            newExpectedUSD: sc.expectedUSD.amount + netAmount,
            price: price
        )
    }

    private func preparePersistAndSend(
        sc: StableChannel,
        action: String,
        amountUSD: Double,
        amountBTC: Double,
        feeUSD: Double,
        newExpectedUSD: Double,
        price: Double
    ) throws -> TradeExecutionResult {
        guard let live = liveSnapshot(sc: sc, price: price, refresh: true) else {
            throw TradeValidationError.channelNotReady
        }
        let snapshot = live.snapshot
        if newExpectedUSD > sc.expectedUSD.amount {
            guard live.lspSpendableSats > 0 else { throw TradeValidationError.lspSideUnfunded }
            let maxBackedUSD = LspBackingPolicy.maxBackedUSD(lspSpendableSats: live.lspSpendableSats, price: price)
            guard newExpectedUSD <= maxBackedUSD else {
                throw TradeValidationError.exceedsLspBacking(LspBackingPolicy.headroomCents(
                    expectedUSD: sc.expectedUSD.amount, lspSpendableSats: live.lspSpendableSats, price: price
                ))
            }
            guard amountUSD * 100 < Double(Int64.max),
                  snapshot.accepts(UInt64((amountUSD * 100 + 1e-7).rounded(.down))) else {
                throw TradeValidationError.stabilizationLimit(snapshot.maxOrderCents())
            }
        }
        // A refused preparation is terminal for this attempt and nothing has been sent yet,
        // so the reason reaches the caller unchanged instead of collapsing into one string.
        let prepared = try TradeProtocol.prepareOrFailure(
            channelId: sc.channelId,
            userChannelId: sc.userChannelId,
            currentExpectedUSD: sc.expectedUSD.amount,
            currentBackingSats: sc.backingSats,
            receiverSats: snapshot.receiverSats,
            spendableSats: snapshot.spendableSats,
            action: action,
            amountUSD: amountUSD,
            amountBTC: amountBTC,
            feeUSD: feeUSD,
            newExpectedUSD: newExpectedUSD,
            quotePrice: price
        ).get()

        // Persist the exact signed payload and local allocation before the fee can leave.
        let tradeDbId = try databaseService.channelRepo.recordPreparedTrade(prepared)
        let paymentIdString: String
        do {
            let signature = try nodeService.signMessage(Array(prepared.requestPayload.utf8))
            let envelope: [String: Any] = [
                "payload": prepared.requestPayload,
                "signature": signature
            ]
            let envelopeData = try JSONSerialization.data(
                withJSONObject: envelope,
                options: [.sortedKeys, .withoutEscapingSlashes]
            )
            let paymentId = try nodeService.sendKeysendWithTLV(
                amountMsat: prepared.feeMsat,
                to: sc.counterparty,
                tlvs: [CustomTlvRecord(
                    typeNum: Constants.stableChannelTLVType,
                    value: envelopeData
                )]
            )
            paymentIdString = "\(paymentId)"
        } catch {
            // LDK can fail to persist its payment row after starting the keysend. Leave the
            // prepared row recoverable so it keeps the next trade blocked until resolved.
            if let nodeError = error as? NodeError, case .PersistenceFailed = nodeError {
                AuditService.log("TRADE_SEND_OUTCOME_UNKNOWN", data: ["trade_id": prepared.tradeId])
                throw TradeValidationError.sendOutcomeUnknown
            }
            _ = try? databaseService.channelRepo.markTradeSendFailed(tradeDbId: tradeDbId)
            throw error
        }

        // The payment has left the node at this point. A local bookkeeping failure must not
        // report a send failure (or invite the user to pay the non-refundable fee twice).
        let attached = (try? databaseService.channelRepo.attachTradePaymentId(
            tradeDbId: tradeDbId,
            paymentId: paymentIdString
        )) == true
        if !attached {
            AuditService.log("TRADE_PAYMENT_ID_PERSIST_FAILED", data: [
                "trade_db_id": "\(tradeDbId)",
                "trade_id": prepared.tradeId,
                "payment_id": paymentIdString
            ])
        }
        AuditService.log("TRADE_MESSAGE_SENT", data: [
            "trade_id": prepared.tradeId,
            "request_hash": prepared.requestHash,
            "payment_id": paymentIdString,
            "fee_msat": "\(prepared.feeMsat)",
            "new_expected_usd": "\(prepared.newExpectedUSD)",
            "new_backing_sats": "\(prepared.newBackingSats)"
        ])
        return TradeExecutionResult(
            paymentId: paymentIdString,
            newExpectedUSD: prepared.newExpectedUSD,
            btcAmount: amountBTC,
            tradeDbId: tradeDbId
        )
    }
}
