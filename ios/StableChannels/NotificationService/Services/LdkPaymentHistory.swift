import Foundation
import LDKNode

/// A read is complete only when LDK returns no next token. Short (even empty) pages
/// can still have successors; an interrupted scan must never look like empty history.
enum LdkPaymentHistory {
    enum ReadError: Error {
        case repeatedPageToken
        case pageLimitExceeded
    }

    static func onchain(node: LDKNode.Node) throws -> [PaymentDetails] {
        try collect(node: node) { payment in
            if case .onchain = payment.kind { return true }
            return false
        }
    }

    static func collect(
        node: LDKNode.Node,
        matching predicate: (PaymentDetails) -> Bool = { _ in true }
    ) throws -> [PaymentDetails] {
        try collect(fetchPage: { try node.listPayments(pageToken: $0) }, matching: predicate)
    }

    static func collect(
        fetchPage: (PageToken?) throws -> PaymentDetailsPage,
        matching predicate: (PaymentDetails) -> Bool = { _ in true }
    ) throws -> [PaymentDetails] {
        var payments: [PaymentDetails] = []
        _ = try scan(fetchPage: fetchPage) { page in
            payments.append(contentsOf: page.filter(predicate))
            return false
        }
        return payments
    }

    static func contains(
        node: LDKNode.Node,
        matching predicate: (PaymentDetails) -> Bool
    ) throws -> Bool {
        try scan(fetchPage: { try node.listPayments(pageToken: $0) }) { $0.contains(where: predicate) }
    }

    /// Returns true only when the visitor found what it needs. False means every page
    /// was read. A broken token sequence or an excessive scan fails conservatively.
    static func scan(
        fetchPage: (PageToken?) throws -> PaymentDetailsPage,
        maxPages: Int = 10_000,
        visit: ([PaymentDetails]) -> Bool
    ) throws -> Bool {
        var token: PageToken?
        var seenTokens = Set<String>()
        for _ in 0..<maxPages {
            try Task<Never, Never>.checkCancellation()
            let page = try fetchPage(token)
            if visit(page.payments) { return true }
            guard let next = page.nextPageToken else { return false }
            guard seenTokens.insert(String(describing: next)).inserted else {
                throw ReadError.repeatedPageToken
            }
            token = next
        }
        throw ReadError.pageLimitExceeded
    }
}
