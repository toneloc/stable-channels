import Foundation
import LDKNode

/// Adapts LDK Node and SQLite database checks to PaymentStatusProviding.
final class LDKPaymentStatusAdapter: PaymentStatusProviding {
    private let nodeService: any NodeServiceProtocol
    private let databaseService: DatabaseService
    private let hasPendingNodePaymentCheck: () throws -> Bool

    init(
        nodeService: any NodeServiceProtocol,
        databaseService: DatabaseService,
        hasPendingNodePaymentCheck: (() throws -> Bool)? = nil
    ) {
        self.nodeService = nodeService
        self.databaseService = databaseService
        self.hasPendingNodePaymentCheck = hasPendingNodePaymentCheck ?? {
            guard let node = nodeService.node else { return false }
            return try LdkPaymentHistory.contains(node: node) {
                $0.status == .pending && $0.direction == .outbound
            }
        }
    }

    /// Only an outgoing payment in flight lowers the balance for a while. An incoming one, such as
    /// an unpaid invoice, stays pending with nothing taken from the balance.
    static func hasOutgoingInFlight(_ payments: [PaymentDetails]) -> Bool {
        payments.contains { $0.status == .pending && $0.direction == .outbound }
    }

    func hasPendingOutgoingPayments() -> Bool {
        // Unknown history cannot authorize a balance repair or another payment.
        if (try? hasPendingNodePaymentCheck()) ?? true {
            return true
        }
        return (try? databaseService.paymentRepo.hasPendingOutgoingPayment()) ?? true
    }
}

/// Adapts SQLite database queries to SpliceStatusProviding.
final class DatabaseSpliceStatusAdapter: SpliceStatusProviding {
    private let databaseService: DatabaseService

    init(databaseService: DatabaseService) {
        self.databaseService = databaseService
    }

    /// Also while the LSP's own splice is negotiated and not locked: the channel is changing under
    /// the books.
    func hasPendingSplice() -> Bool {
        let repo = databaseService.spliceRepo
        return (try? repo.hasPendingSplice() || repo.hasPendingLspSplice()) ?? true
    }
}

/// Adapts SQLite database queries to StabilitySendStatusProviding.
final class DatabaseStabilitySendStatusAdapter: StabilitySendStatusProviding {
    private let databaseService: DatabaseService

    init(databaseService: DatabaseService) {
        self.databaseService = databaseService
    }

    func hasPendingStabilitySend() -> Bool {
        databaseService.stabilityRepo.loadPendingSend() != nil
    }
}
