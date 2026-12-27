import Foundation

enum Constants {
    // MARK: - Network

    static let satsInBTC = UInt64(BitcoinUnits.satsPerBTC)
    /// How long the app waits for the wallet-dir lock; outlasts the notification extension's ~30 s window.
    static let nodeDirLockTimeoutSecs: TimeInterval = 35
    /// How often the app retries the wallet-dir lock while another process holds it.
    static let nodeDirLockPollInterval: Duration = .milliseconds(200)
    static let stableChannelTLVType: UInt64 = 13_377_331
    static let signedStabilityTLVType: UInt64 = 13_377_333
    static let tradeMessageType = "TRADE_V1"
    static let emailRegisterMessageType = "REGISTER_EMAIL_V1"
    static let syncMessageType = "SYNC_V1"

    // MARK: - Default Configuration

    static let defaultNetwork = "bitcoin"
    static let defaultUserAlias = "user"
    static let defaultUserPort: UInt16 = 9736
    static let defaultLSPAlias = "lsp"
    static let defaultLSPPort: UInt16 = 9735

    static let primaryChainURL = "https://blockstream.info/api"
    static let fallbackChainURL = "https://mempool.space/api"
    static let esploraChainURLs: [String] = [primaryChainURL, fallbackChainURL]

    /// Most explorer lookups one batch keeps in flight: public Esplora endpoints rate-limit bursts.
    static let esploraMaxConcurrentLookups = 4
    /// Explorer lookup order: the user's configured chain first, then the defaults, deduplicated.
    static func chainLookupURLs(preferred: String) -> [String] {
        ([preferred] + esploraChainURLs).reduce(into: []) { urls, url in
            if !urls.contains(url) { urls.append(url) }
        }
    }

    // Caps every Esplora fee-rate refresh (node start and runtime): a stalled provider fails fast, start
    // moves on to the next provider or the retry loop, and a failed runtime refresh keeps cached rates.
    static let feeRateCacheUpdateTimeoutSecs: UInt64 = 8
    static let nodeStartRetryDelay: Duration = .seconds(2)
    // Ceiling for the launch-time backoff that keeps retrying node start after every provider failed.
    static let nodeStartRetryMaxDelay: Duration = .seconds(60)
    // Automatic node-start retries before the error screen (backoff 1+2+4+8+16+32s, about 1-3 minutes).
    static let nodeStartMaxRetries = 6
    static let txExplorerURL = "https://mempool.space/tx"

    static let feeRateBlockstreamURL = primaryChainURL
    static let feeRateMempoolURL = "https://mempool.space"

    /// Single fee-rate floor for the app: 1 sat/vB is the minimum relay rate, so lower rates would not propagate.
    static let minAllowedFeeRateSatVb: Double = 1.0
    static let maxAllowedFeeRateSatVb: Double = 10_000.0
    /// Rate used for estimates before a real rate loads; sends are gated on a real rate.
    static let placeholderFeeRateSatVb: Double = 10
    /// UserDefaults key for the App Unlock setting (authenticate when the app opens).
    static let appUnlockEnabledKey = "biometricAuthEnabled"
    /// UserDefaults key for the Payment Confirmation setting (authenticate before each send).
    static let transactionAuthEnabledKey = "transactionAuthEnabled"

    // MARK: - Service Endpoints

    static let lspPushRegisterURL = "https://stablechannels.com/api/register-push"
    static let lspChannelExistsURL = "https://stablechannels.com/api/channel-exists"
    /// One page, "Privacy Policy & Terms of Service", so the intro's agreement links both here.
    static let privacyPolicyURL = "https://stablechannels.com/privacy.html"
    static let supportEmail = "support@stablechannels.com"
    /// Optional email the user chooses to share; each request is signed with the node key.
    static let emailSubmitURL = "https://stablechannels.com/api/register-email"
    static let emailSubmitTimeoutSeconds: TimeInterval = 15
    /// The server refuses a signed `ts` more than this many seconds from its own clock.
    static let emailServerTimestampWindowSeconds: Int64 = 300
    /// The Home email prompt waits this long so it never covers the first look at the balance.
    static let emailPromptShowDelaySeconds: Double = 2
    static let emailPromptSavedDismissDelaySeconds: Double = 1.4

    // MARK: - Email Design

    static let emailFieldHeight: CGFloat = 52
    static let emailFieldCornerRadius: CGFloat = 14
    static let emailFieldFocusBorderWidth: CGFloat = 1.5
    static let emailBadgeSize: CGFloat = 56
    static let emailBadgeFillOpacity: Double = 0.12
    static let primaryButtonMinHeight: CGFloat = 52
    static let emailSecondaryButtonMinHeight: CGFloat = 44

    static func txExplorerLink(for txid: String) -> URL? {
        URL(string: "\(txExplorerURL)/\(txid)")
    }

    static let defaultLSPPubkey = "0388948c5c7775a5eda3ee4a96434a270f20f5beeed7e9c99f242f21b87d658850"
    static let defaultLSPAddress = "stablechannels.com:9735"

    // MARK: - Timing

    static let priceCacheRefreshSecs: UInt64 = 15
    static let priceFetchTimeoutSecs: TimeInterval = 3
    /// Longer budget for the ~30-day hourly OHLC chart backfill, which is a much larger download
    /// than a single-price ticker and must not share the short per-feed ticker timeout.
    static let chartFetchTimeoutSecs: TimeInterval = 30
    /// The launch-time chain source probe's budget: a slow primary must not hold the launch screen.
    static let chainProbeRequestTimeoutSecs: TimeInterval = 2
    static let chainProbeResourceTimeoutSecs: TimeInterval = 3
    /// Shortest time the launch screen stays up, so a fast start never flashes it.
    static let minimumSplashDuration: TimeInterval = 1.6

    static let onchainWalletSyncIntervalSecs: UInt64 = 120
    static let lightningWalletSyncIntervalSecs: UInt64 = 60
    static let feeRateCacheUpdateIntervalSecs: UInt64 = 1200

    static let invoiceExpirySecs: UInt32 = 3600
    static let balanceUpdateIntervalSecs: UInt64 = 30
    static let stabilityCheckIntervalSecs: UInt64 = 60

    // MARK: - Business Logic

    static let maxRiskLevel: Int32 = 100
    static let stabilityPaymentCooldownSecs: UInt64 = 120
    /// A stability payment may only be sent when the Lightning wallet synced to chain within
    /// this window (two 60s background sync intervals, so one missed tick is tolerated).
    /// Keep in sync with STABILITY_MAX_LIGHTNING_SYNC_AGE_SECS in src/constants.rs and the
    /// NSE's copy in NotificationService.swift.
    static let stabilityMaxLightningSyncAgeSecs: UInt64 = 120
    static let minDisplayUSD: Double = 2.0
    static let maxChannelUSD: Double = 100.0
    /// Stable-channel trade fee paid to the LSP as the TRADE_V1 keysend amount.
    static let stableChannelTradeFeeRate = TradeProtocol.feeRate
    static let estimatedOnchainSendVBytes: UInt64 = 140
    static let estimatedOnchainSendAllVBytes: UInt64 = 250
    static let estimatedSpliceOutVBytes: UInt64 = 180
    static let estimatedChannelCloseVBytes: UInt64 = 180

    // MARK: - Channel

    static let defaultChannelLifetime: UInt32 = 2016
    static let defaultMaxClientToSelfDelay: UInt32 = 1024
    static let minPaymentSizeMsat: UInt64 = 0
    static let maxPaymentSizeMsat: UInt64 = 100_000_000_000
    static let channelOverProvisioningPPM: UInt32 = 1_000_000
    static let channelOpeningFeePPM: UInt32 = 0
    static let minChannelOpeningFeeMsat: UInt64 = 0
    static let minChannelLifetime: UInt32 = 100
    static let maxProportionalLSPFeeLimitPPMMsat: UInt64 = 10_000_000

    // MARK: - RGS (Rapid Gossip Sync) Servers

    enum RGSServer {
        static let bitcoin = "https://rapidsync.lightningdevkit.org/snapshot/"
        static let signet = "https://rgs.mutinynet.com/snapshot/"
        static let testnet = "https://rapidsync.lightningdevkit.org/testnet/snapshot/"
    }

    // MARK: - Push Notifications

    static let appGroupIdentifier = "group.com.stablechannels.app"

    // MARK: - Data Directory

    static var userDataDir: URL {
        if let shared = FileManager.default.containerURL(
            forSecurityApplicationGroupIdentifier: appGroupIdentifier
        ) {
            return shared.appendingPathComponent("StableChannels")
                .appendingPathComponent(defaultUserAlias)
        }
        // Fallback to Application Support if App Group is unavailable
        let appSupport = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first!
        return appSupport.appendingPathComponent("StableChannels").appendingPathComponent(defaultUserAlias)
    }
}

// MARK: - Seed Constants

enum SeedConstants {
    static let wordCount12 = 12
    static let wordCount24 = 24
    static let maxWordCount = 24
    static let clipboardClearSeconds: TimeInterval = 60
    static let defaultWordCount = 12
    static let animationDuration: TimeInterval = 0.3
    static let successDisplaySeconds: UInt64 = 1_500_000_000
}

extension Constants {
    /// The app's audit log, beside the wallet; restore's wipe leaves it in place.
    static var auditLogPath: String {
        userDataDir.appendingPathComponent("audit_log.txt").path
    }

    /// Size at which the LDK node log rotates at the next node start.
    static let ldkLogMaxBytes: UInt64 = 10 * 1024 * 1024

    /// The LDK log path in `dataDir`, moved aside first if it is full. LDK appends with no limit of its own,
    /// so this runs at each node start; one long session can still grow past the limit until the next start.
    static func preparedLdkLogPath(in dataDir: URL) -> String {
        let path = dataDir.appendingPathComponent("ldk-node.log").path
        LogFile.rotateIfFull(path, maxBytes: ldkLogMaxBytes)
        return path
    }

    /// The logs the app and the notification extension write, each with its rotated copy, filtered to
    /// those on disk. The extension writes to the app group folder, not `userDataDir`.
    static func exportableLogURLs(
        userDir: URL = userDataDir,
        groupDir: URL? = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: appGroupIdentifier)
    ) -> [URL] {
        let current = [
            userDir.appendingPathComponent("audit_log.txt"),
            userDir.appendingPathComponent("ldk-node.log")
        ] + (groupDir.map { [$0.appendingPathComponent("nse_debug.log")] } ?? [])
        let withRotated = current.flatMap { [URL(fileURLWithPath: LogFile.rotatedPath(for: $0.path)), $0] }
        return withRotated.filter { FileManager.default.fileExists(atPath: $0.path) }
    }
}
