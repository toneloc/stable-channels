import Foundation

/// Finds and moves to the wallet our side of a channel the LSP force-closed after the app lost its
/// channel data (#364, #348), which LDK no longer tracks. It does in the app what the force close
/// recovery script does by hand. It finds the close from a funding txid saved before the loss: what
/// spent the funding output is the close, and its outputs are matched against our keys (a few
/// requests). A restore on a new device has no saved funding txid; getting it from the LSP is a
/// follow-up. Scanning the scripts of all 1000 keys instead would take 1000 requests, more than the
/// public explorers allow an hour.
///
/// The search repeats on a growing delay, then once a day after two weeks, until the LSP's close
/// shows up. A found output is swept once its close confirms. It is counted on the Home card until
/// the sweep is broadcast, as the wallet counts it from its next sync, and tracked until the sweep
/// confirms, so a sweep that drops out is broadcast again.
actor ToRemoteRecovery {
    struct Output: Codable, Equatable {
        let txid: String
        let vout: UInt32
        let valueSats: UInt64
        let keyIndex: Int
        /// Its sweep is broadcast, so the wallet counts it from its next sync. Optional so an output
        /// saved without it still decodes.
        var swept: Bool?
        /// The funding txid whose search found it; nil when saved by an older build.
        var fundingTxid: String?
        /// The funding output its close spends; nil when saved by an older build.
        var fundingVout: UInt32?
        /// Its close was seen confirmed, so a later reply naming another spender of the funding output (a reorg, or
        /// explorers that disagree) doesn't drop it.
        var closeConfirmed: Bool?

        var outpoint: String { "\(txid):\(vout)" }
    }

    struct State: Codable, Equatable {
        var fundingTxid: String?
        /// Nil when not saved: the channel then counts as closed once every P2WSH output of the
        /// funding tx is.
        var fundingVout: UInt32?
        /// After this time a one-time check ends, and a repeating search looks once a day.
        var until: TimeInterval = 0
        /// A one-time check, for a close that already happened. Optional so a state saved without it
        /// still decodes.
        var oneTime: Bool?
        var attempts = 0
        var nextAt: TimeInterval = 0
        /// Bumped by `start`, so a search that began earlier doesn't undo it.
        var generation = 0
        var found: [Output] = []
        /// Kept across attempts so a failing sweep doesn't use up wallet addresses.
        var destination: String?
        /// The last funding txid fully checked, so it is not looked up again.
        var checkedFundingTxid: String?
        /// Outputs dropped as dust, as txid:vout, so a search doesn't find them again. Optional so a state saved
        /// without it still decodes.
        var dust: Set<String>?

        var active: Bool { fundingTxid != nil || !found.isEmpty }
    }

    /// After this long, a repeating search looks once a day until the LSP's close shows up.
    static let searchSeconds: TimeInterval = 14 * 24 * 60 * 60
    static let settleIntervalSeconds: TimeInterval = 60
    /// The longest delay between searches.
    static let maxBackoffSeconds: TimeInterval = 24 * 60 * 60
    private static let stateKey = "to_remote_recovery"

    /// 1 minute, as the LSP closes within seconds of a reconnect, then 10 minutes doubling up to a
    /// day for an LSP that is slow or offline.
    static func backoffSeconds(_ attempts: Int) -> TimeInterval {
        attempts <= 1 ? 60 : min(maxBackoffSeconds, 10 * 60 * pow(2, Double(min(attempts - 2, 10))))
    }

    private let session: URLSession
    private let chainURLs: [String]
    private let defaults: UserDefaults
    private let now: @Sendable () -> TimeInterval
    private let log: @Sendable (String, [String: Any]) -> Void

    private(set) var state: State
    private var running = false
    private var lastSettleAt: TimeInterval = 0
    private var cachedKeys: (seed: Data, keys: ToRemoteKeys)?

    init(
        session: URLSession = .shared,
        chainURLs: [String],
        defaults: UserDefaults = .standard,
        now: @escaping @Sendable () -> TimeInterval = { Date().timeIntervalSince1970 },
        log: @escaping @Sendable (String, [String: Any]) -> Void = { AuditService.log($0, data: $1) },
        precomputedKeys: (seed: Data, keys: ToRemoteKeys)? = nil
    ) {
        self.session = session
        self.chainURLs = chainURLs
        self.defaults = defaults
        self.now = now
        self.log = log
        self.cachedKeys = precomputedKeys
        state = defaults.data(forKey: Self.stateKey)
            .flatMap { try? JSONCoding.decode(State.self, from: $0) } ?? State()
        state = Self.cleaned(state)
    }

    /// Values an older build saved from a hostile explorer would overflow the sums elsewhere; found outputs never
    /// total more than the supply. When none are left, the last funding txid checked is searched again, as the app
    /// no longer has it.
    static func cleaned(_ saved: State) -> State {
        var state = saved
        state.found.removeAll { !OnchainAmount.isPossibleOutput(sats: $0.valueSats) }
        if OnchainAmount.total(ofOutputSats: state.found.map(\.valueSats)) == nil { state.found = [] }
        if !saved.found.isEmpty, state.found.isEmpty {
            state.fundingTxid = state.fundingTxid ?? state.checkedFundingTxid
            state.checkedFundingTxid = nil
            state.attempts = 0
            state.nextAt = 0
        }
        return state
    }

    /// Sats found on chain and not swept yet: the wallet counts a sweep from its next sync.
    var pendingSats: UInt64 { state.found.filter { $0.swept != true }.reduce(0) { $0 + $1.valueSats } }

    /// Whether a funding txid that LDK no longer knows still needs looking up.
    func needsCheck(_ fundingTxid: String) -> Bool {
        state.found.isEmpty && fundingTxid != state.fundingTxid && fundingTxid != state.checkedFundingTxid
    }

    /// Called on each balance refresh. A saved funding txid with no channel left in LDK means the
    /// channel data was lost (#348), so that funding txid gets looked up. Returns whether recovery
    /// may run now: never while LDK handles a close itself, so the two never race.
    func onRefresh(
        savedFundingTxid: String?,
        savedFundingVout: UInt32? = nil,
        ldkHasChannels: Bool,
        ldkHandlesClose: Bool
    ) -> Bool {
        if ldkHandlesClose { return false }
        if let savedFundingTxid, !ldkHasChannels, needsCheck(savedFundingTxid) {
            start(fundingTxid: savedFundingTxid, fundingVout: savedFundingVout)
        }
        return state.active
    }

    /// Starts looking for the close of the channel funded by `fundingTxid`, which LDK doesn't track.
    /// With `repeats` false it looks once, for a close that already happened.
    func start(fundingTxid: String, fundingVout: UInt32?, repeats: Bool = true) {
        let until = repeats ? now() + Self.searchSeconds : now()
        update {
            $0.fundingTxid = fundingTxid
            $0.fundingVout = fundingVout
            $0.until = max($0.until, until)
            $0.oneTime = !repeats
            $0.attempts = 0
            $0.nextAt = 0
            $0.generation += 1
            // Once nothing is left to sweep, an earlier recovery's address is not reused.
            if $0.found.isEmpty { $0.destination = nil }
        }
        log("TO_REMOTE_RECOVERY_START", ["funding_txid": fundingTxid, "repeats": repeats])
    }

    /// After a restore from seed: starts over, as found outputs and the sweep address may belong to
    /// the wallet that was replaced, then looks for the close of `fundingTxid`. The app forgets the
    /// funding txid of a closed channel, so that channel's is looked up again: what was found for it
    /// is found again when the same seed is restored.
    func startAfterRestore(fundingTxid: String?, fundingVout: UInt32? = nil, repeats: Bool) {
        let lookup = fundingTxid ?? state.fundingTxid ?? state.checkedFundingTxid
        update { $0 = State(generation: $0.generation + 1) }
        if let lookup {
            start(fundingTxid: lookup, fundingVout: fundingTxid == nil ? nil : fundingVout, repeats: repeats)
        }
    }

    /// The funding output index in `saved` ("txid:vout"), when it was saved for `txid`.
    static func fundingVout(saved: String?, for txid: String) -> UInt32? {
        guard let saved, let colon = saved.lastIndex(of: ":"), saved[..<colon] == txid else { return nil }
        return UInt32(saved[saved.index(after: colon)...])
    }

    /// Does whatever is due. Cheap to call often; returns at once while another run is going.
    /// `seed` is the 64-byte wallet seed. `onSwept` gets each broadcast sweep's txid, the sats it
    /// pays the wallet and the address.
    func run(
        seed: Data,
        destination: @Sendable () async -> String?,
        feeRateSatVb: @Sendable () async -> UInt64?,
        onSwept: @Sendable (String, UInt64, String) async -> Void = { _, _, _ in }
    ) async {
        guard state.active, !running, let keys = keys(for: seed) else { return }
        running = true
        defer { running = false }
        // A restore can reset the state while this waits on the explorer. The keys and what this run
        // found then belong to the replaced wallet, so it stops before saving or broadcasting anything.
        let generation = state.generation
        if !state.found.isEmpty {
            await settle(
                keys,
                generation: generation,
                destination: destination,
                feeRateSatVb: feeRateSatVb,
                onSwept: onSwept
            )
        }
        if state.fundingTxid != nil {
            await search(keys, generation: generation)
        }
    }

    private func keys(for seed: Data) -> ToRemoteKeys? {
        if let cachedKeys, cachedKeys.seed == seed { return cachedKeys.keys }
        guard let keys = try? ToRemoteKeys(seed: seed) else { return nil }
        cachedKeys = (seed, keys)
        return keys
    }

    private func search(_ keys: ToRemoteKeys, generation: Int) async {
        let s = state
        guard s.generation == generation, let fundingTxid = s.fundingTxid, now() >= s.nextAt else { return }
        let result = await findByFunding(fundingTxid, vout: s.fundingVout, keys: keys, tracked: s.found)
        let time = now()
        // An explorer that can't be reached is not an answer, so even a one-time check is retried. Past `until`, a
        // one-time check ends, and a repeating search goes on once a day, as the LSP may close later still.
        let daily = s.oneTime != true && time >= s.until
        let newOutputs = (result?.outputs ?? []).filter { output in
            !s.found.contains { $0.outpoint == output.outpoint } && s.dust?.contains(output.outpoint) != true
        }
        // An output whose close was replaced by another commitment will never confirm.
        let stillSpent: (Output) -> Bool = { result?.replaced.contains($0.outpoint) != true }
        // A one-time check doesn't end on a close still waiting to confirm, nor while an output this search found is
        // still tracked.
        let waits = (s.found.filter(stillSpent) + newOutputs).contains { $0.fundingTxid == fundingTxid }
        let ends = result.map {
            $0.closed || s.oneTime == true && time >= s.until && !$0.pending && !waits
        } ?? false
        // A hostile explorer could list enough outputs to overflow a sum, or give one of ours a value that can't be
        // real. Real outputs never pass the supply. Such a reply is not an answer, so the search goes on. The check
        // covers what is saved: a reply that dropped a value drops no found output.
        let kept = result?.dropped == true ? s.found : s.found.filter(stillSpent)
        let sumPossible = OnchainAmount.total(ofOutputSats: (kept + newOutputs).map(\.valueSats)) != nil
        let possible = sumPossible && result?.dropped != true
        let added = sumPossible ? newOutputs : []
        update { current in
            guard current.generation == generation else { return }
            if possible { current.found = current.found.filter(stillSpent) }
            for index in current.found.indices
                where result?.confirmedCloses.contains(current.found[index].txid) == true {
                current.found[index].closeConfirmed = true
            }
            current.found += added
            if ends, possible {
                current.fundingTxid = nil
                current.checkedFundingTxid = fundingTxid
                // Nothing left to sweep: the next recovery gets a fresh address.
                if current.found.isEmpty { current.destination = nil }
            }
            current.attempts += 1
            current.nextAt = time + (daily ? Self.maxBackoffSeconds : Self.backoffSeconds(current.attempts))
        }
        if !added.isEmpty {
            log("TO_REMOTE_FOUND", [
                "outpoints": added.map { "\($0.txid):\($0.vout)" }.joined(separator: ","),
                "sats": added.reduce(0) { $0 + $1.valueSats }
            ])
        }
        if !state.active { log("TO_REMOTE_RECOVERY_END", ["found": result?.paid == true]) }
    }

    /// What spends the funding output now: the outputs paying our keys, which of the `tracked` outputs were replaced,
    /// and whether our channel's close is confirmed. Only then does the search end, as an unconfirmed close can still
    /// be replaced by another commitment. With no saved vout our channel's output is one of the funding tx's P2WSH
    /// outputs, and there may be others (another channel opened in the same tx, or an output added to end this
    /// search), so it counts as closed once every one of them is. Nil when the explorer can't be reached. Outputs
    /// already swept and confirmed are left out.
    private func findByFunding(
        _ txid: String,
        vout: UInt32?,
        keys: ToRemoteKeys,
        tracked: [Output]
    ) async -> FundingSpend? {
        // A funding tx no explorer knows is not spent. That is an answer, unlike no reply.
        guard let spends = await getJSON("/tx/\(txid)/outspends", emptyIfMissing: true) as? [Any] else { return nil }
        let indices = vout.map { [Int($0)] } ?? Array(spends.indices)
        var spenders: [Int: String] = [:]
        var confirmedCloses: Set<String> = []
        var spentIndices: [(index: Int, closeTxid: String, confirmed: Bool)] = []
        var uniqueCloseTxids: [String] = []
        var seenCloseTxids: Set<String> = []
        for index in indices {
            // A spend without its txid is no answer for this output.
            guard index < spends.count, let closeTxid = Self.spentBy(spends[index]) else { continue }
            spenders[index] = closeTxid
            let confirmed = Self.isSpentAndConfirmed(spends[index])
            if confirmed { confirmedCloses.insert(closeTxid) }
            spentIndices.append((index: index, closeTxid: closeTxid, confirmed: confirmed))
            if seenCloseTxids.insert(closeTxid).inserted {
                uniqueCloseTxids.append(closeTxid)
            }
        }

        let fetchedCloses = await boundedMap(uniqueCloseTxids) { closeTxid in
            await self.fetchCloseOutputs(closeTxid, keys: keys)
        }
        var closeByTxid: [String: FetchedCloseTx] = [:]
        var matchedCloseTxids: [String] = []
        for (closeTxid, fetched) in zip(uniqueCloseTxids, fetchedCloses) {
            guard let fetched else { return nil }
            closeByTxid[closeTxid] = fetched
            if !fetched.matched.isEmpty {
                matchedCloseTxids.append(closeTxid)
            }
        }

        let outspendsResults = await boundedMap(matchedCloseTxids) { closeTxid in
            await self.fetchOutspendConfirmedFlags(closeTxid)
        }
        var confirmedOutspendsByTxid: [String: [Bool]] = [:]
        for (closeTxid, flags) in zip(matchedCloseTxids, outspendsResults) {
            guard let flags else { return nil }
            confirmedOutspendsByTxid[closeTxid] = flags
        }

        var found: [Output] = []
        var dropped = false
        var paid = false
        for entry in spentIndices {
            guard let fetched = closeByTxid[entry.closeTxid] else { continue }
            if fetched.dropped { dropped = true }
            guard !fetched.matched.isEmpty else { continue }
            paid = true
            let spendFlags = confirmedOutspendsByTxid[entry.closeTxid] ?? []
            for item in fetched.matched {
                let alreadySpentAndConfirmed = Int(item.vout) < spendFlags.count && spendFlags[Int(item.vout)]
                guard !alreadySpentAndConfirmed else { continue }
                found.append(Output(
                    txid: entry.closeTxid,
                    vout: item.vout,
                    valueSats: item.valueSats,
                    keyIndex: item.keyIndex,
                    fundingTxid: txid,
                    fundingVout: UInt32(entry.index),
                    closeConfirmed: entry.confirmed
                ))
            }
        }
        // Looked up only once something spends the funding tx; nil when no explorer replies.
        let channelOutputs: [Int]?
        if let vout {
            channelOutputs = [Int(vout)]
        } else if spenders.isEmpty {
            channelOutputs = []
        } else {
            channelOutputs = await p2wshOutputs(txid)
        }
        let channelSpends = (channelOutputs ?? []).map { $0 < spends.count ? spends[$0] : nil }
        let spent = !channelSpends.isEmpty && channelSpends.allSatisfy { Self.spentBy($0) != nil }
        let closed = spent && channelSpends.allSatisfy { Self.isSpentAndConfirmed($0) }
        // Not knowing the channel outputs counts as pending too.
        let pending = channelOutputs == nil || spent && !closed
        // A tracked output was replaced when a confirmed close of another txid spends its funding output and its own
        // close is no longer confirmed, or no longer known. One seen confirmed, or swept, is kept: only a reorg or an
        // explorer that disagrees could name another spender.
        var candidateTracked: [Output] = []
        var candidateTxids: [String] = []
        var seenCandidateTxids: Set<String> = []
        for output in tracked {
            guard output.fundingTxid == txid, output.swept != true, output.closeConfirmed != true,
                  let index = output.fundingVout.map(Int.init), let spender = spenders[index], spender != output.txid,
                  Self.isSpentAndConfirmed(spends[index]) else { continue }
            candidateTracked.append(output)
            if seenCandidateTxids.insert(output.txid).inserted {
                candidateTxids.append(output.txid)
            }
        }
        let confirmedStatuses = await boundedMap(candidateTxids) { txid in
            await self.isConfirmed(txid)
        }
        let confirmedByTxid = Dictionary(uniqueKeysWithValues: zip(candidateTxids, confirmedStatuses))
        var replaced: Set<String> = []
        for output in candidateTracked where confirmedByTxid[output.txid] == .some(false) {
            replaced.insert(output.outpoint)
        }
        return FundingSpend(
            outputs: found,
            replaced: replaced,
            confirmedCloses: confirmedCloses,
            closed: closed,
            pending: pending,
            paid: paid,
            dropped: dropped
        )
    }

    private struct MatchedCloseOutput: Sendable {
        let vout: UInt32
        let valueSats: UInt64
        let keyIndex: Int
    }

    private struct FetchedCloseTx: Sendable {
        let matched: [MatchedCloseOutput]
        let dropped: Bool
    }

    private enum SettleOutspendProbe: Sendable {
        case unreachable
        case confirmedSpent
        case unconfirmedSpent
        case unspent
    }

    private nonisolated func boundedMap<Item: Sendable, Value: Sendable>(
        _ items: [Item],
        maxConcurrent: Int = Constants.esploraMaxConcurrentLookups,
        _ work: @escaping @Sendable (Item) async -> Value
    ) async -> [Value] {
        guard !items.isEmpty else { return [] }
        let limit = max(1, maxConcurrent)
        return await withTaskGroup(of: (Int, Value).self) { group in
            var results = [Value?](repeating: nil, count: items.count)
            for (index, item) in items.enumerated() {
                if index >= limit, let finished = await group.next() {
                    results[finished.0] = finished.1
                }
                group.addTask { await (index, work(item)) }
            }
            for await (done, value) in group {
                results[done] = value
            }
            return results.map { $0! }
        }
    }

    private nonisolated func fetchCloseOutputs(_ closeTxid: String, keys: ToRemoteKeys) async -> FetchedCloseTx? {
        guard let close = await getJSON("/tx/\(closeTxid)") as? [String: Any] else { return nil }
        let outputs = close["vout"] as? [[String: Any]] ?? []
        var dropped = false
        let matched = outputs.enumerated().compactMap { n, out -> MatchedCloseOutput? in
            guard let script = (out["scriptpubkey"] as? String).flatMap({ Data(hex: $0) }),
                  let key = keys.match(script) else { return nil }
            guard let value = OnchainAmount.outputSats(json: out["value"]) else {
                dropped = true
                return nil
            }
            return MatchedCloseOutput(vout: UInt32(n), valueSats: value, keyIndex: key.index)
        }
        return FetchedCloseTx(matched: matched, dropped: dropped)
    }

    private nonisolated func fetchOutspendConfirmedFlags(_ closeTxid: String) async -> [Bool]? {
        guard let closeSpends = await getJSON("/tx/\(closeTxid)/outspends") as? [Any] else { return nil }
        return closeSpends.map { Self.isSpentAndConfirmed($0) }
    }

    private nonisolated func probeOutspend(txid: String, vout: UInt32) async -> SettleOutspendProbe {
        guard let spend = await getJSON("/tx/\(txid)/outspend/\(vout)") as? [String: Any] else {
            return .unreachable
        }
        if spend["spent"] as? Bool == true {
            return Self.isSpentAndConfirmed(spend) ? .confirmedSpent : .unconfirmedSpent
        }
        return .unspent
    }

    private struct FundingSpend {
        let outputs: [Output]
        /// Tracked outputs, as txid:vout, whose close was replaced by another commitment.
        let replaced: Set<String>
        /// The closes looked at whose spend of the funding output is confirmed.
        let confirmedCloses: Set<String>
        /// Our channel's close is confirmed.
        let closed: Bool
        /// Our channel's close may be in the mempool, so it could still be replaced.
        let pending: Bool
        /// Some close paid one of our keys, even if that output is swept already.
        let paid: Bool
        let dropped: Bool
    }

    /// False when `txid` is unconfirmed or no explorer knows it, nil when none replies.
    private nonisolated func isConfirmed(_ txid: String) async -> Bool? {
        guard let reply = await getJSON("/tx/\(txid)/status", emptyIfMissing: true) else { return nil }
        return (reply as? [String: Any])?["confirmed"] as? Bool == true
    }

    private nonisolated static func spentBy(_ spend: Any?) -> String? {
        guard let spend = spend as? [String: Any], spend["spent"] as? Bool == true,
              let txid = spend["txid"] as? String, !txid.isEmpty else { return nil }
        return txid
    }

    /// The funding tx's P2WSH outputs, the kind a channel's is: empty when no explorer knows the tx, nil when none
    /// replies.
    private func p2wshOutputs(_ txid: String) async -> [Int]? {
        guard let reply = await getJSON("/tx/\(txid)", emptyIfMissing: true) else { return nil }
        guard let tx = reply as? [String: Any], let outputs = tx["vout"] as? [[String: Any]] else { return [] }
        return outputs.indices.filter {
            let script = outputs[$0]["scriptpubkey"] as? String ?? ""
            return script.count == 68 && script.hasPrefix("0020")
        }
    }

    private func settle(
        _ keys: ToRemoteKeys,
        generation: Int,
        destination: @Sendable () async -> String?,
        feeRateSatVb: @Sendable () async -> UInt64?,
        onSwept: @Sendable (String, UInt64, String) async -> Void
    ) async {
        guard now() - lastSettleAt >= Self.settleIntervalSeconds else { return }
        lastSettleAt = now()
        var done: [Output] = []
        var dust: [String] = []
        // Outputs whose sweep is broadcast. They are kept until it confirms, so a sweep that drops out is broadcast
        // again.
        var swept: [Output] = []
        let initialFound = state.found
        let outspendProbes = await boundedMap(initialFound) { output in
            await self.probeOutspend(txid: output.txid, vout: output.vout)
        }
        var unspentTxids: [String] = []
        var seenUnspentTxids: Set<String> = []
        for (output, probe) in zip(initialFound, outspendProbes) where probe == .unspent {
            if seenUnspentTxids.insert(output.txid).inserted {
                unspentTxids.append(output.txid)
            }
        }
        let closeStatuses = await boundedMap(unspentTxids) { txid in
            await self.isConfirmed(txid) == true
        }
        let confirmedCloseByTxid = Dictionary(uniqueKeysWithValues: zip(unspentTxids, closeStatuses))

        for (output, probe) in zip(initialFound, outspendProbes) {
            switch probe {
            case .unreachable:
                continue
            case .confirmedSpent:
                done.append(output)
                continue
            case .unconfirmedSpent:
                swept.append(output)
                continue
            case .unspent:
                break
            }
            // The output is locked until one block after the close confirms (1 OP_CSV).
            guard confirmedCloseByTxid[output.txid] == true else { continue }
            guard state.generation == generation else { return }
            var address = state.destination
            if address == nil, let fresh = await destination() {
                guard state.generation == generation else { return }
                address = fresh
                update { $0.destination = fresh }
            }
            guard let address,
                  let script = Bech32.segwitScriptPubKey(address, expectedHrp: "bc"),
                  let estimate = await feeRateSatVb() else { continue }
            let key = keys.keys[output.keyIndex]
            func sweep(at rate: UInt64) throws -> ToRemoteSweep.Signed? {
                try ToRemoteSweep.build(
                    key: key,
                    txid: output.txid,
                    vout: output.vout,
                    valueSats: output.valueSats,
                    destinationScript: script,
                    feeRateSatVb: rate
                )
            }
            let atFloor: ToRemoteSweep.Signed?
            do {
                atFloor = try sweep(at: 1)
            } catch {
                continue
            }
            guard let atFloor else {
                // Dropped only when even 1 sat/vB would leave dust.
                log("TO_REMOTE_DUST", ["outpoint": "\(output.txid):\(output.vout)", "sats": output.valueSats])
                done.append(output)
                dust.append(output.outpoint)
                continue
            }
            // Waiting for lower fees costs nothing, as only our key can spend the output, so it waits while the
            // fee is over a tenth of the output. When even 1 sat/vB is, waiting would never end, so it pays
            // 1 sat/vB, the floor the sweep pays.
            let maxFee = output.valueSats / 10
            let feeRate = output.valueSats - atFloor.amountSats > maxFee ? 1 : max(estimate, 1)
            let tx: ToRemoteSweep.Signed
            if feeRate == 1 {
                tx = atFloor
            } else {
                guard let atRate = try? sweep(at: feeRate), output.valueSats - atRate.amountSats <= maxFee else {
                    continue
                }
                tx = atRate
            }
            guard state.generation == generation else { return }
            let result = await broadcast(tx.hex)
            log("TO_REMOTE_SWEEP_BROADCAST", [
                "outpoint": "\(output.txid):\(output.vout)",
                "result": result,
                "sats": output.valueSats,
                "fee_rate": feeRate
            ])
            if !result.hasPrefix("error:") {
                swept.append(output)
                await onSwept(tx.txid, tx.amountSats, address)
            }
        }
        guard !done.isEmpty || swept.contains(where: { $0.swept != true }), state.generation == generation else {
            return
        }
        update { current in
            current.found.removeAll { done.contains($0) }
            for index in current.found.indices where swept.contains(current.found[index]) {
                current.found[index].swept = true
            }
            // Kept while the search goes on, as it may find more to sweep.
            if current.found.isEmpty, current.fundingTxid == nil { current.destination = nil }
            if !dust.isEmpty { current.dust = (current.dust ?? []).union(dust) }
        }
        if !state.active { log("TO_REMOTE_RECOVERY_END", ["found": true]) }
    }

    private nonisolated static func isSpentAndConfirmed(_ spend: Any?) -> Bool {
        guard let spend = spend as? [String: Any], spend["spent"] as? Bool == true else { return false }
        return (spend["status"] as? [String: Any])?["confirmed"] as? Bool == true
    }

    private func update(_ change: (inout State) -> Void) {
        change(&state)
        if let data = try? JSONCoding.encode(state) {
            defaults.set(data, forKey: Self.stateKey)
        }
    }

    private nonisolated func url(_ base: String, _ path: String) -> URL? {
        URL(string: base.trimmingCharacters(in: CharacterSet(charactersIn: "/")) + path)
    }

    /// The reply, or with `emptyIfMissing` an empty array when an explorer has no such path and none
    /// replied.
    private nonisolated func getJSON(_ path: String, emptyIfMissing: Bool = false) async -> Any? {
        var missing = false
        for base in chainURLs {
            guard let url = url(base, path) else { continue }
            var request = URLRequest(url: url)
            request.timeoutInterval = 10
            guard let (data, response) = try? await session.data(for: request),
                  let http = response as? HTTPURLResponse else { continue }
            guard (200 ..< 300).contains(http.statusCode) else {
                if http.statusCode == 404 { missing = true }
                continue
            }
            if let json = try? JSONSerialization.jsonObject(with: data) { return json }
        }
        return missing && emptyIfMissing ? [Any]() : nil
    }

    /// Returns the txid of the first explorer that accepts the transaction, or an error when none does.
    nonisolated func broadcast(_ hex: String) async -> String {
        let session = session
        return await withTaskGroup(of: ExplorerBroadcast.Outcome?.self) { group in
            for base in chainURLs {
                group.addTask { await ExplorerBroadcast.post(session: session, base: base, hex: hex) }
            }
            var error = "unreachable"
            for await outcome in group {
                switch outcome {
                case let .accepted(txid):
                    group.cancelAll()
                    return txid
                case let .rejected(reason): error = reason
                case nil: break
                }
            }
            return "error: \(error)"
        }
    }
}
