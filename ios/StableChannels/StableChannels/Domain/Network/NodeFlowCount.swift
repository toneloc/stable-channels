import Foundation

/// How many app flows that own the node (a start, a restore, the build of our own close) are running. A
/// reconnect waits until none is, so one flow ending never ends another that is still running.
struct NodeFlowCount: Equatable {
    private(set) var running = 0

    var isRunning: Bool { running > 0 }

    mutating func begin() {
        running += 1
    }

    /// A finish with no flow running is ignored, so the count never goes below zero.
    mutating func finish() {
        running = max(0, running - 1)
    }
}
