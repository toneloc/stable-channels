import SwiftUI

struct HistoryView: View {
    @Environment(AppState.self) private var appState
    @State private var history = HistoryContent()
    @State private var selectedSegment = StabilitySurface.current.initialHistorySegment
    @State private var selectedTrade: TradeRecord?
    @State private var showExportSheet = false
    @State private var refreshTask: Task<Void, Never>?
    @Environment(PaymentDetailCoordinator.self) private var paymentCoordinator

    var body: some View {
        NavigationStack {
            VStack(spacing: 0) {
                if StabilitySurface.current.showsOrders {
                    // Segment picker
                    Picker(String(localized: "picker_history", defaultValue: "History"), selection: $selectedSegment) {
                        Text(String(localized: "segment_trades", defaultValue: "Orders")).tag(HistorySegment.orders)
                        Text(String(localized: "segment_payments", defaultValue: "Payments"))
                            .tag(HistorySegment.payments)
                    }
                    .pickerStyle(.segmented)
                    .padding()
                    .onChange(of: paymentCoordinator.paymentId) { _, newValue in
                        if newValue != nil {
                            selectedSegment = .payments
                        }
                    }
                }

                if let refreshError = history.errorMessage {
                    Text(refreshError)
                        .font(.caption)
                        .foregroundStyle(.red)
                        .multilineTextAlignment(.center)
                        .frame(maxWidth: .infinity)
                        .padding(.horizontal)
                        .padding(.bottom, 8)
                }

                // List
                List {
                    if selectedSegment == .orders {
                        tradesList
                    } else {
                        paymentsList
                    }
                }
                .listStyle(.plain)
                .scrollBounceBehavior(.always)
                .overlay {
                    Group {
                        if selectedSegment == .orders && trades.isEmpty {
                            ContentUnavailableView(
                                String(localized: "empty_trades_title", defaultValue: "No Trades"),
                                systemImage: "arrow.left.arrow.right",
                                description: Text(String(
                                    localized: "empty_trades_desc",
                                    defaultValue: "Convert BTC to see orders here."
                                ))
                            )
                        } else if selectedSegment == .payments && payments.isEmpty {
                            ContentUnavailableView(
                                String(localized: "empty_payments_title", defaultValue: "No Payments"),
                                systemImage: "bolt.fill",
                                description: Text(String(
                                    localized: "empty_payments_desc",
                                    defaultValue: "Send or receive payments to see history here."
                                ))
                            )
                        }
                    }
                    // Let pull-to-refresh drags reach the empty List underneath.
                    .allowsHitTesting(false)
                }
            }
            .navigationTitle(String(localized: "title_history", defaultValue: "History"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button {
                        showExportSheet = true
                    } label: {
                        Image(systemName: "square.and.arrow.up")
                    }
                    .accessibilityLabel(String(localized: "export_history", defaultValue: "Export History"))
                }
            }
            .onAppear {
                loadHistory()
            }
            .onDisappear {
                refreshTask?.cancel()
            }
            .onChange(of: appState.confirmationUpdateEpoch) { _, _ in
                loadHistory()
            }
            .onChange(of: appState.confirmationRefreshResultVersion) { _, _ in
                history.apply(refreshResult: appState.confirmationRefreshResult)
            }
            .onChange(of: selectedSegment) { _, _ in
                history.clearErrors()
                loadHistory()
            }
            .onChange(of: appState.paymentFlash) { _, isFlashing in
                if isFlashing {
                    loadHistory()
                }
            }
            .refreshable {
                await refreshHistory()
            }
            .sheet(item: $selectedTrade) { trade in
                TradeDetailView(trade: trade)
            }
            .sheet(isPresented: $showExportSheet) {
                HistoryExportSheet()
            }
        }
    }

    private var historyDisplayPrice: Double {
        appState.spotOrBookedPrice
    }

    private var trades: [TradeRecord] { history.trades }
    private var payments: [PaymentRecord] { history.payments }

    // MARK: - Trades List

    private var tradesList: some View {
        ForEach(trades) { trade in
            Button { selectedTrade = trade } label: {
                TradeRowView(trade: trade)
            }
            .tint(.primary)
        }
    }

    // MARK: - Payments List

    private var paymentsList: some View {
        ForEach(payments) { payment in
            Button { paymentCoordinator.open(payment) } label: {
                PaymentRowView(payment: payment, displayPrice: historyDisplayPrice)
            }
            .tint(.primary)
        }
    }

    /// Waits for a fresh confirmation check before reloading, so the spinner stays up until done.
    private func refreshHistory() async {
        guard refreshTask == nil else { return }
        let task = Task { await performRefreshHistory() }
        refreshTask = task
        await withTaskCancellationHandler {
            await task.value
        } onCancel: {
            task.cancel()
        }
        refreshTask = nil
    }

    private func performRefreshHistory() async {
        await appState.userInitiatedRefresh()
        do {
            let result = try await appState.refreshPaymentConfirmations()
            history.apply(refreshResult: result)
        } catch is CancellationError {
            return // Only thrown on cancellation (the view went away).
        } catch {
            history.networkError = error.localizedDescription
        }
        loadHistory()
    }

    private func loadHistory() {
        history.reload(
            loadTrades: { try appState.paymentQueries.recentTrades(limit: 50) },
            loadPayments: { try appState.paymentQueries.recentPayments(limit: 50) }
        )
    }
}

/// Keeps the last good snapshot and independent network/database errors.
struct HistoryContent {
    private(set) var trades: [TradeRecord] = []
    private(set) var payments: [PaymentRecord] = []
    var networkError: String?
    private(set) var loadError: String?
    var errorMessage: String? { loadError ?? networkError }

    /// Every result replaces the network error; only a clean result clears it.
    mutating func apply(refreshResult: ConfirmationRefreshResult?) {
        networkError = refreshResult?.errorMessage
    }

    mutating func clearErrors() {
        networkError = nil
        loadError = nil
    }

    mutating func reload(
        loadTrades: () throws -> [TradeRecord],
        loadPayments: () throws -> [PaymentRecord]
    ) {
        do {
            let newTrades = try loadTrades()
            let newPayments = try loadPayments()
            trades = newTrades
            payments = newPayments
            loadError = nil
        } catch {
            loadError = ConfirmationRefreshResult.databaseUnavailable.errorMessage
        }
    }
}

// MARK: - Row Views

struct TradeRowView: View {
    let trade: TradeRecord

    private var isBuy: Bool { trade.action == "buy" }

    var body: some View {
        HStack {
            Image(systemName: isBuy ? "arrow.up.right.circle.fill" : "arrow.down.right.circle.fill")
                .foregroundStyle(isBuy ? .orange : .purple)
                .font(.title3)

            VStack(alignment: .leading, spacing: 2) {
                Text(isBuy
                    ? String(localized: "trade_buy_btc", defaultValue: "USD → BTC")
                    : String(localized: "trade_sell_btc", defaultValue: "BTC → USD"))
                    .fontWeight(.medium)
                Text(trade.date, style: .relative)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            Spacer()

            VStack(alignment: .trailing, spacing: 2) {
                Text(String(format: "$%.2f", trade.amountUSD))
                    .fontWeight(.medium)
                Text(trade.status.capitalized)
                    .font(.caption)
                    .foregroundStyle(statusColor)
            }
        }
        .padding(.vertical, 4)
    }

    private var statusColor: Color {
        switch trade.status {
        case "completed": return .green
        case "pending": return .orange
        case "failed": return .red
        default: return .secondary
        }
    }
}

struct PaymentRowView: View {
    let payment: PaymentRecord
    let displayPrice: Double

    var body: some View {
        HStack {
            Image(systemName: payment.isIncoming ? "arrow.down.circle.fill" : "arrow.up.circle.fill")
                .foregroundStyle(payment.isIncoming ? .green : .blue)
                .font(.title3)

            VStack(alignment: .leading, spacing: 2) {
                Text(payment.isIncoming
                    ? String(localized: "payment_received", defaultValue: "Received")
                    : String(localized: "payment_sent", defaultValue: "Sent"))
                    .fontWeight(.medium)
                Text(paymentTypeLabel)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            Spacer()

            VStack(alignment: .trailing, spacing: 2) {
                if let usd = payment.displayUSD(fallbackPrice: displayPrice) {
                    Text(usd.usdFormatted)
                        .fontWeight(.medium)
                } else {
                    Text("\(payment.amountSats.btcSpacedFormatted) BTC")
                        .fontWeight(.medium)
                }
                Text(statusLabel)
                    .font(.caption)
                    .foregroundStyle(statusColor)
            }
        }
        .padding(.vertical, 4)
    }

    private var paymentTypeLabel: String {
        PaymentTypeLabel.text(for: payment.paymentType)
    }

    private var statusLabel: String {
        if payment.shouldShowConfirmationProgress {
            return payment.confirmationProgress.label
        }
        // 'expired' is a DB-level state (splice initiation swept by the
        // no-txid timeout, still recoverable by a late negotiation); to the
        // user it is indistinguishable from a failed splice.
        if payment.status == "expired" {
            return "failed".capitalized
        }
        return payment.status.capitalized
    }

    private var statusColor: Color {
        if payment.shouldShowConfirmationProgress {
            let progress = payment.confirmationProgress
            if progress.isComplete {
                return .green
            } else if progress.raw > 0 {
                return .blue
            } else {
                return .orange
            }
        }
        switch payment.status {
        case "completed": return .green
        case "pending": return .orange
        case "failed", "expired": return .red
        default: return .secondary
        }
    }
}

private extension PaymentRecord {
    var shouldPreferUSDDisplay: Bool {
        switch paymentType {
        case SplicePaymentType.spliceIn.rawValue, SplicePaymentType.spliceOut.rawValue, "onchain", "channel_close":
            return true
        default:
            return false
        }
    }

    func displayUSD(fallbackPrice: Double) -> Double? {
        if let amountUSD {
            return amountUSD
        }
        guard shouldPreferUSDDisplay else { return nil }
        let price = (btcPrice ?? 0) > 0 ? (btcPrice ?? 0) : fallbackPrice
        guard price > 0 else { return nil }
        return BitcoinUnits.usd(sats: amountSats, price: price)
    }
}

private struct HistoryExportSheet: View {
    @Environment(AppState.self) private var appState
    @Environment(\.dismiss) private var dismiss
    @State private var selectedFormat: HistoryExportFormat = .csv
    @State private var selectedFilter: HistoryDateFilter = .last30Days
    @State private var customStart = Calendar.current.date(byAdding: .day, value: -30, to: Date()) ?? Date()
    @State private var customEnd = Date()
    @State private var errorMessage: String?

    var body: some View {
        NavigationStack {
            Form {
                Section(String(localized: "export_format_section", defaultValue: "Format")) {
                    Picker(String(localized: "export_format", defaultValue: "Format"), selection: $selectedFormat) {
                        ForEach(HistoryExportFormat.allCases) { format in
                            Text(format.title).tag(format)
                        }
                    }
                    .pickerStyle(.segmented)
                }

                Section(String(localized: "export_date_range_section", defaultValue: "Date Range")) {
                    Picker(String(localized: "export_date_range", defaultValue: "Range"), selection: $selectedFilter) {
                        ForEach(HistoryDateFilter.allCases) { filter in
                            Text(filter.title).tag(filter)
                        }
                    }
                    .pickerStyle(.inline)

                    if selectedFilter == .custom {
                        DatePicker(
                            String(localized: "export_from", defaultValue: "From"),
                            selection: $customStart,
                            displayedComponents: .date
                        )
                        DatePicker(
                            String(localized: "export_to", defaultValue: "To"),
                            selection: $customEnd,
                            displayedComponents: .date
                        )
                    }
                }

                if let errorMessage {
                    Section {
                        Text(errorMessage)
                            .foregroundStyle(.red)
                            .font(.caption)
                    }
                }

                Section {
                    Button {
                        performExport()
                    } label: {
                        HStack {
                            Spacer()
                            Text("Share \(selectedFormat.title)")
                                .fontWeight(.semibold)
                            Spacer()
                        }
                    }
                }
            }
            .navigationTitle(String(localized: "export_history", defaultValue: "Export History"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(String(localized: "button_cancel", defaultValue: "Cancel")) {
                        dismiss()
                    }
                }
            }
        }
    }

    private func performExport() {
        if selectedFilter == .custom && customStart > customEnd {
            errorMessage = "Start date must be on or before end date."
            return
        }
        let (startTs, endTs) = HistoryExporter.resolveDateBounds(
            filter: selectedFilter,
            customStart: customStart,
            customEnd: customEnd
        )
        do {
            let trades = StabilitySurface.current.showsOrders
                ? try appState.paymentQueries.trades(from: startTs, to: endTs)
                : []
            let payments = try appState.paymentQueries.payments(from: startTs, to: endTs)
            let entries = HistoryExporter.buildEntries(trades: trades, payments: payments)
            if entries.isEmpty {
                errorMessage = "No activity found for the selected date range."
                return
            }
            let content = try HistoryExporter.encode(entries, format: selectedFormat)
            let fileURL = FileManager.default.temporaryDirectory
                .appendingPathComponent("stable-channels-history.\(selectedFormat.fileExtension)")
            try content.write(to: fileURL, atomically: true, encoding: .utf8)
            dismiss()
            DispatchQueue.main.async {
                ShareSheetPresenter.present(items: [fileURL])
            }
        } catch {
            errorMessage = error.localizedDescription
        }
    }
}

#Preview {
    HistoryView()
        .environment(AppState())
        .environment(PaymentDetailCoordinator())
}
