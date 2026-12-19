import LDKNode
import XCTest
@testable import StableChannels

@MainActor
final class StanTests: XCTestCase {
    private let address = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"

    func testSendPrefillSurvivesRecipientEntryAndRespectsFixedRequest() {
        let model = SendFlowModel(expectedNetwork: .bitcoin)
        model.prefillUSD = "20.50"
        model.inputText = "invalid"
        model.inputText = address
        XCTAssertEqual(model.amountInputText, "20.50")
        XCTAssertEqual(model.amountUnit, .usd)
        XCTAssertNil(model.fixedAmountNotice(price: 50_000))
        model.inputText = "bitcoin:\(address)?amount=0.001"
        XCTAssertEqual(model.amountInputText, "100000")
        XCTAssertEqual(model.amountUnit, .sats)
        XCTAssertNotNil(model.fixedAmountNotice(price: 50_000))
        XCTAssertEqual(model.step, .recipient)
        model.inputText = "alex@example.org"
        XCTAssertEqual(model.amountUnit, .usd)
        XCTAssertEqual(model.amountInputText, "20.50")
        model.step = .amount
        model.amountInputText = "15.75"
        model.step = .recipient
        model.inputText = address
        XCTAssertEqual(model.amountInputText, "15.75")
        model.resetFlow()
        model.inputText = address
        XCTAssertTrue(model.amountInputText.isEmpty)
    }

    func testContactsValidateReusablePaymentDestination() throws {
        let contact = try XCTUnwrap(StanContact(name: " Alex ", destination: "alex@example.org", network: .bitcoin))
        XCTAssertEqual(contact.name, "Alex")
        XCTAssertNil(StanContact(name: "Alex 2", destination: address, network: .bitcoin))
        XCTAssertNil(StanContact(name: " ", destination: address, network: .bitcoin))
        XCTAssertNil(StanContact(name: "Alex", destination: address, network: .testnet))
        XCTAssertNil(StanContact(name: "Alex", destination: "bitcoin:\(address)?amount=1", network: .bitcoin))
        XCTAssertNil(StanContact(name: "Alex", destination: "lnbc1invalid", network: .bitcoin))
    }

    func testProfileStoresOnlySavedFieldsInWalletFolder() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        var profile = try StanProfile.load(in: dir)
        XCTAssertTrue(profile.contacts.isEmpty)
        profile.contacts = [try XCTUnwrap(StanContact(name: "Alex", destination: address, network: .bitcoin))]
        profile.basis = [StanBasis(id: 1, usd: 31.75, date: "2025-12-01")]
        try profile.save(in: dir)
        let saved = try StanProfile.load(in: dir)
        XCTAssertEqual(saved.contacts.first?.destination, address)
        XCTAssertEqual(saved.basis.first?.usd, 31.75)
        let file = dir.appendingPathComponent(StanProfile.filename)
        XCTAssertEqual(try file.resourceValues(forKeys: [.isExcludedFromBackupKey]).isExcludedFromBackup, true)
    }

    func testLedgerReadsFullLocalHistoryAndSpliceOwnership() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }
        let db = try DatabaseService(dataDir: dir)
        for _ in 0..<55 {
            try db.rawSQL.execute("""
            INSERT INTO payments (payment_type, direction, amount_msat, status)
            VALUES ('lightning', 'sent', 100000, 'completed')
            """)
        }
        try db.rawSQL.execute("""
        INSERT INTO payments (payment_type, direction, amount_msat, status)
        VALUES ('splice_out', 'sent', 200000, 'completed')
        """)
        try db.rawSQL.execute("""
        INSERT INTO splice_operations (payment_row_id, user_channel_id, channel_id, self_send)
        VALUES (last_insert_rowid(), 'test', 'test', 1)
        """)
        try db.rawSQL.execute("""
        INSERT INTO trades (channel_id, action, amount_usd, btc_price, fee_msat, status)
        VALUES ('test', 'buy', 20.25, 50000, 2500, 'accepted')
        """)
        var request = StanRequest(
            question: "How much have I sent?",
            context: "",
            profile: StanProfile(),
            wallet: AppState(networkMonitor: MockNetworkMonitor())
        )
        XCTAssertNil(request.payments)
        try request.readLedger(db.rawSQL)
        XCTAssertEqual(request.payments?.count, 56)
        XCTAssertEqual(request.payments?.last?.selfSend, true)
        XCTAssertNil(request.payments?.first?.amountUSD)
        XCTAssertEqual(request.trades?.first?.feeMsat, 2500)
        XCTAssertEqual(request.trades?.first?.amountUSD, 20.25)
        try db.rawSQL.execute("DROP TABLE trades")
        XCTAssertThrowsError(try request.readLedger(db.rawSQL))
    }

    func testLockDropsDraftAndCancelsInFlightReply() async throws {
        let suiteName = "StanTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }
        let wallet = AppState(networkMonitor: MockNetworkMonitor(), seedAccessDefaults: defaults)
        wallet.stan.ask("What is Bitcoin?", wallet: wallet, profile: StanProfile())
        XCTAssertTrue(wallet.stan.isBusy)
        wallet.stan.draft = "send $20"
        defaults.set(true, forKey: Constants.appUnlockEnabledKey)
        wallet.lock()
        await Task.yield()
        XCTAssertFalse(wallet.stan.isBusy)
        XCTAssertTrue(wallet.stan.messages.isEmpty)
        XCTAssertTrue(wallet.stan.draft.isEmpty)
        XCTAssertNil(wallet.stan.reply)
    }

    func testLocalModelDraftAndFollowUpUseSavedContact() async throws {
        let wallet = AppState(networkMonitor: MockNetworkMonitor())
        let contact = try XCTUnwrap(StanContact(name: "Alex", destination: address, network: .bitcoin))
        let profile = StanProfile(contacts: [contact])
        let first = StanRequest(question: "Send $20 to Alex", context: "", profile: profile, wallet: wallet)
        let draft = try await first.answer(database: nil)
        XCTAssertEqual(draft.action, "send")
        XCTAssertEqual(draft.amount, "20.00")
        XCTAssertEqual(draft.destination, address)
        let change = StanRequest(question: "Make that $12.50", context: draft.context, profile: profile, wallet: wallet)
        let revised = try await change.answer(database: nil)
        XCTAssertEqual(revised.destination, address)
        XCTAssertEqual(revised.amount, "12.50")
        wallet.stan.ask("Send $20 to Alex", wallet: wallet, profile: profile)
        let deadline = ContinuousClock.now + .seconds(3)
        while wallet.stan.isBusy && ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertEqual(wallet.stan.reply?.destination, address)
        wallet.stan.contactsChanged(from: profile.contacts, to: [])
        XCTAssertNil(wallet.stan.reply)
    }

    func testReceiveRoutesUseTheRightNativeScreen() async throws {
        let wallet = AppState(networkMonitor: MockNetworkMonitor())
        wallet.hasReadyChannel = true
        for (question, expected) in [
            ("Show me a receive address", "address"),
            ("Show me an invoice", "anyInvoice"),
            ("Create a $20 invoice", "receive")
        ] {
            let request = StanRequest(question: question, context: "", profile: StanProfile(), wallet: wallet)
            let answer = try await request.answer(database: nil)
            XCTAssertEqual(answer.action, expected, answer.text)
            if expected == "receive" { XCTAssertEqual(answer.amount, "20.00") }
        }
    }

    func testStayingOnlineQuestionsExplainOfflineUseWithoutShowingBalance() async throws {
        let wallet = AppState(networkMonitor: MockNetworkMonitor())
        wallet.hasCompletedInitialSync = true
        for question in ["do i have to stay online?", "do i need to stay online all the time?"] {
            let request = StanRequest(question: question, context: "", profile: StanProfile(), wallet: wallet)
            let answer = try await request.answer(database: nil)
            XCTAssertEqual(answer.action, "none", answer.text)
            XCTAssertTrue(answer.text.localizedCaseInsensitiveContains("offline"), answer.text)
            XCTAssertFalse(answer.text.localizedCaseInsensitiveContains("Total ·"), answer.text)
            XCTAssertFalse(answer.text.localizedCaseInsensitiveContains("Spendable on-chain"), answer.text)
        }
    }

    func testBundledModelExplainsProofOfWorkOffline() async throws {
        let wallet = AppState(networkMonitor: MockNetworkMonitor(initialStatus: .offline))
        let request = StanRequest(
            question: "What is proof of work in Bitcoin?",
            context: "",
            profile: StanProfile(),
            wallet: wallet
        )
        let answer = try await request.answer(database: nil)
        XCTAssertEqual(answer.generated, true, answer.text)
        XCTAssertEqual(answer.action, "none")
        XCTAssertTrue(answer.destination.isEmpty)
        XCTAssertFalse(answer.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
    }

    func testStablecoinQuestionExplainsWhatUsersHoldWithoutOpeningAWalletAction() async throws {
        let request = StanRequest(
            question: "Is Stable Channels a stablecoin?",
            context: "",
            profile: StanProfile(),
            wallet: AppState(networkMonitor: MockNetworkMonitor())
        )
        let answer = try await request.answer(database: nil)
        XCTAssertEqual(answer.action, "none", answer.text)
        XCTAssertFalse(answer.generated ?? false)
        XCTAssertTrue(answer.text.localizedCaseInsensitiveContains("hold bitcoin"), answer.text)
    }

    func testUnqualifiedSpendingWithEmptyHistoryShowsThisMonthInDollars() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }
        let db = try DatabaseService(dataDir: dir)
        let wallet = AppState(networkMonitor: MockNetworkMonitor())
        wallet.hasCompletedInitialSync = true
        let request = StanRequest(
            question: "how much have i spent",
            context: "",
            profile: StanProfile(),
            wallet: wallet
        )
        let answer = try await request.answer(database: db)
        XCTAssertEqual(answer.action, "history", answer.text)
        XCTAssertTrue(answer.text.contains("$0.00"), answer.text)
        XCTAssertTrue(answer.text.localizedCaseInsensitiveContains("this month"), answer.text)
        XCTAssertFalse(answer.text.contains("0.000 sats"), answer.text)
    }

    func testLocalModelQueriesLedgerAndRecalculatesAfterBasisEdit() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }
        let db = try DatabaseService(dataDir: dir)
        let wallet = AppState(networkMonitor: MockNetworkMonitor())
        let receipt = try db.rawSQL.executeReturningRowId("""
        INSERT INTO payments (payment_type, direction, amount_msat, status, amount_usd)
        VALUES ('lightning', 'received', 50000, 'completed', 50)
        """)
        try db.rawSQL.execute("""
        INSERT INTO payments (payment_type, direction, amount_msat, status, amount_usd)
        VALUES ('lightning', 'sent', 20000, 'completed', 20)
        """)
        let query = StanRequest(
            question: "How much have I sent this month?",
            context: "",
            profile: StanProfile(),
            wallet: wallet
        )
        let result = try await query.answer(database: db)
        XCTAssertTrue(result.text.contains("$20.00"), result.text)
        let report = StanRequest(
            question: "Calculate my taxes for this year",
            context: "",
            profile: StanProfile(),
            wallet: wallet
        )
        let answer = try await report.answer(database: db)
        XCTAssertEqual(answer.action, "tax")
        XCTAssertFalse(answer.csv.isEmpty)
        XCTAssertEqual(answer.review.first?.id, receipt)
        XCTAssertEqual(answer.review.first?.received, report.today)
        XCTAssertNil(answer.review.first?.usd)
        let profile = StanProfile(basis: [StanBasis(id: receipt, usd: 25, date: report.today)])
        let updated = StanRequest(question: report.question, context: answer.context, profile: profile, wallet: wallet)
        let revised = try await updated.answer(database: db)
        XCTAssertEqual(revised.review.first?.usd, 25)
        XCTAssertNotEqual(revised.csv, answer.csv)
    }
}
