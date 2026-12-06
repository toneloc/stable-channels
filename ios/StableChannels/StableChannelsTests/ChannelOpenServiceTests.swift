import LDKNode
import XCTest
@testable import StableChannels

@MainActor
private final class FakeOpener: ChannelOpening {
    struct Call: Equatable {
        let pubkey: String
        let address: String
    }

    var calls: [Call] = []
    var result: Result<String, Error> = .success("u1")
    var suspendOnCall = false

    private var gate: CheckedContinuation<Void, Never>?
    private var entered: CheckedContinuation<Void, Never>?

    func waitUntilEntered() async {
        if gate != nil { return }
        await withCheckedContinuation { entered = $0 }
    }

    func release() {
        gate?.resume()
        gate = nil
    }

    func connectAndOpenChannelWithAll(pubkey: String, address: String) async throws -> String {
        calls.append(Call(pubkey: pubkey, address: address))
        if suspendOnCall {
            await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
                gate = continuation
                entered?.resume()
                entered = nil
            }
        }
        return try result.get()
    }
}

@MainActor
final class ChannelOpenServiceTests: XCTestCase {
    private let lsp = LSPConfig(
        alias: "Test LSP",
        pubkey: "02" + String(repeating: "1", count: 64),
        address: "127.0.0.1:9735",
        token: nil
    )

    func testOfferOpenCallsTheNodeOnceAndStarts() async {
        let opener = FakeOpener()
        let service = ChannelOpenService(opener: opener, log: { _, _ in })

        let outcome = await service.open(lsp: lsp, decision: .offerOpen(spendableSats: 50_000))

        XCTAssertEqual(outcome, .started(userChannelId: "u1"))
        XCTAssertEqual(opener.calls, [FakeOpener.Call(pubkey: lsp.pubkey, address: lsp.address)])
    }

    func testConcurrentOpensCallTheNodeOnce() async {
        let opener = FakeOpener()
        opener.suspendOnCall = true
        let service = ChannelOpenService(opener: opener, log: { _, _ in })

        let first = Task {
            await service.open(lsp: lsp, decision: .offerOpen(spendableSats: 50_000))
        }
        await opener.waitUntilEntered()

        let second = await service.open(lsp: lsp, decision: .offerOpen(spendableSats: 50_000))
        XCTAssertEqual(second, .alreadySubmitting)

        opener.release()
        let firstOutcome = await first.value
        XCTAssertEqual(firstOutcome, .started(userChannelId: "u1"))
        XCTAssertEqual(opener.calls.count, 1)
    }

    func testOtherDecisionsNeverCallTheNode() async {
        let opener = FakeOpener()
        let service = ChannelOpenService(opener: opener, log: { _, _ in })

        let moveOutcome = await service.open(lsp: lsp, decision: .offerMove)
        let noFundsOutcome = await service.open(lsp: lsp, decision: .none(.noFunds))

        XCTAssertEqual(moveOutcome, .notAllowed(.channelExists))
        XCTAssertEqual(noFundsOutcome, .notAllowed(.noFunds))
        XCTAssertTrue(opener.calls.isEmpty)
    }

    func testInsufficientFundsIsTypedAndReleasesTheGuard() async {
        let opener = FakeOpener()
        opener.result = .failure(ChannelOpenFailure.insufficientFunds)
        let service = ChannelOpenService(opener: opener, log: { _, _ in })

        let outcome = await service.open(lsp: lsp, decision: .offerOpen(spendableSats: 50_000))

        XCTAssertEqual(outcome, .failed(.insufficientFunds))
        XCTAssertFalse(service.isSubmitting)
    }

    func testConnectionFailureMeansLspUnreachable() async {
        let opener = FakeOpener()
        opener.result = .failure(ChannelOpenFailure.lspUnreachable)
        let service = ChannelOpenService(opener: opener, log: { _, _ in })

        let outcome = await service.open(lsp: lsp, decision: .offerOpen(spendableSats: 50_000))

        XCTAssertEqual(outcome, .failed(.lspUnreachable))
    }

    func testUntypedErrorsUseTheWalletCopy() async {
        let opener = FakeOpener()
        let error = NodeError.ChannelCreationFailed(message: "")
        opener.result = .failure(error)
        let service = ChannelOpenService(opener: opener, log: { _, _ in })

        let outcome = await service.open(lsp: lsp, decision: .offerOpen(spendableSats: 50_000))

        let expected = WalletErrorMessages.operation(error, fallback: ChannelOpenFailure.fallbackMessage)
        XCTAssertEqual(outcome, .failed(.refused(expected)))
    }

    func testEachOutcomeIsAudited() async {
        var events: [String] = []
        let opener = FakeOpener()
        let service = ChannelOpenService(opener: opener, log: { event, _ in events.append(event) })

        _ = await service.open(lsp: lsp, decision: .offerOpen(spendableSats: 50_000))
        _ = await service.open(lsp: lsp, decision: .none(.noFunds))
        opener.result = .failure(ChannelOpenFailure.lspUnreachable)
        _ = await service.open(lsp: lsp, decision: .offerOpen(spendableSats: 50_000))

        XCTAssertEqual(events, ["CHANNEL_OPEN_STARTED", "CHANNEL_OPEN_REFUSED", "CHANNEL_OPEN_FAILED"])
    }

    /// The node adapter turns the LDK errors the use case acts on into `ChannelOpenFailure`.
    func testTheAdapterTypesTheLdkErrorsItCanActOn() {
        XCTAssertEqual(ChannelOpenFailure(NodeError.InsufficientFunds(message: "")), .insufficientFunds)
        XCTAssertEqual(ChannelOpenFailure(NodeError.ConnectionFailed(message: "")), .lspUnreachable)
        XCTAssertNil(ChannelOpenFailure(NodeError.ChannelCreationFailed(message: "")))
    }
}
