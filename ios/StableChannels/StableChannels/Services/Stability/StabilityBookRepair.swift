import Foundation

extension StabilityCoordinator {
    // MARK: - Book Repair & Settlement Sizing

    /// Heal books that claim more backing than the channel holds.
    /// backing > receiver cannot happen in normal operation: the backing is a slice of that
    /// balance. It means a withdrawal moved sats out without its stable-books deduction.
    func repairBooksAboveLiveBalance() {
        let repos = bookHost.currentRepositories()
        let price = priceSnapshot().accountingPrice
        repairBooksAboveLiveBalance(repos: repos, price: price)
    }

    func repairBooksAboveLiveBalance(repos: StabilityRepositories?, price: Double) {
        guard let repos else { return }
        let useCase = repos.makeRepairBooksUseCase()
        var channel = bookHost.currentStableChannel()
        let context = bookHost.repairContext(price: price)

        guard let repair = useCase.execute(channel: &channel, context: context) else {
            return
        }
        bookHost.applyStableChannel(channel)
        bookHost.saveChannelToDB(preserveBacking: false)

        auditLog("BOOKS_REPAIRED_ABOVE_LIVE_BALANCE", [
            "user_channel_id": channel.userChannelId,
            "overflow_sats": "\(repair.overflowSats)",
            "usd_deducted": "\(repair.usdDeducted)",
            "old_expected_usd": "\(repair.oldExpectedUSD)",
            "new_expected_usd": "\(repair.newExpectedUSD)",
            "backing_sats": "\(channel.backingSats)",
            "btc_price": "\(price)"
        ])
        // The repair prices what left at today's price; the LSP books it at its own. Payments to it
        // wait for its books, as after a deferred send (a send whose success the notification
        // extension handled has no mark of its own).
        do {
            try bookHost.markAwaitingLspBooks(
                paymentId: "repair:\(channel.userChannelId):\(nowSecs)",
                userChannelId: channel.userChannelId
            )
        } catch {
            auditLog("LSP_BOOKS_WAIT_MARK_FAILED", ["error": error.localizedDescription])
        }
    }

    /// Computes the stability settlement amount in whole sats, capped to spendable channel capacity
    /// and single-HTLC limits so payments do not attempt to spend the unspendable channel reserve
    /// or exceed counterparty HTLC constraints.
    func calculateSettlementAmountMsat(
        dollarsFromPar: Double,
        price: Double,
        outboundCapacityMsat: UInt64? = nil,
        nextOutboundHtlcLimitMsat: UInt64? = nil
    ) -> UInt64 {
        calculateSettlementAmountMsat(
            dollarsFromPar: dollarsFromPar,
            price: price,
            outboundCapacityMsat: outboundCapacityMsat,
            nextOutboundHtlcLimitMsat: nextOutboundHtlcLimitMsat,
            userChannelId: nil
        )
    }

    func calculateSettlementAmountMsat(
        dollarsFromPar: Double,
        price: Double,
        outboundCapacityMsat: UInt64? = nil,
        nextOutboundHtlcLimitMsat: UInt64? = nil,
        userChannelId: String?
    ) -> UInt64 {
        let capacity: UInt64?
        let htlcLimit: UInt64?
        if let outboundCapacityMsat {
            capacity = outboundCapacityMsat
            htlcLimit = nextOutboundHtlcLimitMsat
        } else {
            let channels = node.currentChannels()
            let targetUserChannelId = userChannelId ?? bookHost.currentStableChannel().userChannelId
            if let readyChannel = StabilityEngine.matchingReadyChannel(
                in: channels,
                userChannelId: targetUserChannelId
            ) {
                capacity = readyChannel.outboundCapacityMsat
                htlcLimit = readyChannel.nextOutboundHtlcLimitMsat
            } else {
                logNoMatchingChannel(userChannelId: targetUserChannelId, totalChannels: channels.count)
                return 0
            }
        }
        return StabilityService.calculateSettlementAmountMsat(
            dollarsFromPar: dollarsFromPar,
            price: price,
            outboundCapacityMsat: capacity,
            nextOutboundHtlcLimitMsat: htlcLimit
        )
    }
}
