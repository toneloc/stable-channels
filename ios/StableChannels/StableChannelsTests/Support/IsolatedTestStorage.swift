import Foundation
import XCTest

extension XCTestCase {
    /// A UserDefaults suite of its own, removed when the test ends, so tests never touch the app's settings.
    func makeIsolatedDefaults() -> UserDefaults {
        let name = "\(type(of: self))-\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: name)!
        addTeardownBlock { defaults.removePersistentDomain(forName: name) }
        return defaults
    }

    /// An empty folder under the temporary directory, removed when the test ends.
    func makeTemporaryDirectory() throws -> URL {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        addTeardownBlock { try? FileManager.default.removeItem(at: dir) }
        return dir
    }
}
