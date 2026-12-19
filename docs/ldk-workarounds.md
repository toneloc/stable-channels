# LDK Node and LDK Server workarounds in Stable Channels

Things the Stable Channels apps and LSP do because of how LDK Node or LDK Server behave, or because they lack something we need. Each entry says what LDK does, what we do about it, and where the code lives.

As of `codex/ldk-updates` at `16be3b62` (PR #644): LDK Node `0.8.0-rc.1`, LDK (`lightning`) `0.3.0-rc5`, LDK Server `e5a53967` (tracks LDK Server PR #338).

Paths are relative to the repo root. "Mobile" means both the iOS and Android apps.

---


## Worth raising upstream

These would remove a workaround above if LDK supported them directly:

- LDK Node broadcasting a holder force close even when the peer is in `trusted_peers_no_reserve` (5)
- An operation or request ID on splice events (10, 13)
- `SpliceNegotiated`, or a separate event, for splices only the counterparty funded (13, 34)
- A way to tell a failed fee bump from a failed splice in the event itself; the new `parameters` field helps partly (12)
- A `modified_since` filter on payment listing, in both LDK Node and LDK Server (16, 31)
- Replay of missed events on LDK Server's event stream (31)
- Validating a mnemonic without aborting the process (27)
- Published Swift and Android packages for release candidates (1)


## LDK Node

### Packaging and versions

1. **We ship our own build of the mobile bindings.** Upstream LDK Node publishes no Swift package or Android AAR that matches the version we pin. `toneloc/ldk-node` tag `v0.8.0-rc.1-sc.1` builds upstream `6cd76136` (exactly `v0.8.0-rc.1`) and adds only the generated Swift/Kotlin bindings, the native libraries and their packaging. Android pulls the AAR from that fork's GitHub release through an Ivy repository. iOS pulls the XCFramework through SwiftPM.
   - `android/app/build.gradle.kts`, `android/settings.gradle.kts`, `ios/StableChannels/Package.swift`, `ios/StableChannels/project.yml`, `docs/ldk-node-upgrade.md`
   - The previous fork (`0.7.5`) also carried splice and close fixes. The 0.8 build carries no runtime changes.

2. **The emergency force-close helper has to match LDK exactly.** `mobile/force-close` reads LDK Node's stored channel monitors, so it must be built against the same `lightning` crate the mobile release uses. `check-ldk.py` compares version, registry source and checksum from the release's `Cargo.lock` before every build, including iOS framework-cache hits.
   - `mobile/force-close/Cargo.toml`, `mobile/force-close/check-ldk.py`, `build-ios.sh`, `build-android.sh`

3. **Zero-fee commitment channels are turned off** (`enable_zero_fee_commitments: false`) on every node, so channels keep the anchor format the force-close helper and the manual recovery script can sweep.
   - `src/user.rs` (`wallet_node_config`), `android/.../services/LdkNodeConfig.kt`, iOS `NodeService.swift` and `NodeStarter.swift`

4. **A rustls crypto provider is installed at startup.** LDK Node and our HTTP stack pull in different rustls providers, so the desktop wallet picks one before any TLS use. The LSP and GUI do the same.
   - `src/main.rs`, `server/stable-channels-lsp/src/main.rs`, `server/lsp-server-gui/src/main.rs`

### Closing channels and getting funds back

5. **We broadcast our own force close.** LDK Node does not broadcast the close of an anchor channel with a peer in `trusted_peers_no_reserve`, and we list the LSP there, so a force close would wait for the LSP. The apps build the close and an anchor fee bump from LDK's stored data (`mobile/force-close`) and broadcast both to the public explorers, retrying until a close confirms (#456).
   - `mobile/force-close/src/lib.rs`, `android/.../services/OwnForceClose.kt`, iOS equivalent in `AppState.swift`
   - The helper reads monitors together with their pending updates while the node is stopped, so the commitment it broadcasts is never a revoked one.

6. **The emergency close forces a close whenever a normal one can't happen.** LDK refuses a normal close while one is already under way, including after a restart or when the LSP started it. In that case, and when the LSP is offline, the app force closes (#363).
   - `android/.../services/EmergencyClose.kt`, `AppState.emergencyCloseChannel`

7. **We sweep our side of a close that LDK no longer tracks.** If the app lost its channel data and the LSP force closed, LDK has no record of the channel. The app finds the close from a funding txid it saved earlier, matches the outputs against our keys and sweeps them, as the manual recovery script would (#364, #347, #348). A wallet restored on a new device has no saved funding txid, so it can't do this yet.
   - `android/.../services/ToRemoteRecovery.kt`, `ToRemoteSweep.kt`, `ToRemoteKeys.kt`, iOS equivalent

8. **Closed-channel funds are counted by hand.** After a force close, funds sit timelocked on chain, then LDK sweeps them. The Home card works out what is in LDK's lightning balance and what sits in sweeps LDK has not broadcast yet, so nothing shows twice or goes missing (#358).
   - `android/.../services/ClosedChannelFunds.kt`, `ios/.../Domain/ClosedChannelFunds.swift`

9. **The LSP is asked to keep no reserve, and only on anchor channels.** LDK allows a zero-reserve open only on anchor channels. A refused open is left to end as a closed channel rather than retried as a non-anchor one, which our recovery and own force close can't handle (#283).
   - `android/.../services/NodeService.kt` (`openChannelWithAllFunds`)

### Splices

10. **Splice events carry no operation ID, so we record our own.** Each Move or withdrawal is stored with its channel, its base funding outpoint and every funding candidate negotiated for it (RBF included) before LDK is called. Later events are matched to that exact operation, never to whichever history row is newest.
    - Desktop: `desktop_splice_operations` and `desktop_splice_funding` in `src/db.rs`. Mobile: `splice_operations` and `splice_events` (`SpliceEventRecorder.kt`, `SpliceEventRecorder.swift`).

11. **A splice is complete only when LDK says the new funding locked.** Confirmation counts and a drop in the wallet balance don't prove both peers locked the new funding. Completion waits for `ChannelReady` on the exact new outpoint, or for the live channel to show it. Generic confirmation updates can't mark a splice complete. Users see "Waiting for channel lock".
    - `src/db.rs` (`complete_desktop_splice`, `update_payment_confirmations`), `src/user.rs`, `SpliceCompletionGuard.kt`, `SpliceRepository.canCompleteConfirmedSplice`

12. **`SpliceNegotiationFailed` doesn't mean the splice failed.** In LDK Node 0.8 it also reports a failed fee bump, while the original splice can still confirm. A negotiated operation stays pending; only an explicit channel close ends it.
    - `src/user.rs`, `AppState.kt`, `AppState.swift`

13. **We don't attribute a splice the LSP made alone.** LDK 0.3 emits `SpliceNegotiated` only when this node contributed, so an LSP-only splice arrives as a bare `ChannelReady`. A ready event can only select funding already negotiated for an operation; it can never claim a Move still waiting for its transaction.
    - `SpliceEventRecorder.kt`, `SpliceEventRecorder.swift` (`69d093ea`)
    - Known gap: the apps' `lsp_splices` bookkeeping is recorded only from `SpliceNegotiated`, so it no longer fires on 0.8 (PR #644 review, low priority).

14. **A splice LDK never negotiates stops blocking the channel after 10 minutes (desktop).** We record the operation before calling LDK, so a crash in between, or a queued request LDK 0.3 didn't persist, would otherwise hold the channel's splices until it closed. The hold is released after 10 minutes, as the mobile apps do for a Move without a txid. Only a request LDK accepted can still be given a late negotiation. LDK itself refuses a second request while one is pending, so releasing the hold can't cause a double splice.
    - `src/db.rs` (`expire_unnegotiated_desktop_splices`, `mark_desktop_splice_submitted`)

15. **Closes acknowledged by the old background service are recovered on Android.** Earlier push handlers could acknowledge `ChannelClosed` without saving it. The app rebuilds closure evidence for a pending Move from the channel's close balances, close payments, or a confirmed cooperative close spending the base output.
    - `AppState.kt` (`recoverSpliceClosureAfterUpgrade`), `SpliceBroadcastChecker.confirmedFundingClose`

### Payments and history

16. **Payment history is read to the end or not at all.** In 0.8, `list_payments` is paged and fallible, and a short or empty page can still have more after it. All three clients follow every page, fail on a repeated token or a page limit, and treat any error as "unknown". Recovery, balance repair and duplicate-send checks then wait rather than conclude a payment never happened.
    - `src/payment_history.rs`, `android/.../services/PaymentHistory.kt`, `ios/.../LdkPaymentHistory.swift`
    - Cost: every read is a full scan of storage (50 per page, listings not cached). Not yet timed on a long-history wallet.

17. **Deposits are inserted oldest first.** LDK 0.8 lists payments newest first, so the desktop reverses new deposits before inserting them, keeping the newest on top of History. Explorer links take the newest-created inbound deposit, not the last updated.
    - `src/user.rs`, `src/payment_history.rs` (`latest_inbound_onchain_txid`)

18. **The books repair waits while an outbound HTLC is in flight.** LDK temporarily removes an in-flight HTLC from `outbound_capacity_msat`. Treating that drop as a settled spend would permanently lower the stable claim if the payment later fails. The repair waits for no pending outbound Lightning payment, and waits when history can't be read.
    - `src/stable.rs` (`repair_overbacked_allocation_if_safe`), iOS `StabilityStatusAdapters.swift`, Android `AppState.kt`

19. **The JIT fee cap moved from each invoice to the node.** 0.8 removed the per-invoice max-fee argument. Every node now sets `lsps2_max_total_lsp_fee_limit_msat = 20,000,000` (20,000 sats). That is stricter than the old desktop rule for large invoices, and new for mobile, which had no cap.
    - `src/constants.rs`, `wallet_node_config`, `LdkNodeConfig.kt`, iOS `SharedNodeSyncConstants.swift`

20. **Bitcoin URIs with required parameters are rejected (desktop).** We dispatch to LDK's explicit BOLT11, BOLT12 and on-chain methods rather than its unified URI handler. The desktop therefore rejects `req-` parameters itself, percent-encoded names included, so a request for a payment method we don't support can't become a plain address send.
    - `src/user.rs` (`validate_bitcoin_uri_requirements`)

21. **BOLT12 offers on unknown networks are rejected.** LDK leaves unknown chain hashes out of `Offer.networks()`. An empty list must not be read as an implicit-mainnet offer, so both apps reject it.
    - `LdkLightningInvoiceDecoder.kt`, iOS `SendDestination.swift`

### Events and persistence

22. **Events are acknowledged only once their effect is saved.** LDK hands back the same front event until it is acknowledged, including after a restart. Handlers acknowledge after the database write. On a storage error they keep the event and end the pass, so one failure can't spin the loop.
    - `src/user.rs` (`process_events`), `AppState.kt`, `AppState.swift`, the iOS notification extension handlers

23. **An event no retry can match is acknowledged anyway (desktop).** Kept forever, it would block every later payment and channel event. Examples are a `SpliceNegotiated` that LDK reports after `ChannelClosed` when a channel closed with our signatures ready, or one for a pre-upgrade row with no txid. It is audited as `SPLICE_NEGOTIATED_UNMATCHED` instead, naming any legacy rows that still need reconciling.
    - `src/user.rs`

24. **The desktop waits 2 seconds after a stability payment.** This gives LDK's background processor time to persist the ChannelManager. Otherwise a crash could find the ChannelMonitor ahead of the ChannelManager and force close the channel.
    - `src/user.rs` (stability loop)

### Mobile process model

25. **Only one process runs the node at a time (iOS).** The app and the notification extension share one LDK data directory. Two live nodes can regress channel state by a commitment and force close the channel, so a kernel `flock` (`NodeDirLock`) guards the directory.
    - `ios/StableChannels/NotificationService/NotificationService.swift`, `NodeService.swift`

26. **Gossip is moved out of LDK's database (iOS).** The network graph and RGS metrics (about 8.7 MB) are moved from `ldk_node_data.sqlite` into files, so the notification extension can start a node within its memory limit.
    - `ios/StableChannels/NotificationService/Services/LdkDbMaintenance.swift`

27. **Recovery phrases are validated before LDK sees them.** LDK Node aborts the app on a phrase it rejects, so iOS checks BIP39 validity first and fails with an error screen instead. All clients now parse phrases with `Mnemonic.fromStr` / `Mnemonic.generate` (24 words) since 0.8 changed those APIs.
    - `ios/.../App/AppState.swift` (`restoreWalletFromMnemonic`), `NodeService.swift`, `NodeService.kt`, `src/user.rs`

28. **testnet4 is refused on iOS.** LDK 0.8 added `Network.testnet4`; the iOS wallet refuses to start on it rather than handle it half way.
    - `ios/.../Services/NodeService.swift`, `SendDestination.swift`

---

## LDK Server

29. **LDK Server stays vanilla; our daemon sits in front of it.** All Stable Channels logic lives in `stable-channels-lsp`, which proxies node calls to LDK Server over gRPC and serves price, stable-channel records and the audit log itself. We pin `ldk-server-client` by git revision, currently a commit from the unmerged PR #338, so the server, client and protobuf types have to move together.
    - `server/README.md`, `server/stable-channels-lsp/Cargo.toml`, `umbrel/docker/Dockerfile.ldk-server`

30. **Logins reuse LDK Server's macaroons.** LDK Server has no user accounts for a GUI, so a GUI login is an LDK Server token. The daemon asks LDK Server who a token is, issues its own signed session, and reads LDK Server's config file to find the TLS cert and admin macaroon. Workarounds inside this:
    - LDK Server requires unique token names, so GUI tokens are named by creation time.
    - Its name rules are checked before calling it.
    - It stores token ids lowercase, so we compare in lowercase.
    - An outage is never treated as a revoked token.
    - The daemon reads the macaroon only at startup, so it must restart after LDK Server replaces it.
    - Files: `server/stable-channels-lsp/src/access/*`, `config.rs`, `umbrel/README.md`

31. **Missed events are rebuilt after a reconnect.** The `SubscribeEvents` stream doesn't replay events missed while disconnected. The daemon saves each event to its own durable inbox before handling it, and after every reconnect rebuilds missed forwards from LDK Server's history. History has no "modified since" query, so the scan is bounded and hitting the bound is recorded as a ledger gap.
    - `event_inbox.rs`, `event_loop.rs`, `backfill.rs`

32. **Forward tracking must be set to "detailed".** LDK Server defaults to `forwarded_payment_tracking_mode = "stats"`, which keeps only totals; our reconstruction needs `"detailed"`, which keeps about two hours of individual forwards. Older images reject the key, so the rebuilt Umbrel image's entrypoint adds it only when absent, edits the TOML atomically, and refuses to start LDK on a layout it can't safely edit.
    - `umbrel/docker/ldk-server-entrypoint.py`, `umbrel/README.md`, `server/README.md`

33. **Some fields from LDK Server need special handling.**
    - Payment history carries no reliable channel association, so reconciled rows are keyed by payment.
    - Swept outputs don't always carry their outpoint, so they are identified by spending txid, or by channel, amount and an occurrence number.
    - Servers older than `a56d5a9` send `0` or no stage for some fields, which we treat as absent.
    - Files: `backfill.rs`, `channel_audit.rs`, `observability.rs`

34. **Queued splices are found by transaction ID.** Since PR #338, splice payment IDs are opaque. To tell whether the LSP's wallet funded a splice, the job pages through `ListPayments` for that exact transaction, saving its place between passes, capped at 100 pages a pass and 256 scans. A missing record is "unknown", never "not ours", so a splice-in is never sent twice.
    - `server/stable-channels-lsp/src/queued_splice.rs` (`wallet_funded`)
    - Known gap: when the user's own splice lands, LDK Node 0.8 never writes the payment record the job waits for, so a refused retry stalls until an operator releases it (PR #644 review, medium).

35. **The phone is woken before the LSP splices.** A splice needs the phone's node online. Before calling LDK Server, the queued-splice job sends the phone a push so the app can start its node, waits for the channel to be usable, and coordinates with stability wakes so they don't compete for the push.
    - `queued_splice.rs`, `server/stable-channels-lsp/src/push/`

---
