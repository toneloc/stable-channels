import Foundation

extension StabilityCoordinator {
    private static let confirmedStatusMessage = "Payment confirmed"

    // MARK: - Incoming Settlement Validation

    /// Validate a signed STABILITY_PAYMENT_V1 record bound to this payment: signature by
    /// the channel counterparty, lsp_to_user direction, amount and channel binding, and
    /// freshness. A replayed settlement_id is refused so a settlement never applies twice.
    /// Anything that fails validation downgrades to an ordinary Lightning receipt.
    func validateIncomingStabilitySettlement(
        customRecords: [StabilityTLVRecord],
        amountMsat: UInt64,
        paymentHash: String
    ) -> IncomingSettlementResult {
        guard let record = customRecords.first(where: { $0.typeNum == Constants.signedStabilityTLVType }) else {
            return .invalid
        }
        let channel = bookSync.currentStableChannel()
        // Missing local channel state is a retryable local condition, not a bad envelope.
        // Demoting it would dedupe the payment id and lose the backing credit for good.
        guard !channel.channelId.isEmpty else {
            auditLogger.log("STABILITY_PAYMENT_STATE_UNAVAILABLE", data: [
                "payment_hash": paymentHash,
                "amount_msat": "\(amountMsat)"
            ])
            return .stateUnavailable
        }
        switch TradeProtocol.parseSignedStabilitySettlement(
            data: record.value,
            expectedDirection: TradeProtocol.stabilityDirectionLspToUser,
            expectedChannelId: channel.channelId,
            actualAmountMsat: amountMsat,
            expectedCounterparty: channel.counterparty,
            now: UInt64(max(0, clock.nowSecs())),
            verifySignature: { [signatureVerifier] msg, sig, pubkey in
                signatureVerifier.verifySignature(message: msg, signature: sig, pubkey: pubkey)
            }
        ) {
        case .valid(let settlement):
            let seen = repositoryProvider.currentRepositories()?.paymentRepo.isSettlementSeen(
                settlementId: settlement.settlementId
            ) ?? false
            guard !seen else {
                auditLogger.log("STABILITY_SETTLEMENT_REPLAY_IGNORED", data: [
                    "settlement_id": settlement.settlementId,
                    "payment_hash": paymentHash
                ])
                return .replayed
            }
            return .valid(settlementId: settlement.settlementId)
        case .invalid(let reason):
            auditLogger.log("STABILITY_PAYMENT_INVALID", data: [
                "payment_hash": paymentHash,
                "amount_msat": "\(amountMsat)",
                "reason": reason
            ])
            return .invalid
        }
    }

    // MARK: - Outgoing Payment Success

    /// Handles a `paymentSuccessful` event if it belongs to a pending or recorded stability send.
    /// Returns the new status message when handled, or `nil` for ordinary user payments.
    func handleStabilityPaymentSuccessful(
        paymentId: String?,
        feePaidMsat: UInt64?
    ) -> String? {
        let repos = repositoryProvider.currentRepositories()
        let paymentIdString = paymentId.map { "\($0)" }
        if var pending = repos?.stabilityRepo.loadPendingSend() {
            if pending.paymentId.isEmpty {
                // Process died between the keysend and the marker update. Adopt this
                // event if it is our send (amount matches the marker), then reconcile
                // through the normal non-empty-id path below.
                if let paymentId, let paymentIdString,
                   nodeState.outboundPaymentAmountMsat(paymentId: paymentId) == pending.amountMsat {
                    _ = repos?.stabilityRepo.setPendingSendPaymentId(paymentIdString)
                    pending = PendingStabilitySend(
                        paymentId: paymentIdString,
                        amountMsat: pending.amountMsat,
                        price: pending.price,
                        createdAt: pending.createdAt
                    )
                    auditLogger.log("STABILITY_PAYMENT_MARKER_ADOPTED", data: [
                        "payment_id": paymentIdString,
                        "amount_msat": "\(pending.amountMsat)"
                    ])
                } else {
                    // Not our send (or node unavailable). Leave the marker for the
                    // reconcile path and avoid flushing in-memory backing through
                    // the normal outgoing-payment path.
                    return deferAsSyncing(
                        paymentIdString: paymentIdString,
                        feePaidMsat: feePaidMsat,
                        markPendingPush: true,
                        updatePaymentStatus: true,
                        paymentRepo: repos?.paymentRepo
                    )
                }
            }

            let matchesPendingStabilityPayment = paymentIdString.map { $0 == pending.paymentId } ?? false
            let reconciled = reconcilePendingOutgoingStabilityPayment(
                repos: repos,
                status: matchesPendingStabilityPayment ? "completed" : "pending"
            )
            if matchesPendingStabilityPayment {
                if reconciled {
                    updateCompletedPaymentStatus(
                        paymentIdString,
                        feePaidMsat: feePaidMsat,
                        paymentRepo: repos?.paymentRepo
                    )
                    bookSync.refreshBalancesAndPosition()
                    return Self.confirmedStatusMessage
                } else {
                    return deferAsSyncing(
                        paymentIdString: paymentIdString,
                        feePaidMsat: feePaidMsat,
                        markPendingPush: true,
                        updatePaymentStatus: false,
                        paymentRepo: repos?.paymentRepo
                    )
                }
            }

            if !reconciled {
                return deferAsSyncing(
                    paymentIdString: paymentIdString,
                    feePaidMsat: feePaidMsat,
                    markPendingPush: false,
                    updatePaymentStatus: true,
                    paymentRepo: repos?.paymentRepo
                )
            }
        }

        guard let paymentIdString else { return nil }
        let isRecordedStabilityPayment: Bool
        if let repos {
            isRecordedStabilityPayment =
                (try? repos.stabilityRepo.isOutgoingStabilityPayment(paymentId: paymentIdString)) == true
        } else {
            isRecordedStabilityPayment = false
        }
        guard isRecordedStabilityPayment else { return nil }

        updateCompletedPaymentStatus(paymentIdString, feePaidMsat: feePaidMsat, paymentRepo: repos?.paymentRepo)
        bookSync.refreshBalancesAndPosition()
        bookSync.saveChannelToDB(preserveBacking: true)
        return Self.confirmedStatusMessage
    }

    private func updateCompletedPaymentStatus(
        _ paymentIdString: String?,
        feePaidMsat: UInt64?,
        paymentRepo: (any StabilityPaymentStoring)?
    ) {
        guard let paymentIdString else { return }
        try? paymentRepo?.updatePaymentStatus(
            paymentId: paymentIdString,
            status: "completed",
            feeMsat: feePaidMsat
        )
    }

    private func deferAsSyncing(
        paymentIdString: String?,
        feePaidMsat: UInt64?,
        markPendingPush: Bool,
        updatePaymentStatus: Bool,
        paymentRepo: (any StabilityPaymentStoring)?
    ) -> String {
        if markPendingPush {
            sharedState.setPendingPushPayment(true)
        }
        if updatePaymentStatus {
            updateCompletedPaymentStatus(paymentIdString, feePaidMsat: feePaidMsat, paymentRepo: paymentRepo)
        }
        bookSync.saveChannelToDB(preserveBacking: true)
        return StabilitySurface.current.syncingPaymentStatus
    }
}
