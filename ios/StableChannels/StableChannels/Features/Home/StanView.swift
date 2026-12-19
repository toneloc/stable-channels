import SwiftUI
import UniformTypeIdentifiers

@MainActor
@Observable
final class StanSession {
    static let enabledKey = "stan_enabled"

    struct Message: Identifiable {
        let id = UUID()
        let question: String
        let text: String
        let generated: Bool
    }

    var draft = ""
    private(set) var messages: [Message] = []
    private(set) var reply: StanReply?
    private var task: Task<Void, Never>?
    var isBusy: Bool { task != nil }

    func clear() {
        task?.cancel()
        task = nil
        draft = ""
        messages.removeAll()
        reply = nil
    }

    func contactsChanged(from previous: [StanContact], to updated: [StanContact]) {
        guard let reply, reply.action == "send" else { return }
        // Keep an unfinished amount draft when adding contacts. Drop a removed or replaced recipient.
        if previous.contains(where: { $0.destination == reply.destination && !updated.contains($0) }) {
            self.reply = nil
        }
    }

    func ask(_ input: String, wallet: AppState, profile: StanProfile, refresh: Bool = false) {
        let question = input.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !isBusy, !question.isEmpty, !wallet.isAppLocked else { return }
        let request = StanRequest(question: question, context: reply?.context ?? "", profile: profile, wallet: wallet)
        if refresh {
            _ = messages.popLast()
        } else {
            draft = ""
        }
        reply = nil
        let database = wallet.databaseService
        task = Task { [weak self] in
            do {
                let answer = try await request.answer(database: database)
                guard !Task.isCancelled else { return }
                self?.reply = answer
                self?.messages.append(Message(
                    question: question,
                    text: answer.text,
                    generated: answer.generated ?? false
                ))
            } catch {
                guard !Task.isCancelled else { return }
                self?.messages.append(Message(
                    question: question,
                    text: "I couldn’t read your local wallet data. Try again after the wallet syncs.",
                    generated: false
                ))
            }
            self?.task = nil
        }
    }
}

struct StanHomeButton: View {
    let open: () -> Void

    var body: some View {
        Button(action: open) {
            HStack(spacing: 10) {
                Image(systemName: "bubble.left")
                    .foregroundStyle(Color.stablePrimary)
                Text("Ask Stan…")
                    .foregroundStyle(.secondary)
                Spacer()
                Image(systemName: "chevron.right")
                    .font(.footnote.weight(.medium))
                    .foregroundStyle(.tertiary)
            }
            .padding(.horizontal)
            .frame(minHeight: 48)
            .background(.thinMaterial, in: Capsule())
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("stan.home")
    }
}

struct StanView: View {
    @Environment(AppState.self) private var wallet
    @Environment(\.dismiss) private var dismiss
    @State private var profile = StanProfile()
    @State private var profileUnavailable = false
    @State private var sheet: Sheet?
    @State private var exporting = false
    @State private var exportFailed = false
    @FocusState private var focused: Bool
    let selectTab: (MainTabView.Tab) -> Void

    private var session: StanSession { wallet.stan }
    private enum Sheet: String, Identifiable {
        case send, receive, anyInvoice, address, buy, sell, contacts, basis
        var id: String { rawValue }
    }

    var body: some View {
        NavigationStack {
            conversation
                .safeAreaInset(edge: .bottom) { composer }
                .navigationTitle("Stan")
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button("Done") { dismiss() }
                    }
                    ToolbarItemGroup(placement: .primaryAction) {
                        Button("Contacts", systemImage: "person.crop.circle.badge.plus") { sheet = .contacts }
                            .disabled(profileUnavailable || session.isBusy)
                        Button("Clear chat", systemImage: "trash") { session.clear() }
                            .disabled(session.messages.isEmpty && session.draft.isEmpty && !session.isBusy)
                    }
                }
        }
        .task {
            do {
                profile = try StanProfile.load(in: wallet.nodeService.dataDir)
            } catch {
                profileUnavailable = true
            }
            focused = true
        }
        .sheet(item: $sheet) { sheet in
            if sheet == .contacts {
                StanContactsView(profile: $profile)
            } else if let reply = session.reply {
                walletSheet(sheet, reply: reply)
            }
        }
        .fileExporter(
            isPresented: $exporting,
            document: StanCSV(csv: session.reply?.csv ?? ""),
            contentType: .commaSeparatedText,
            defaultFilename: "Stable Channels activity.csv"
        ) { result in
            if case .failure = result { exportFailed = true }
        }
        .alert("Couldn’t save the CSV. Try again.", isPresented: $exportFailed) {}
    }

    private var conversation: some View {
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 6) {
                    if profileUnavailable {
                        Text("I couldn’t load your contacts or cost basis. Reopen Stan to try again.")
                            .foregroundStyle(.secondary)
                    } else if session.messages.isEmpty && !session.isBusy {
                        examples
                    }
                    ForEach(session.messages) { message in
                        VStack(alignment: .leading, spacing: 14) {
                            Text(verbatim: message.question)
                                .padding(.horizontal, 14)
                                .padding(.vertical, 10)
                                .background(Color.stablePrimary.opacity(0.12), in: RoundedRectangle(cornerRadius: 16))
                                .frame(maxWidth: .infinity, alignment: .trailing)
                            VStack(alignment: .leading, spacing: 5) {
                                Text(verbatim: message.text)
                                    .textSelection(.enabled)
                                if message.generated {
                                    Text("On-device AI")
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                }
                            }
                            if !message.generated, message.id == session.messages.last?.id, let reply = session.reply {
                                actions(reply)
                            }
                        }
                        .padding(.top, 12)
                        .id(message.id)
                    }
                    if session.isBusy {
                        ProgressView().id("working")
                    }
                }
                .padding()
            }
            .scrollDismissesKeyboard(.interactively)
            .onChange(of: session.messages.last?.id, initial: true) { _, id in
                if let id { proxy.scrollTo(id, anchor: .top) }
            }
            .onChange(of: session.isBusy) {
                if session.isBusy { proxy.scrollTo("working") }
            }
        }
    }

    private var examples: some View {
        VStack(alignment: .leading, spacing: 12) {
            Label("Runs on this device", systemImage: "iphone")
                .font(.subheadline)
                .foregroundStyle(.secondary)
                .padding(.bottom, 4)
            ForEach([
                "What is proof of work in Bitcoin?",
                "Create a $20 invoice", "Send $20 to a Bitcoin address",
                "How much have I sent this month?", "Show my tax report for last year",
                "Why did my payment fail?"
            ], id: \.self) { question in
                Button(question) { ask(question) }
                    .multilineTextAlignment(.leading)
                    .buttonStyle(.bordered)
            }
        }
    }

    private var composer: some View {
        @Bindable var session = session
        return HStack(alignment: .bottom, spacing: 8) {
            TextField("Ask Stan…", text: $session.draft, axis: .vertical)
                .lineLimit(1...4)
                .focused($focused)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
                .padding(.vertical, 12)
                .padding(.horizontal, 14)
                .background(Color(uiColor: .secondarySystemBackground), in: RoundedRectangle(cornerRadius: 20))
            Button {
                ask(session.draft)
            } label: {
                Image(systemName: "arrow.up.circle.fill")
                    .font(.system(size: 34))
                    .frame(width: 44, height: 44)
            }
            .accessibilityLabel("Ask Stan")
            .disabled(profileUnavailable || session.isBusy || session.draft
                .trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
        }
        .padding(.horizontal)
        .padding(.vertical, 8)
        .background(.bar)
    }

    private func ask(_ question: String) {
        focused = false
        session.ask(question, wallet: wallet, profile: profile)
    }

    @ViewBuilder
    private func actions(_ reply: StanReply) -> some View {
        if !reply.destination.isEmpty {
            Text(verbatim: reply.destination)
                .font(.system(.footnote, design: .monospaced))
                .textSelection(.enabled)
        }
        switch reply.action {
        case "send":
            open("Open Send", .send)
        case "receive":
            open("Open Receive", .receive)
        case "anyInvoice":
            open("Create invoice", .anyInvoice)
        case "address":
            open("Show receive address", .address)
        case "buy" where StabilitySurface.current.showsTradeButtons:
            open("USD → BTC", .buy)
        case "sell" where StabilitySurface.current.showsTradeButtons:
            open("BTC → USD", .sell)
        case "settings":
            Button("Open Settings") { selectTab(.settings) }.buttonStyle(.bordered)
        case "history":
            Button("Open History") { selectTab(.history) }.buttonStyle(.bordered)
        case "contacts":
            Button("Manage contacts") { sheet = .contacts }.buttonStyle(.bordered)
        case "tax":
            if !reply.review.isEmpty {
                Button("Review cost basis") { sheet = .basis }.buttonStyle(.bordered)
            }
            if !reply.csv.isEmpty {
                Button("Export CSV", systemImage: "square.and.arrow.up") { exporting = true }
                    .buttonStyle(.bordered)
            }
        default:
            EmptyView()
        }
    }

    @ViewBuilder
    private func open(_ title: String, _ destination: Sheet) -> some View {
        Button(title) { sheet = destination }
            .buttonStyle(.borderedProminent)
            .disabled(!wallet.isOnline)
        if !wallet.isOnline {
            Text("Reconnect to continue.").font(.footnote).foregroundStyle(.secondary)
        }
    }

    @ViewBuilder
    private func walletSheet(_ sheet: Sheet, reply: StanReply) -> some View {
        switch sheet {
        case .send:
            SendView(initialInput: reply.destination, prefillUSD: reply.amount)
        case .receive:
            ReceiveView(prefillUSD: reply.amount)
        case .anyInvoice:
            ReceiveView(anyAmount: true)
        case .address:
            NavigationStack {
                FundWalletView()
                    .toolbar {
                        ToolbarItem(placement: .cancellationAction) {
                            Button("Done") { self.sheet = nil }
                        }
                    }
            }
        case .buy, .sell:
            if StabilitySurface.current.showsTradeButtons {
                TradeView(action: sheet == .buy ? .buyBTC : .sellBTC, prefillAmountUSD: Double(reply.amount) ?? 0)
            }
        case .basis:
            StanBasisView(rows: reply.review, profile: $profile) {
                self.sheet = nil
                if let question = session.messages.last?.question {
                    session.ask(question, wallet: wallet, profile: profile, refresh: true)
                }
            }
        case .contacts:
            EmptyView()
        }
    }
}

private struct StanCSV: FileDocument {
    static let readableContentTypes: [UTType] = [.commaSeparatedText]
    let data: Data

    init(csv: String) {
        data = Data(csv.utf8)
    }

    init(configuration: ReadConfiguration) throws {
        guard let data = configuration.file.regularFileContents else { throw CocoaError(.fileReadCorruptFile) }
        self.data = data
    }

    func fileWrapper(configuration _: WriteConfiguration) throws -> FileWrapper {
        FileWrapper(regularFileWithContents: data)
    }
}
