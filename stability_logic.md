# How Stable Channels Settlement Works

## Overview

Stable Channels creates synthetic USD stability inside a Lightning channel. Two parties — a Stable Receiver (user, wants dollar stability) and a Stable Provider (LSP, takes leveraged BTC exposure) — continuously settle based on the BTC/USD price.

## Key Variables

- **`expected_usd`** — the dollar amount the user wants to keep stable. Changes on trades (buy/sell BTC) and when a spend overflows into the stable position.
- **`backing_sats`** — the BTC (in satoshis) backing the stable position. Set at trade time as `expected_usd / price * 1e8`, then moved only by settled stability payments and overflowing spends.
- **`native_sats`** — the user's free-floating BTC that isn't part of the stable position: `native_sats = user_channel_sats - backing_sats`.

Constants live in `src/constants.rs`; the iOS and Android apps mirror them (`StabilizationPolicy` on iOS).

## The Settlement Cycle

### 1. A trade establishes the position

User sells $50 of BTC exposure at $70,000/BTC:
- `expected_usd = 50.00`
- `backing_sats = 50 / 70000 * 1e8 = 71,429 sats`
- `native_sats = total_user_sats - backing_sats`

Trades carry a 1% fee (`STABLE_CHANNEL_TRADE_FEE_RATE`), are capped at 99% of the user's spendable balance (`MAX_STABLE_ALLOCATION_PERCENT`, see `docs/99-percent-limit.md`), and are refused if the quoted price is more than 0.5% from the LSP's price (`MAX_TRADE_QUOTE_DEVIATION_PERCENT`). The LSP answers each trade with a signed result, and retries delivery for up to 14 days.

### 2. BTC price moves

`backing_sats` doesn't change — it's a fixed amount of BTC in the channel. But its dollar value drifts:
- `stable_usd_value = backing_sats * current_price / 1e8`

If price rose to $71,000: `71,429 * 71000 / 1e8 = $50.71` — user has $0.71 too much.
If price fell to $69,000: `71,429 * 69000 / 1e8 = $49.29` — user has $0.71 too little.

Prices come from multiple feeds, refreshed every 15 seconds, and require agreement across feeds before they are used.

### 3. Stability check runs (every 60 seconds)

Both the LSP and the user's wallet independently check for drift:

```
drift   = stable_usd_value - expected_usd
percent = abs(drift / expected_usd) * 100
```

If `percent < 0.1%` **or** `abs(drift) < $0.25` → **STABLE**, do nothing. A payment needs both thresholds crossed.

Otherwise:
- Price went **up** → user pays LSP the excess (user is above par)
- Price went **down** → LSP pays user the shortfall (user is below par)

Each side only ever pays; neither can pull. The side that is owed waits (**CHECK_ONLY**).

### 4. Gates before a stability payment is sent

A payment is skipped (and retried on a later tick) when any of these hold:

- **Cooldown** — less than 120 seconds since the last stability payment on the channel.
- **Stale chain tip** — the Lightning wallet hasn't completed a chain sync in the last 120 seconds (`STABILITY_MAX_LIGHTNING_SYNC_AGE_SECS`). Paying on a stale tip understates HTLC expiry, which LDK later force-closes on.
- **Risk level** above `MAX_RISK_LEVEL`.
- **Unreconciled state** — backing is above the live channel balance (a spend or HTLC still in flight), or, on the LSP, a top-up to this channel is already on its way.
- **In-flight HTLC (LSP)** — the user's balance is more than 1% above `backing + native`, which usually means an incoming HTLC hasn't settled.

### 5. The stability payment

The paying side sends a keysend to its channel counterparty — an internal rebalancing payment, not a payment to an external destination. Amounts are whole sats.

Every stability payment carries a **signed record** (`STABILITY_PAYMENT_V1`, custom TLV `13377333`): a JSON payload with a random `settlement_id`, the channel id, amount, direction, `expected_usd`, and a creation/expiry time (valid up to 14 days, ±60 s clock skew), signed with the sender's node key. The receiver verifies the signature against the channel counterparty, the channel and amount binding, the direction and freshness, and refuses a replayed `settlement_id`. A payment that fails validation is treated as an ordinary Lightning receipt (it stays native).

If the counterparty is offline, the LSP sends a push notification to wake the wallet instead. On iOS, the notification service extension can complete the settlement in the background.

### 6. Booking the payment

`backing_sats` is debited or credited only once the payment has actually settled, never just because the send was accepted:

- **Mobile wallet (user → LSP):** a pending-send marker is saved before the keysend; backing is reduced by the paid sats only on `PaymentSuccessful`. A failed payment leaves the books unchanged.
- **Desktop wallet (user → LSP):** backing is reset to equilibrium when LDK accepts the send, with the previous value saved in a pending record; a `PaymentFailed` rolls it back.
- **LSP (LSP → user top-up):** the top-up is recorded as in flight *before* it is sent; its sats are added to backing only when the node reports the payment claimed. While one is in flight, no second top-up is sent to that channel.
- **Receiving side:** a verified incoming payment moves backing only toward equilibrium at the receiver's own price. Any overpayment stays native, and an incoming payment never pushes backing above equilibrium or above the live balance. This lets the two peers use independent price feeds without having to agree on exact values.

## Who Pays Who

| Condition | User action | LSP action |
|-----------|------------|------------|
| Price went up (user above par) | **PAY** — sends excess to LSP | CHECK_ONLY — waits |
| Price went down (user below par) | CHECK_ONLY — waits | **PAY** — sends shortfall to user |
| Within threshold | STABLE | STABLE |
| Counterparty offline | — | Push notification to wake the wallet |

## Keeping Both Sides in Sync

The LSP publishes its view of the stable position with a signed `SYNC_V1` message: a 1-msat keysend carrying the new `expected_usd` and `backing_sats` in custom TLV `13377331`. The message is versioned and its delivery is tracked; failed deliveries are retried from the latest committed books.

SYNCs are sent after a forwarded spend overflows into the stable position, after the balance backstop deducts a missed spend (below), and on startup for channels whose state needs republishing.

## Regular/External Payments (Non-Stability)

### Lightning payments

When the user sends a Lightning payment to an external destination:
- The payment is routed through the LSP to the recipient. The routing fee counts as part of the spend.
- If covered by `native_sats` → native decreases, stable position unchanged
- If it overflows into backing → `expected_usd` is reduced proportionally, `backing_sats` recalculated, cooldown set
- The LSP's forwarded-payment handler detects the overflow and sends a `SYNC_V1` message to update the user's `expected_usd`
- When a payment settles or a splice locks, the charge goes by the live balance at that moment, which leaves out any other payment of the user's still pending. If a pending payment could have made the cut smaller, or the node's figures are missing or do not add up, the cut still stands at once and waits for an operator's review, who can give it back
- **Balance backstop:** if the LSP sees the user's live balance below backing without a matching forward event (e.g. a missed `PaymentForwarded`), it waits a tick to rule out unresolved payments, then deducts the shortfall and sends a SYNC. While a splice-in of the LSP's own waits to lock, LDK already holds back the larger channel's 1% reserve from the user; the LSP does not count that as a shortfall. The wallet does, and may lower its own target by it, so the LSP sends the target again once the splice has locked. A cut made while a splice-out waits to lock is confirmed by itself once the splice-out has locked, if it took the sats; an operator reviews any other cut

When the user receives a Lightning payment from an external sender:
- The payment is routed through the LSP to the user
- `native_sats` increases, `backing_sats` unchanged
- The user can then manually trade native BTC into a stable USD position using the balance bar slider (a "Sell BTC" trade that increases `expected_usd` and moves sats from native to backing)
- If the user has no channel yet, the LSP opens a JIT channel via LSPS2

### On-chain payments

**Receiving on-chain (deposit):**
- Funds arrive at the user's on-chain wallet (a separate wallet from the Lightning channel)
- On-chain balance shows in the app's on-chain section
- Funds must be confirmed before they are spendable
- To use on-chain funds for Lightning payments or trading, the user must **splice in** — this moves the on-chain sats into the Lightning channel via a splice transaction
- The app shows a "Move to Lightning" action when the channel exists and on-chain funds are confirmed
- During the splice, the app shows the Move as pending, with a link to the transaction on mempool.space. A Move completes only when the new channel funding is confirmed usable, not just when a transaction confirms.

**Sending on-chain:**
- If the user has an active Lightning channel: the send is executed as a **splice out** — sats are removed from the Lightning channel and sent to the destination Bitcoin address in a single on-chain transaction
- If no channel exists: the send is a standard on-chain transaction from the on-chain wallet. This covers the situation where the user wants to completely off-board from the wallet — close the channel (funds return on-chain), then send all on-chain funds to an external address.
- Splice-out reduces the channel capacity; if the amount exceeds `native_sats`, it overflows into the stable position and `expected_usd` is reduced accordingly

## Safety Mechanisms

- **120-second cooldown** after any stability payment or forwarded-payment reconciliation — prevents rapid-fire payments from price micro-ticks
- **Threshold** (0.1% **and** $0.25 to pay) — filters out noise
- **Chain-freshness gate** — no stability payment on a Lightning wallet whose last chain sync is more than 120 seconds old
- **Signed settlements** — only a valid, fresh, counterparty-signed, non-replayed record moves backing; anything else stays native
- **Book on settlement** — backing reflects a stability payment only once it has settled (or, on desktop, is rolled back if it fails), and the LSP never has two top-ups in flight on one channel
- **Equilibrium floor** — a stability payment can settle drift but never move backing past equilibrium at the receiver's price, or above the live balance

## Future: Multiple Positions

The current model supports one stable position per channel (USD). Extending to N assets (EUR, gold, S&P 500) requires minimal structural change:

```
Channel:
  positions: Vec<Position>    // replaces single expected_usd + backing_sats
  native_sats: u64            // = total_user_sats - sum(positions.backing_sats)

Position:
  asset: String               // "USD", "EUR", "XAU"
  expected_amount: f64         // target value in asset units
  backing_sats: u64            // BTC backing this position
```

The stability check becomes a loop over positions. Each position is independent — its own price feed, its own drift calculation, its own payment:

```rust
for pos in &mut channel.positions {
    let price = get_price(pos.asset);  // BTC/EUR, BTC/XAU, etc.
    let value = pos.backing_sats as f64 / 1e8 * price;
    let drift = value - pos.expected_amount;
    if abs(drift) > threshold {
        send_payment(drift_in_sats);
    }
}
```

Trades move sats between native and a specific position (`buy_usd`, `sell_eur`), or between positions (`swap USD → EUR`). The settlement logic per position is identical to today's single-asset flow — the only new complexity is price feed management and ensuring `native_sats = total - sum(all backings)` stays consistent.

## Vision: A Global Derivatives Settlement Marketplace

Through this mechanism — continuous, bilateral, self-custodial settlement over Lightning — we can create a global derivatives settlement marketplace built entirely on Bitcoin.

The stability check is, at its core, a perpetual swap settled in real-time. The sats flowing between counterparties are economically equivalent to funding rate payments on perpetual futures contracts: the long side (Stable Provider) and the short side (Stable Receiver) continuously exchange value based on price movement, with no expiry and no centralized exchange.

Adding periodic funding rates — a small fee paid by one side to the other based on demand imbalance — would complete the analogy to perpetual futures. If more users want stability (short BTC exposure) than want leverage (long BTC exposure), the stability seekers pay a funding rate to attract providers. If demand flips, providers pay seekers. This rate could be set by the market, adjusted per-channel, or governed by a simple algorithm based on aggregate demand across the LSP's channel portfolio.

The result: peer-to-peer perpetual swaps on any asset with a price feed, settled continuously over Lightning, with no token, no exchange, no custody, and no counterparty beyond your direct channel partner. Every Lightning channel becomes a potential derivatives contract. Every LSP becomes a decentralized clearing house.
