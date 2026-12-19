import Foundation
import Observation

@Observable
@MainActor
final class LSPService {
    private(set) var activeLSP: LSPConfig

    init(initialConfig: LSPConfig = .load()) {
        self.activeLSP = initialConfig
    }

    func switchLSP(
        to newConfig: LSPConfig,
        nodeService: NodeServiceProtocol,
        chainURL: String,
        hasActiveChannel: Bool = false,
        isOnline: Bool = true,
        onSuccess: @MainActor () -> Void = {}
    ) async -> Bool {
        guard !hasActiveChannel,
              !nodeService.channels.contains(where: { $0.isChannelReady || $0.isUsable })
        else {
            AuditService.log("LSP_SWITCH_REJECTED_ACTIVE_CHANNEL", data: [
                "requested_lsp": newConfig.alias
            ])
            return false
        }
        guard isOnline else {
            AuditService.log("LSP_SWITCH_REJECTED_OFFLINE", data: [
                "requested_lsp": newConfig.alias
            ])
            return false
        }

        let oldConfig = activeLSP
        activeLSP = newConfig
        newConfig.save()

        nodeService.stop()
        NodeDirLock.shared.release()

        do {
            try await nodeService.start(
                network: .bitcoin,
                esploraURL: chainURL,
                mnemonic: "",
                lspConfig: newConfig
            )
            onSuccess()
            return true
        } catch {
            print("[LSPService] Failed to start node with new LSP config: \(error.localizedDescription)")
            activeLSP = oldConfig
            oldConfig.save()

            nodeService.stop()
            NodeDirLock.shared.release()

            try? await nodeService.start(
                network: .bitcoin,
                esploraURL: chainURL,
                mnemonic: "",
                lspConfig: oldConfig
            )
            return false
        }
    }

    /// Connects to the active LSP peer synchronously on the underlying LDK node if started.
    func connect(nodeService: any NodeServiceProtocol) throws {
        try nodeService.node?.connect(
            nodeId: activeLSP.pubkey,
            address: activeLSP.address,
            persist: true
        )
    }

    /// Ensures all open channels are usable and dials the active LSP off the main actor when needed.
    func ensureConnected(nodeService: any AppNodeService) {
        guard let node = nodeService.node else { return }
        nodeService.refreshChannels()
        let allUsable = !nodeService.channels.isEmpty && nodeService.channels.allSatisfy(\.isUsable)
        guard !allUsable else { return }
        // node.connect() does a TCP + Noise XK handshake (3 RTTs). On bad networks this
        // can block for seconds — long enough for the iOS watchdog to kill the app.
        let lspPubkey = activeLSP.pubkey
        let lspAddress = activeLSP.address
        Task.detached(priority: .utility) {
            try? node.connect(nodeId: lspPubkey, address: lspAddress, persist: true)
        }
    }

    /// Asks the LSP whether `nodeId` still has channels open with it.
    /// Returns nil (unknown) on any network or parse failure so callers fail open.
    func channelExists(
        nodeId: String,
        urlString: String = Constants.lspChannelExistsURL,
        session: URLSession = .shared
    ) async -> Bool? {
        guard !nodeId.isEmpty, let url = URL(string: urlString) else { return nil }
        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try? JSONSerialization.data(withJSONObject: ["node_id": nodeId])
        request.timeoutInterval = 8
        guard let (data, response) = try? await session.data(for: request),
              (response as? HTTPURLResponse)?.statusCode == 200,
              let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let exists = json["exists"] as? Bool else {
            return nil
        }
        return exists
    }

    /// Re-registers the APNs token with the LSP once the node ID is available.
    func reregisterPushTokenIfNeeded(
        nodeId: String,
        userDefaults: UserDefaults = .standard,
        urlString: String = Constants.lspPushRegisterURL,
        session: URLSession = .shared
    ) {
        guard let token = userDefaults.string(forKey: "apns_device_token"),
              !token.isEmpty,
              !nodeId.isEmpty,
              let url = URL(string: urlString) else { return }

        Task { await Self.registerPushToken(token, nodeId: nodeId, url: url, session: session) }
    }

    /// Sends the APNs token to the LSP. At launch the node ID can still be empty.
    static func registerPushToken(_ token: String, nodeId: String, url: URL, session: URLSession = .shared) async {
        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")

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
            let (_, response) = try await session.data(for: request)
            if response is HTTPURLResponse {
                print("[Push] Re-registered with node_id: \(nodeId.prefix(16))...")
            }
        } catch {
            print("[Push] Re-registration failed: \(error.localizedDescription)")
        }
    }

    static let spendableBackingCacheKey = "cached_lsp_spendable_sats"

    func cacheSpendableBacking(
        _ backingSats: UInt64,
        isNodeRunning: Bool,
        sharedDefaults: UserDefaults? = UserDefaults(suiteName: Constants.appGroupIdentifier)
    ) {
        guard isNodeRunning else { return }
        sharedDefaults?.set(Int64(bitPattern: backingSats), forKey: Self.spendableBackingCacheKey)
    }

    func clearSpendableBacking(
        sharedDefaults: UserDefaults? = UserDefaults(suiteName: Constants.appGroupIdentifier)
    ) {
        sharedDefaults?.set(Int64(0), forKey: Self.spendableBackingCacheKey)
    }
}
