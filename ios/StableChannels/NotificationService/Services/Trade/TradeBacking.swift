import Foundation

// This file belongs to BOTH the app and notification extension targets.

/// How much backing a trade or a SYNC leaves after the target changes.
extension TradeProtocol {
    static func tradeBackingAfterDelta(
        receiverSats: UInt64,
        currentBackingSats: UInt64,
        currentExpectedUSD: Double,
        newExpectedUSD: Double,
        price: Double
    ) -> UInt64? {
        let normalizedExpected = normalizeExpectedUSD(newExpectedUSD)
        guard currentExpectedUSD.isFinite, currentExpectedUSD >= 0,
              normalizedExpected.isFinite, normalizedExpected >= 0,
              price.isFinite, price > 0 else { return nil }
        let receiverUSD = BitcoinUnits.usd(sats: receiverSats, price: price)
        guard normalizedExpected <= receiverUSD else { return nil }
        if normalizedExpected == 0 {
            return allocationDriftIsActionable(
                backingSats: currentBackingSats,
                expectedUSD: currentExpectedUSD,
                price: price
            ) ? nil : 0
        }

        guard let currentTargetSats = BitcoinUnits.floorTargetSats(usd: currentExpectedUSD, price: price),
              let newTargetSats = BitcoinUnits.floorTargetSats(usd: normalizedExpected, price: price)
        else { return nil }
        let backing: UInt64
        if normalizedExpected >= currentExpectedUSD {
            let delta = newTargetSats - currentTargetSats
            let (value, overflow) = currentBackingSats.addingReportingOverflow(delta)
            guard !overflow else { return nil }
            backing = value
        } else {
            let delta = currentTargetSats - newTargetSats
            guard delta <= currentBackingSats else { return nil }
            backing = currentBackingSats - delta
        }
        var normalizedBacking = backing
        if currentExpectedUSD < 0.01, currentBackingSats == 0, backing <= receiverSats {
            let nativeUSD = BitcoinUnits.usd(sats: receiverSats - backing, price: price)
            if nativeUSD < 0.01 { normalizedBacking = receiverSats }
        }
        return normalizedBacking > 0 && normalizedBacking <= receiverSats ? normalizedBacking : nil
    }

    /// Reconcile an authenticated target using our allocation and price, bounded by our balance.
    /// Unlike a new trade, a correction must not fail just because its target exceeds capacity
    /// (#318). Zero-target settlement is handled separately by the caller.
    static func syncBackingAfterDelta(
        receiverSats: UInt64,
        currentBackingSats: UInt64,
        currentExpectedUSD: Double,
        newExpectedUSD: Double,
        price: Double
    ) -> UInt64? {
        guard currentExpectedUSD.isFinite, currentExpectedUSD >= 0,
              newExpectedUSD.isFinite, newExpectedUSD > 0,
              price.isFinite, price > 0 else { return nil }
        if let backing = tradeBackingAfterDelta(
            receiverSats: receiverSats,
            currentBackingSats: currentBackingSats,
            currentExpectedUSD: currentExpectedUSD,
            newExpectedUSD: newExpectedUSD,
            price: price
        ) {
            return backing
        }

        // Use cumulative floors, as trades do, without repricing the existing position or
        // adopting the peer's backing. This preserves unsettled drift through corrections.
        let int64Max = UInt64(Int64.max)
        guard let currentTarget = BitcoinUnits.floorTargetSats(usd: currentExpectedUSD, price: price),
              let newTarget = BitcoinUnits.floorTargetSats(usd: newExpectedUSD, price: price),
              currentTarget <= int64Max, newTarget <= int64Max,
              currentBackingSats <= int64Max, receiverSats <= int64Max else { return nil }
        let delta = Int64(newTarget) - Int64(currentTarget)
        let current = Int64(currentBackingSats)
        let receiver = Int64(receiverSats)
        let backing: Int64
        if delta >= 0 {
            // Clamp before adding to avoid overflowing on a large correction.
            let available = max(receiver - current, 0)
            backing = min(current, receiver) + min(delta, available)
        } else {
            backing = min(max(current + delta, 0), receiver)
        }
        return backing > 0 ? UInt64(backing) : nil
    }

    /// The backing an uncorrelated SYNC writes. A zero target keeps leftover backing only up to
    /// what the LSP still books: its signed residue settles via the stability machinery (#322),
    /// while a signed backing of 0 means the LSP already booked the close, so the wallet's stale
    /// pre-exit allocation is released rather than paid away as phantom surplus.
    /// The LSP's figure is never taken past `backingLimitWithoutNewDebt`: a signature proves who
    /// sent the SYNC, not that the wallet agreed to owe more.
    /// Nil means the SYNC cannot be applied yet and must be retried.
    static func uncorrelatedSyncBacking(
        receiverSats: UInt64,
        currentBackingSats: UInt64,
        currentExpectedUSD: Double,
        sync: TradeControlMessage.Sync,
        price: Double,
        answersWaitingSend: Bool = false
    ) -> UInt64? {
        let newExpectedUSD = normalizeExpectedUSD(sync.expectedUSD)
        // A sync that answers a send still waiting for the LSP's books carries the backing the LSP
        // booked for that send, at its own price. Worked out from the target change at today's
        // price instead, the backing ends off the LSP's whenever the price moved, and the next
        // stability payment pays or claims the gap. The LSP's figure may lower the backing to what
        // it booked, never raise it past what the wallet held or the channel holds. Other
        // corrections keep the wallet's own backing, as before.
        if newExpectedUSD == 0 || (answersWaitingSend && sync.backingSats > 0) {
            guard let limit = StabilityAllocation.backingLimitWithoutNewDebt(
                currentBackingSats: currentBackingSats,
                currentExpectedUSD: currentExpectedUSD,
                newExpectedUSD: newExpectedUSD,
                price: price
            ) else { return nil }
            let backing = min(currentBackingSats, sync.backingSats, receiverSats, limit)
            return newExpectedUSD == 0 || backing > 0 ? backing : nil
        }
        if currentBackingSats > 0, sync.expectedUSD == currentExpectedUSD {
            return min(currentBackingSats, receiverSats)
        }
        return syncBackingAfterDelta(
            receiverSats: receiverSats,
            currentBackingSats: currentBackingSats,
            currentExpectedUSD: currentExpectedUSD,
            newExpectedUSD: sync.expectedUSD,
            price: price
        )
    }

    private static func allocationDriftIsActionable(
        backingSats: UInt64,
        expectedUSD: Double,
        price: Double
    ) -> Bool {
        let currentValue = BitcoinUnits.usd(sats: backingSats, price: price)
        let driftUSD = abs(currentValue - expectedUSD)
        if expectedUSD < StabilizationPolicy.minimumStableUSD { return driftUSD >= StabilizationPolicy.thresholdUSD }
        let driftPercent = driftUSD / expectedUSD * 100
        return driftUSD >= StabilizationPolicy.thresholdUSD && driftPercent >= StabilizationPolicy.thresholdPercent
    }
}
