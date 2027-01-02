import SwiftUI

struct TradeDetailView: View {
    let trade: TradeRecord
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            List {
                Section(String(localized: "section_trade_details", defaultValue: "Order Details")) {
                    DetailRow(String(localized: "label_action", defaultValue: "Action"), trade.actionLabel)
                    DetailRow(
                        String(localized: "label_amount_usd", defaultValue: "Amount (USD)"),
                        trade.amountUSD.usdFormatted
                    )
                    DetailRow(
                        String(localized: "label_amount_btc", defaultValue: "Amount (BTC)"),
                        Bitcoin.fromBTC(trade.amountBTC).formatted
                    )
                    DetailRow(
                        String(localized: "label_btc_price", defaultValue: "BTC Price"),
                        trade.btcPrice.usdFormatted
                    )
                    DetailRow(String(localized: "label_fee", defaultValue: "Fee"), trade.feeUSD.usdFormatted)
                    DetailRow(String(localized: "label_status", defaultValue: "Status"), trade.historyStatus.label)
                }

                Section(String(localized: "section_metadata", defaultValue: "Metadata")) {
                    DetailRow(String(localized: "label_date", defaultValue: "Date"), trade.date.formatted())
                    if let paymentId = trade.paymentId {
                        DetailRow(String(localized: "label_payment_id", defaultValue: "Order ID"), paymentId)
                    }
                }
            }
            .navigationTitle(String(localized: "title_trade_detail", defaultValue: "Order Detail"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(String(localized: "button_done", defaultValue: "Done")) { dismiss() }
                }
            }
        }
    }
}
