import SwiftUI
import UIKit
import XCTest

/// Shows a view in a real window and reads its text through accessibility, as VoiceOver does.
@MainActor
final class ScreenHost {
    private let window: UIWindow

    /// Taller than a phone, because a list only builds the rows in view.
    init(_ view: some View, height: CGFloat = 1600) throws {
        try Self.turnOnAccessibility()
        let scene = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.first
        window = scene.map(UIWindow.init(windowScene:)) ?? UIWindow()
        window.frame = CGRect(x: 0, y: 0, width: 390, height: height)
        let page = AnyView(view.transaction { $0.disablesAnimations = true })
        window.rootViewController = UIHostingController(rootView: page)
        window.makeKeyAndVisible()
        settle()
    }

    /// Removes the view, so `onDisappear` runs.
    func close() {
        window.rootViewController = UIViewController()
        settle()
        window.isHidden = true
    }

    // MARK: - Reading

    var text: String {
        elements().flatMap { [$0.accessibilityLabel, $0.accessibilityValue] }.compactMap { $0 }.joined(separator: "\n")
    }

    func shows(_ words: String) -> Bool { text.contains(words) }

    func waitUntilShown(_ words: String, file: StaticString = #filePath, line: UInt = #line) {
        let deadline = Date().addingTimeInterval(5)
        while !shows(words), Date() < deadline {
            settle(0.05)
        }
        XCTAssertTrue(shows(words), "\"\(words)\" is missing from:\n\(text)", file: file, line: line)
    }

    func settle(_ seconds: TimeInterval = 0.2) {
        window.layoutIfNeeded()
        RunLoop.main.run(until: Date().addingTimeInterval(seconds))
    }

    // MARK: - Walking the screen

    private func elements() -> [NSObject] {
        var seen: [ObjectIdentifier: NSObject] = [:]
        var found: [NSObject] = []
        func walk(_ object: NSObject) {
            guard seen.updateValue(object, forKey: ObjectIdentifier(object)) == nil else { return }
            if object.accessibilityElementsHidden || (object as? UIView)?.isHidden == true { return }
            found.append(object)
            var children = (object.accessibilityElements ?? []).compactMap { $0 as? NSObject }
            let count = object.accessibilityElementCount()
            if children.isEmpty, count != NSNotFound, count > 0 {
                children = (0 ..< count).compactMap { object.accessibilityElement(at: $0) as? NSObject }
            }
            children.forEach(walk)
            (object as? UIView)?.subviews.forEach(walk)
        }
        walk(window)
        return found
    }

    /// SwiftUI builds its accessibility tree only when something asks for it. This private call is what UI test
    /// tools use, so keep it in the test target.
    private static func turnOnAccessibility() throws {
        typealias Setter = @convention(c) (Int32) -> Void
        let root = ProcessInfo.processInfo.environment["IPHONE_SIMULATOR_ROOT"] ?? ""
        guard let library = dlopen(root + "/usr/lib/libAccessibility.dylib", RTLD_NOW),
              let symbol = dlsym(library, "_AXSSetAutomationEnabled")
        else { throw XCTSkip("This system does not let a test turn accessibility on") }
        unsafeBitCast(symbol, to: Setter.self)(1)
    }
}
