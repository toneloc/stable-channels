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
}
