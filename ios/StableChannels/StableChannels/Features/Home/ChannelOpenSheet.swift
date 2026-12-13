import SwiftUI

/// Review and confirm opening an account with the whole on-chain balance.
struct ChannelOpenSheet: View {
    @Environment(AppState.self) private var appState
    @Environment(\.dismiss) private var dismiss
    @State private var model: ChannelOpenSheetModel
    private let showBTC: Bool

    init(model: ChannelOpenSheetModel, showBTC: Bool) {
        _model = State(initialValue: model)
        self.showBTC = showBTC
    }

    private var title: String {
        String(localized: "channel_open_title", defaultValue: "Open account")
    }

    private var notes: [String] {
        [
            String(
                localized: "channel_open_note_all_funds",
                defaultValue: "This uses all of your onchain bitcoin. It can't be sped up, and can be cancelled only if its transaction doesn't reach the network."
            ),
            String(
                localized: "channel_open_note_close_app",
                defaultValue: "You can close the app while the opening transaction confirms. Check Home for progress when you return."
            ),
            StabilitySurface.current.showsStablePosition
                ? String(
                    localized: "channel_open_note_receive",
                    defaultValue: "Once the account opens, you can send over Lightning. Receiving payments and using BTC → USD may take longer to become available."
                )
                : String(
                    localized: "channel_open_note_receive_only",
                    defaultValue: "Once the account opens, you can send over Lightning. Receiving payments may take longer to become available."
                )
        ]
    }

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    VStack(spacing: 10) {
                        row(
                            String(localized: "channel_open_from", defaultValue: "From Onchain Account"),
                            model.quote?.amountSats
                        )
                        Divider()
                        row(
                            String(localized: "channel_open_fee", defaultValue: "Estimated network fee"),
                            model.quote?.feeSats
                        )
                        Divider()
                        row(
                            String(localized: "channel_open_to", defaultValue: "To Lightning Account"),
                            model.quote?.amountAfterFee
                        )
                        Divider()
                        row(
                            String(localized: "channel_open_ready_in", defaultValue: "Ready in"),
                            text: String(
                                localized: "channel_open_ready_in_value",
                                defaultValue: "Usually under an hour."
                            )
                        )
                    }
                    .sendCard()

                    ForEach(notes, id: \.self) { note in
                        Text(note)
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    }
                    if let warning = model.feeWarning {
                        Text(warning)
                            .font(.footnote)
                            .foregroundStyle(.orange)
                    }
                    if let message = model.message {
                        SendErrorBanner(message: message)
                    }

                    Button {
                        Task { await model.confirm() }
                    } label: {
                        Group {
                            if model.isOpening {
                                ProgressView()
                            } else {
                                Text(title)
                            }
                        }
                        .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.large)
                    .disabled(!model.canConfirm)
                }
                .padding()
            }
            .navigationTitle(title)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    // While opening this only closes the sheet: the saved open goes on and Home shows it.
                    Button(model.isOpening
                        ? String(localized: "button_close", defaultValue: "Close")
                        : String(localized: "button_cancel", defaultValue: "Cancel")) { dismiss() }
                }
            }
        }
        .task { await model.load() }
        .onChange(of: model.isDone) {
            if model.isDone { dismiss() }
        }
    }

    private func row(_ label: String, _ sats: UInt64?) -> some View {
        row(label, text: sats.map {
            HomeOnchainRows.amountText(sats: $0, btcPrice: appState.btcPrice, showBTC: showBTC)
        } ?? "\u{2014}")
    }

    private func row(_ label: String, text: String) -> some View {
        HStack {
            Text(label)
                .foregroundStyle(.secondary)
            Spacer()
            Text(text)
        }
        .font(.subheadline)
    }
}
