import Foundation

/// Remembers that the first-launch intro is under way, or was finished or skipped.
final class OnboardingIntroStore: OnboardingIntroStoring {
    private static let finishedKey = "onboardingIntroFinished"
    private static let pendingKey = "onboardingIntroPending"

    private let defaults: UserDefaults

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
    }

    var hasFinished: Bool {
        defaults.bool(forKey: Self.finishedKey)
    }

    var isPending: Bool {
        defaults.bool(forKey: Self.pendingKey)
    }

    func markPending() {
        defaults.set(true, forKey: Self.pendingKey)
    }

    func markFinished() {
        defaults.set(true, forKey: Self.finishedKey)
        defaults.removeObject(forKey: Self.pendingKey)
    }
}
