import Foundation
import UserNotifications
import LDKNode

/// Payment handler protocol - each direction has its own handler
protocol PaymentHandler {
    var direction: PaymentDirection { get }
    func handle(
        node: LDKNode.Node,
        db: PaymentDatabase,
        priceFetcher: PriceFetcher,
        baseContent: UNMutableNotificationContent,
        mutator: NotificationContentMutator,
        completion: @escaping (UNMutableNotificationContent, Bool?) -> Void
    )
}

extension PaymentHandler {
    /// Commits an outbound payment outcome before its event is acked, so a result consumed
    /// here is never lost to history. False means leave the event for the foreground.
    func recordOutgoingOutcome(_ event: Event, node: LDKNode.Node, db: PaymentDatabase) -> Bool {
        // A trade fee is an outbound keysend; its amount matches a trade whose id was never attached.
        func keysendAmountMsat(_ paymentId: PaymentId) throws -> UInt64? {
            guard let payment = try node.payment(paymentId: paymentId),
                  payment.direction == .outbound,
                  case .spontaneous = payment.kind else { return nil }
            return payment.amountMsat
        }
        switch event {
        case .paymentSuccessful(let paymentId, _, _, let feePaidMsat, _):
            let amount: UInt64?
            do { amount = try keysendAmountMsat(paymentId) } catch { return false }
            return db.recordOutgoingPaymentSuccess(
                paymentId: "\(paymentId)",
                feeMsat: feePaidMsat,
                lookupAmountMsat: { amount }
            )
        case .paymentFailed(let paymentId, _, let reason):
            let amount: UInt64?
            do { amount = try keysendAmountMsat(paymentId) } catch { return false }
            return db.recordOutgoingPaymentFailure(
                paymentId: "\(paymentId)",
                reasonCode: LightningPaymentRecovery.reasonCode(caseName: reason.map { "\($0)" }),
                lookupAmountMsat: { amount }
            )
        default:
            return true
        }
    }
}

/// Factory to create the appropriate handler for a direction
enum PaymentHandlerFactory {
    /// `syncGate` carries the user_to_lsp chain-freshness wait context (see #243), and the
    /// lsp_splice_in wait's deadline; the other directions ignore it. `channelsAtStart` is the
    /// node's channel list before it connected, for the lsp_splice_in wait.
    static func handler(
        for direction: PaymentDirection,
        syncGate: StabilitySyncGate? = nil,
        channelsAtStart: [ChannelDetails]? = nil
    ) -> PaymentHandler {
        switch direction {
        case .lspToUser: return LSPToUserHandler()
        case .incomingPayment: return IncomingPaymentHandler()
        case .userToLsp: return UserToLSPHandler(syncGate: syncGate)
        case .lspSpliceIn: return LSPSpliceInHandler(window: syncGate, channelsAtStart: channelsAtStart)
        }
    }
}
