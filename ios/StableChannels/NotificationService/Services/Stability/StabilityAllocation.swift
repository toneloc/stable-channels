import Foundation

// This file belongs to BOTH the app and notification extension targets.

/// Settlement-side allocation rules, shared by the app and notification extension so every
/// incoming-stability write path credits backing the same way (#320). Mirrors Android's
/// `StabilityService.backingAfterIncomingStability`.
enum StabilityAllocation {
    /// Use Rust's local shortfall rule: excess receipts stay native and existing surplus stays
    /// backing. Apply the credit to the committed books, bounded by the actual received sats. Do not
    /// cap against a live balance snapshot: it can already include a later withdrawal whose event
    /// has not been accounted for. Nil on invalid books, so the caller rolls back and retries.
    static func backingAfterIncomingStability(
        currentBackingSats: Int64,
        expectedUSD: Double,
        price: Double,
        amountSats: Int64
    ) -> Int64? {
        guard currentBackingSats >= 0, expectedUSD.isFinite, expectedUSD >= 0,
              price.isFinite, price > 0, amountSats > 0,
              let equilibrium = BitcoinUnits.floorTargetSats(usd: expectedUSD, price: price),
              equilibrium <= UInt64(Int64.max) else { return nil }
        let targetSats = Int64(equilibrium)
        if currentBackingSats >= targetSats { return currentBackingSats }
        // Cap the credit before adding so even an excessive amount cannot overflow.
        return currentBackingSats + min(amountSats, targetSats - currentBackingSats)
    }

    /// The most backing a target change may leave without adding to what the wallet owes the LSP:
    /// the new target's own sats plus the surplus already owed before it. Backing above that would
    /// be paid out by the next stability check. Nil when a target has no sats value at this price.
    static func backingLimitWithoutNewDebt(
        currentBackingSats: UInt64,
        currentExpectedUSD: Double,
        newExpectedUSD: Double,
        price: Double
    ) -> UInt64? {
        guard let currentTarget = BitcoinUnits.floorTargetSats(usd: currentExpectedUSD, price: price),
              let newTarget = BitcoinUnits.floorTargetSats(usd: newExpectedUSD, price: price) else { return nil }
        let alreadyOwed = currentBackingSats > currentTarget ? currentBackingSats - currentTarget : 0
        let (limit, overflow) = newTarget.addingReportingOverflow(alreadyOwed)
        return overflow ? nil : limit
    }

    /// The backing a payment row writes: incoming stability credits only the local shortfall;
    /// every other delta already moved sats, so it keeps the existing floor-at-zero debit clamp.
    /// Nil when an incoming-stability credit cannot be computed (row must be retried).
    static func backingAfterPayment(
        currentBackingSats: Int64,
        expectedUSD: Double,
        price: Double?,
        deltaSats: Int64,
        paymentType: String,
        direction: String
    ) -> Int64? {
        guard paymentType == "stability", direction == "received" else {
            return max(0, currentBackingSats + deltaSats)
        }
        return backingAfterIncomingStability(
            currentBackingSats: currentBackingSats,
            expectedUSD: expectedUSD,
            price: price ?? 0,
            amountSats: deltaSats
        )
    }
}
