import Foundation

/// Lets a repeated event through at most once per `interval`, counting the ones it held back, so a
/// remote peer sending bad data cannot turn every message into a line in the log.
struct LogThrottle {
    let interval: TimeInterval
    private var lastLogged: Date?
    private var heldBack = 0

    init(interval: TimeInterval) {
        self.interval = interval
    }

    /// How many events were held back since the last one let through, or nil to hold this one back too.
    /// A clock set back lets the event through.
    mutating func admit(at now: Date) -> Int? {
        if let lastLogged, now >= lastLogged, now.timeIntervalSince(lastLogged) < interval {
            heldBack += 1
            return nil
        }
        defer {
            lastLogged = now
            heldBack = 0
        }
        return heldBack
    }
}
