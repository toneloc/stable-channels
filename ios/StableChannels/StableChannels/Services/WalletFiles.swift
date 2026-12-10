import Foundation

/// The seed files that mean a wallet folder already holds a wallet: the recovery phrase, or the raw
/// seed of wallets made before phrases.
enum WalletFiles {
    static func exist(in walletDir: URL, fileManager: FileManager = .default) -> Bool {
        ["keys_seed", "seed_phrase"].contains {
            fileManager.fileExists(atPath: walletDir.appendingPathComponent($0).path)
        }
    }

    /// Whether the app's own wallet folder already holds a wallet.
    static var existInAppWallet: Bool {
        exist(in: NodeService.shared.dataDir)
    }

    /// The folder wallets were kept in before the App Group one.
    static let legacyDir = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        .appendingPathComponent("StableChannels").appendingPathComponent("user")

    /// A wallet from before the App Group folder that the next start moves: its seed is in `legacyDir`
    /// and `walletDir` has none.
    static func awaitMove(from legacyDir: URL, to walletDir: URL, fileManager: FileManager = .default) -> Bool {
        fileManager.fileExists(atPath: legacyDir.appendingPathComponent("keys_seed").path)
            && !fileManager.fileExists(atPath: walletDir.appendingPathComponent("keys_seed").path)
    }

    /// At launch, before the wallet starts: one in the app's folder, or one the start is about to move there.
    static var existAtLaunch: Bool {
        existInAppWallet || awaitMove(from: legacyDir, to: NodeService.shared.dataDir)
    }
}
