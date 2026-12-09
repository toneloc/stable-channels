import SwiftUI
import UIKit
import UserNotifications

@main
struct StableChannelsApp: App {
    @UIApplicationDelegateAdaptor(AppDelegate.self) var appDelegate
    @State private var appState = AppState(nodeService: NodeService.shared)

    var body: some Scene {
        WindowGroup {
            ContentView()
                .environment(appState)
                .onReceive(NotificationCenter.default
                    .publisher(for: UIApplication.didEnterBackgroundNotification)) { _ in
                        appState.stopNodeForBackground()
                }
                .onReceive(NotificationCenter.default
                    .publisher(for: UIApplication.willEnterForegroundNotification)) { _ in
                        Task { await appState.restartNodeFromForeground() }
                }
                .onReceive(NotificationCenter.default.publisher(for: UIApplication.willTerminateNotification)) { _ in
                    appState.stop()
                }
        }
    }
}

// MARK: - AppDelegate for Push Notifications

class AppDelegate: NSObject, UIApplicationDelegate, UNUserNotificationCenterDelegate {
    func application(
        _ application: UIApplication,
        didFinishLaunchingWithOptions _: [UIApplication.LaunchOptionsKey: Any]? = nil
    ) -> Bool {
        guard NSClassFromString("XCTestCase") == nil else { return true }
        UNUserNotificationCenter.current().delegate = self

        let asksNow = OnboardingIntro.asksNotificationsAtLaunch(
            store: OnboardingIntroStore(),
            hasWallet: WalletFiles.exist(in: NodeService.shared.dataDir)
        )
        if asksNow {
            Task { await PushPermission.request() }
        } else {
            // The intro asks on its own page; silent pushes still need the token now.
            application.registerForRemoteNotifications()
        }

        return true
    }

    /// Seed words and the LSP token are typed in this app, so third-party keyboards are never offered.
    func application(
        _: UIApplication,
        shouldAllowExtensionPointIdentifier extensionPointIdentifier: UIApplication.ExtensionPointIdentifier
    ) -> Bool {
        extensionPointIdentifier != .keyboard
    }

    // MARK: - Token Registration

    func application(
        _: UIApplication,
        didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data
    ) {
        let token = deviceToken.map { String(format: "%02.2hhx", $0) }.joined()
        print("[Push] APNs device token: \(token)")

        // Store locally so we can display it in settings / send to LSP
        UserDefaults.standard.set(token, forKey: "apns_device_token")

        // Send token to LSP so it can push us when payments arrive
        Task {
            await registerTokenWithLSP(token)
        }
    }

    func application(
        _: UIApplication,
        didFailToRegisterForRemoteNotificationsWithError error: Error
    ) {
        print("[Push] Registration failed: \(error.localizedDescription)")
    }

    // MARK: - Background Push (content-available: 1)

    // iOS controls the background execution budget for remote notifications. Keep a safety
    // margin below the system's roughly 30-second limit; unlike Android's foreground service,
    // this wait cannot be extended by the app.
    private static let backgroundPushWaitSeconds: TimeInterval = 25

    func application(
        _: UIApplication,
        didReceiveRemoteNotification userInfo: [AnyHashable: Any],
        fetchCompletionHandler completionHandler: @escaping (UIBackgroundFetchResult) -> Void
    ) {
        print("[Push] Background push received: \(userInfo)")
        if LspSpliceExpectation.isSplicePush(userInfo) {
            LspSpliceExpectation.note(UserDefaults(suiteName: Constants.appGroupIdentifier))
        }

        // Post to NotificationCenter so AppState can handle it
        NotificationCenter.default.post(name: .pushPaymentNotification, object: userInfo)

        // Give the node time to connect and receive the pending payment without overrunning the
        // iOS background notification execution budget.
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.backgroundPushWaitSeconds) {
            completionHandler(.newData)
        }
    }

    // MARK: - Foreground Notification Display

    func userNotificationCenter(
        _: UNUserNotificationCenter,
        willPresent notification: UNNotification,
        withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void
    ) {
        let content = notification.request.content

        // Suppress empty/silenced SYNC_V1 control messages
        if content.title.isEmpty {
            completionHandler([])
            return
        }

        // Suppress foreground banners for payment notifications (handled via in-app UI), and for
        // the LSP's splice push: the open app's node takes part in the splice itself.
        if let type = content.userInfo["notification_type"] as? String,
           type.hasPrefix("payment") || type == LspSpliceNotice.notificationType {
            print("[Push] Suppressing foreground banner for \(type) notification")
            completionHandler([])
            return
        }

        completionHandler([.banner, .sound])
    }

    // MARK: - Notification Tap

    func userNotificationCenter(
        _: UNUserNotificationCenter,
        didReceive _: UNNotificationResponse,
        withCompletionHandler completionHandler: @escaping () -> Void
    ) {
        // App will be opened/foregrounded — normal startup handles payment processing
        print("[Push] User tapped notification")
        completionHandler()
    }

    // MARK: - LSP Token Registration

    private func registerTokenWithLSP(_ token: String) async {
        guard let url = URL(string: Constants.lspPushRegisterURL) else { return }

        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")

        // Include node_id so LSP can send targeted push notifications
        let nodeId = UserDefaults(suiteName: Constants.appGroupIdentifier)?
            .string(forKey: "node_id") ?? ""

        #if DEBUG
            let apnsEnvironment = "sandbox"
        #else
            let apnsEnvironment = "production"
        #endif

        let body: [String: String] = [
            "device_token": token,
            "platform": "ios",
            "node_id": nodeId,
            "environment": apnsEnvironment
        ]

        guard let httpBody = try? JSONSerialization.data(withJSONObject: body) else { return }
        request.httpBody = httpBody

        do {
            let (_, response) = try await URLSession.shared.data(for: request)
            if response is HTTPURLResponse {
                print("[Push] Re-registered with node_id: \(nodeId.prefix(16))...")
            }
        } catch {
            print("[Push] Re-registration failed: \(error.localizedDescription)")
        }
    }
}

// MARK: - Push Permission

/// The one notification permission request: at launch, or from the intro's notifications page.
enum PushPermission {
    /// Asks for permission (required for receiving stability payments while offline), then registers
    /// for remote notifications whatever the answer, since silent pushes work even without permission.
    @MainActor
    static func request() async {
        do {
            let granted = try await UNUserNotificationCenter.current().requestAuthorization(
                options: [.alert, .sound, .badge]
            )
            if !granted {
                print("[Push] Permission denied: stability payments require notifications")
            }
        } catch {
            print("[Push] Authorization error: \(error.localizedDescription)")
        }
        UIApplication.shared.registerForRemoteNotifications()
    }

    /// True until the user has answered the permission prompt.
    static func isUndetermined() async -> Bool {
        await UNUserNotificationCenter.current().notificationSettings().authorizationStatus == .notDetermined
    }
}

// MARK: - Notification Names

extension Notification.Name {
    static let pushPaymentNotification = Notification.Name("pushPaymentNotification")
    static let priceHistoryUpdated = Notification.Name("priceHistoryUpdated")
    static let paymentSettled = Notification.Name("paymentSettled")
    static let paymentFailed = Notification.Name("paymentFailed")
}
