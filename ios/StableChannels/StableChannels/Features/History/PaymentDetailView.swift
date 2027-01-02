import SwiftUI

struct PaymentDetailView: View {
    let paymentId: Int64
    let displayPrice: Double
    @Environment(\.dismiss) private var dismiss
    @Environment(AppState.self) private var appState
    @State private var payment: PaymentRecord?
    @State private var loadError: Bool = false

    var body: some View {
        NavigationStack {
            Group {
                if let payment {
                    paymentList(payment)
                } else if loadError {
                    ContentUnavailableView(
                        String(localized: "payment_detail_error_title", defaultValue: "Error"),
                        systemImage: "exclamationmark.triangle",
                        description: Text(String(
                            localized: "payment_detail_error_desc",
                            defaultValue: "Could not load payment details."
                        ))
                    )
                } else {
                    ProgressView()
                }
            }
            .navigationTitle(String(localized: "title_payment_detail", defaultValue: "Payment Detail"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(String(localized: "button_done", defaultValue: "Done")) { dismiss() }
                }
            }
            .task {
                await loadPayment()
            }
            .onChange(of: appState.confirmationUpdateEpoch) { _, _ in
                Task { await loadPayment() }
            }
        }
    }

    @MainActor
    private func loadPayment() async {
        do {
            payment = try appState.paymentQueries.payment(byId: paymentId)
            loadError = false
        } catch {
            loadError = true
        }
    }

    private func paymentList(_ payment: PaymentRecord) -> some View {
        List {
            Section(String(localized: "section_payment_details", defaultValue: "Payment Details")) {
                DetailRow(String(localized: "label_direction", defaultValue: "Direction"), payment.directionLabel)
                DetailRow(
                    String(localized: "label_type", defaultValue: "Type"),
                    PaymentTypeLabel.text(for: payment.paymentType)
                )
                DetailRow(
                    String(localized: "label_amount", defaultValue: "Amount"),
                    "\(payment.amountSats.btcSpacedFormatted) BTC"
                )
                if let usd = payment.displayUSD(fallbackPrice: displayPrice) {
                    DetailRow(String(localized: "label_usd_value", defaultValue: "USD Value"), usd.usdFormatted)
                }
                if let price = payment.btcPrice {
                    DetailRow(String(localized: "label_btc_price", defaultValue: "BTC Price"), price.usdFormatted)
                }
                if payment.feeMsat > 0 {
                    DetailRow(
                        String(localized: "label_fee", defaultValue: "Fee"),
                        "\((payment.feeMsat / 1000).btcSpacedFormatted) BTC"
                    )
                }
                DetailRow(String(localized: "label_status", defaultValue: "Status"), payment.historyStatus.label)
                if payment.shouldShowConfirmationProgress {
                    confirmationProgressRow(for: payment)
                } else if payment.confirmations > 0 {
                    DetailRow(
                        String(localized: "label_confirmations", defaultValue: "Confirmations"),
                        "\(payment.confirmations)"
                    )
                }
            }

            Section(String(localized: "section_metadata", defaultValue: "Metadata")) {
                DetailRow(String(localized: "label_date", defaultValue: "Date"), payment.date.formatted())
                if let pId = payment.paymentId {
                    DetailRow(String(localized: "label_payment_id", defaultValue: "Payment ID"), pId)
                }
                if let txid = payment.txid {
                    DetailRow(String(localized: "label_txid", defaultValue: "TXID"), txid)
                    if let url = Constants.txExplorerLink(for: txid) {
                        Link(destination: url) {
                            HStack(spacing: 4) {
                                Text(String(localized: "view_on_explorer", defaultValue: "View on explorer"))
                                Image(systemName: "arrow.up.right.square")
                            }
                            .font(.caption)
                        }
                    }
                }
                if let address = payment.address {
                    DetailRow(String(localized: "label_address", defaultValue: "Address"), address)
                }
            }
        }
    }

    @ViewBuilder
    private func confirmationProgressRow(for payment: PaymentRecord) -> some View {
        let progress = payment.confirmationProgress
        let color = payment.historyStatus.tone.color
        HStack {
            Text(String(localized: "label_confirmations", defaultValue: "Confirmations"))
                .foregroundStyle(.secondary)
            Spacer()
            if progress.isComplete {
                Label(progress.label, systemImage: "checkmark.circle.fill")
                    .foregroundStyle(color)
                    .font(.subheadline)
            } else {
                HStack(spacing: 8) {
                    Text("\(progress.display)/\(progress.required)")
                        .font(.subheadline)
                    ProgressView(value: Double(progress.display), total: Double(progress.required))
                        .frame(width: 60)
                        .tint(color)
                }
            }
        }
    }
}

#Preview {
    PaymentDetailView(paymentId: 0, displayPrice: 0)
        .environment(AppState())
}
