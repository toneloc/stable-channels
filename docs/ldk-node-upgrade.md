# LDK Node 0.8 migration

The Rust wallet and LSP share `ldk-node = =0.8.0-rc.1`. The mobile apps use the
`toneloc/ldk-node` release `0.8.0-rc.1-sc.1`, built from upstream commit
`6cd76136b2ac6b371bc7574f161802653f272c73`. The fork carries generated Swift/Kotlin
bindings and native packaging; it does not follow upstream's 0.9 development branch.

## Payment and liquidity behavior

- Payment scans follow every page, including empty pages with a continuation token.
  Read errors and incomplete scans keep recovery/accounting operations blocked; they
  do not establish that a payment was never sent. Payment lookups and message signing
  also propagate failures before authorizing a new send.
- Payments are returned newest-created first. Deposit explorer links use that order.
- The configured LSP remains trusted for zero-confirmation channels and splices in
  the app and background/notification service. Zero-fee commitment channels remain
  disabled, preserving the channel format supported by the emergency recovery helper.
- A confirmed splice transaction or wallet balance drop does not by itself prove that
  the replacement channel funding is usable. Completion waits for the exact new funding
  outpoint or a recorded `ChannelReady` event. Explicit channel-closure evidence permits
  closed-channel recovery; an unavailable node or empty snapshot does not.
- LDK now configures JIT fees at the node level. All apps explicitly limit total LSP
  fees to **20,000 sats** (20,000,000 msat). This is stricter than previously uncapped
  mobile requests and than some large desktop invoices. A payment requiring a fee above
  this ceiling is rejected; deleting a removed per-invoice argument must not silently remove
  the protection. LDK additionally rejects an opening fee that consumes the payment.
- Desktop Bitcoin URI handling rejects unsupported required parameters, including
  percent-encoded parameter names, before extracting an address. Mobile URI validation
  retains its existing rejection. Payment dispatch still uses the explicit BOLT11,
  BOLT12, and on-chain methods rather than upstream's unified URI dispatcher.

## Native artifacts and recovery

Both mobile binaries and the force-close helper resolve registry `lightning = 0.3.0-rc5`.
The mobile release commits its build lockfile. `mobile/force-close/check-ldk.py` compares
that resolved package's version, registry source and checksum with the helper before
building, including on iOS framework-cache hits. The check supports prerelease tags
and obtains the repository from the app configuration.

Run `mobile/force-close/build-ios.sh` or `mobile/force-close/build-android.sh` to regenerate
the helper after changing its source or dependencies. `--check-ldk` validates the
dependency pairing without building. For a release being prepared locally, use
`python3 mobile/force-close/check-ldk.py <ios|android> --node-lock <release Cargo.lock>`.
The build scripts also accept `LDK_NODE_RELEASE_LOCKFILE` for this prepublication check
and `CARGO_TARGET_DIR` for isolated build outputs. CI uses the published lockfile.

The existing fork and this release use SQLite schema version 3. That does not establish
channel-monitor compatibility or make downgrades safe. Recovery words do not contain
live channel state. Test upgrades with stopped regtest nodes and preserved state;
never restore an old live-channel snapshot as a rollback procedure.

On Android, finish pending Moves before upgrading from 0.7.5 when possible. An older
payment may have a splice txid but no saved operation. An exact ready receipt can
settle it. Without that evidence the app keeps the Move pending for reconciliation.

An LSP-only splice can deliver just `ChannelReady` to the mobile wallet. The ready
receipt records the funding outpoint, but the separate LSP splice history currently
expects a negotiation first. Exercise this case on a real channel when validating
the mobile history display.

Desktop splice bookkeeping now records the exact operation and its negotiated funding
candidates. Existing rows with a known transaction ID still complete by that exact ID.
A negotiation that matches no recorded operation is audited as `SPLICE_NEGOTIATED_UNMATCHED`
and acknowledged: it is never attached to whichever row happens to be newest, and it is never
retained either, because LDK redelivers an unacknowledged event ahead of every later payment
and channel event, across restarts. This covers a legacy row with no transaction ID, whose
history entry stays pending for manual reconciliation, and the negotiation LDK reports after
`ChannelClosed` when a channel closes with our funding signatures ready. Finish in-flight
legacy moves before rollout; a balance drop alone cannot identify their funding.

An operation is recorded before LDK is asked for the splice. One that negotiates no funding
transaction within 10 minutes stops holding the channel's splices (`SPLICE_OPERATION_EXPIRED`),
as the mobile apps release a Move without a txid. Releasing the hold submits nothing: LDK
refuses a second request while it still holds one that is queued, being negotiated or
negotiated, and a refused retry ends only the retry. Expiry is not abandonment either: an
operation marked as submitted can still claim a later negotiation after expiry.
If the process exits between LDK accepting the call and the app saving that marker,
the expired operation can require manual reconciliation. A definitive negotiation
failure or channel closure ends the operation.

## Release validation

Run Rust workspace, Android, and iOS tests and builds. Regression coverage must include
payment histories beyond the first 50 records, empty intermediate pages, errors after
a successful first page, restart reconciliation, and failures of direct payment lookups.
Exercise foreground/background handoff and notification-extension-first startup.

Upgrade the LSP daemon together with its pinned LDK Server revision. Before rollout,
exercise an existing 0.7.5 wallet with an in-flight JIT payment and verify the final
payment status after the upgrade.

Run the force-close regtests against monitors written by the upgraded node, including
pending monitor updates and a close after a block has been processed. Also exercise
existing-channel startup, seed restoration, JIT receipt within/above the cap, channel
opening, splice-in/out, RBF and wallet-balance accounting before production rollout.
