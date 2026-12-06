import Foundation
import LDKNode

protocol ChannelOpening: AnyObject {
    /// Connects to the LSP and opens a channel with all spendable on-chain funds; returns the user channel id.
    func connectAndOpenChannelWithAll(pubkey: String, address: String) async throws -> String
}

enum ChannelOpenFailure: Equatable {
    case insufficientFunds, lspUnreachable, refused(String)

    static let fallbackMessage = "The account could not be opened. Nothing was spent. Try again."

    static func from(_ error: Error) -> ChannelOpenFailure {
        if let nodeError = error as? NodeError {
            switch nodeError {
            case .InsufficientFunds:
                return .insufficientFunds
            case .ConnectionFailed:
                return .lspUnreachable
            default:
                break
            }
        }
        return .refused(WalletErrorMessages.operation(error, fallback: fallbackMessage))
    }
}

enum ChannelOpenOutcome: Equatable {
    case started(userChannelId: String)
    case notAllowed(ChannelOpenPolicy.Reason)
    case alreadySubmitting
    case failed(ChannelOpenFailure)
}

@MainActor @Observable
final class ChannelOpenService {
    private let opener: any ChannelOpening
    private let log: (String, [String: Any]) -> Void
    private(set) var isSubmitting = false

    init(opener: any ChannelOpening, log: @escaping (String, [String: Any]) -> Void = AuditService.log) {
        self.opener = opener
        self.log = log
    }

    func open(lsp: LSPConfig, decision: ChannelOpenPolicy.Decision) async -> ChannelOpenOutcome {
        switch decision {
        case .offerOpen:
            break
        case .offerMove:
            log("CHANNEL_OPEN_REFUSED", ["reason": "channelExists"])
            return .notAllowed(.channelExists)
        case let .none(reason):
            log("CHANNEL_OPEN_REFUSED", ["reason": "\(reason)"])
            return .notAllowed(reason)
        }

        if isSubmitting {
            return .alreadySubmitting
        }

        isSubmitting = true
        defer { isSubmitting = false }

        do {
            let userChannelId = try await opener.connectAndOpenChannelWithAll(
                pubkey: lsp.pubkey,
                address: lsp.address
            )
            log("CHANNEL_OPEN_STARTED", ["user_channel_id": userChannelId])
            return .started(userChannelId: userChannelId)
        } catch {
            let failure = ChannelOpenFailure.from(error)
            log("CHANNEL_OPEN_FAILED", ["error": "\(error)"])
            return .failed(failure)
        }
    }
}
