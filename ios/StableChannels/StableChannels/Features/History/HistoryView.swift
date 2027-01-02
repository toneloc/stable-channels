import SwiftUI

struct HistoryView: View {
    @Environment(AppState.self) private var appState
    @State private var history = HistoryContent()
    @State private var selectedSegment = StabilitySurface.current.initialHistorySegment
    @State private var selectedTrade: TradeRecord?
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
        let rowLimit = 50
        history.reload(
            loadTrades: { try appState.paymentQueries.recentTrades(limit: rowLimit) },
            loadPayments: { try appState.paymentQueries.historyPayments(limit: rowLimit) }
        )
    }
}

// MARK: - Row Views

struct TradeRowView: View {
    let trade: TradeRecord

    private var isBuy: Bool { trade.tradeAction == .buyBTC }

    var body: some View {
        HStack {
            Image(systemName: isBuy ? "arrow.up.right.circle.fill" : "arrow.down.right.circle.fill")
                .foregroundStyle(isBuy ? .orange : .purple)
                .font(.title3)

            VStack(alignment: .leading, spacing: 2) {
                Text(trade.actionLabel)
                    .fontWeight(.medium)
                Text(trade.date, style: .relative)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            Spacer()

            VStack(alignment: .trailing, spacing: 2) {
                Text(trade.amountUSD.usdFormatted)
                    .fontWeight(.medium)
                trade.historyStatus.rowLabel
            }
        }
        .padding(.vertical, 4)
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
                Text(payment.directionLabel)
                    .fontWeight(.medium)
                Text(PaymentTypeLabel.text(for: payment.paymentType))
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
                payment.historyStatus.rowLabel
            }
        }
        .padding(.vertical, 4)
    }
}

private extension HistoryStatus {
    var rowLabel: some View {
        Text(label).font(.caption).foregroundStyle(tone.color)
    }
}

extension HistoryStatus.Tone {
    var color: Color {
        switch self {
        case .done: .green
        case .waiting: .orange
        case .confirming: .blue
        case .failed: .red
        case .unknown: .secondary
        }
    }
}

#Preview {
    HistoryView()
        .environment(AppState())
        .environment(PaymentDetailCoordinator())
}
