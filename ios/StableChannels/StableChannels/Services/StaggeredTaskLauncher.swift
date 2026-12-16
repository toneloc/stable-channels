import Foundation

/// Manages one cancellable `Task` per `opId` on the MainActor, with an
/// optional staggered start delay (used to spread burst replays across
/// time to avoid hammering the public Esplora endpoints).
@MainActor
final class StaggeredTaskLauncher {
    private var tasks: [String: Task<Void, Never>] = [:]
    private var generations: [String: UUID] = [:]
    private let sleep: @Sendable (UInt64) async throws -> Void

    /// `sleep` waits the given nanoseconds before a delayed start; tests pass a recorder.
    init(sleep: @escaping @Sendable (UInt64) async throws -> Void = { try await Task.sleep(nanoseconds: $0) }) {
        self.sleep = sleep
    }

    /// Launch `task` after `delaySeconds` (SECONDS, not milliseconds — multiplied
    /// by 1e9 below to get nanoseconds for `Task.sleep`). If a task is already
    /// running for `opId`, it is cancelled and replaced. The closure may exit
    /// early by checking `Task.isCancelled`.
    func launch(opId: String, delaySeconds: UInt64 = 0, _ task: @escaping @MainActor () async -> Void) {
        tasks[opId]?.cancel()
        let generation = UUID()
        generations[opId] = generation
        let sleep = sleep
        let newTask = Task { @MainActor [weak self] in
            if delaySeconds > 0 {
                // Unit: seconds. Caller passes e.g. UInt64(i) where i is a per-op index
                // in a burst-replay loop, e.g. 0s, 2s, 4s, 6s for 4 ops.
                try? await sleep(delaySeconds * 1_000_000_000)
                if Task.isCancelled {
                    return
                }
            }
            await task()
            if self?.generations[opId] == generation {
                self?.tasks[opId] = nil
                self?.generations[opId] = nil
            }
        }
        tasks[opId] = newTask
    }

    /// Cancel any running task for `opId`.
    func cancel(opId: String) {
        tasks[opId]?.cancel()
        tasks[opId] = nil
        generations[opId] = nil
    }

    /// Cancel all running tasks.
    func cancelAll() {
        for task in tasks.values {
            task.cancel()
        }
        tasks.removeAll()
        generations.removeAll()
    }
}

extension Array {
    /// Maps every element with at most `maxConcurrent` transforms in flight and returns the results
    /// in input order, so callers can apply them exactly as a sequential loop would. `deliver` gets
    /// each result as soon as it and every earlier one finished, so work done before a cancellation
    /// is handed over in input order rather than held back for the slowest transform.
    @MainActor
    func boundedConcurrentMap<T: Sendable>(
        maxConcurrent: Int = Constants.esploraMaxConcurrentLookups,
        _ transform: @escaping @MainActor (Element) async -> T,
        inOrder deliver: @MainActor (Element, T) async -> Void = { _, _ in }
    ) async -> [T] {
        guard !isEmpty else { return [] }
        // At least one in flight: a limit of zero or less would otherwise start them all at once.
        let limit = Swift.max(1, maxConcurrent)
        return await withTaskGroup(of: (Int, T).self) { group in
            var results = [T?](repeating: nil, count: count)
            var delivered = 0
            func collect(_ finished: (Int, T)) async {
                results[finished.0] = finished.1
                while delivered < count, let value = results[delivered] {
                    await deliver(self[delivered], value)
                    delivered += 1
                }
            }
            for (index, element) in enumerated() {
                if index >= limit, let finished = await group.next() {
                    await collect(finished)
                }
                group.addTask { @MainActor in await (index, transform(element)) }
            }
            for await finished in group {
                await collect(finished)
            }
            return results.compactMap { $0 }
        }
    }
}
