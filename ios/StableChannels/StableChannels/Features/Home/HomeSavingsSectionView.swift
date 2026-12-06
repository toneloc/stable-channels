import SwiftUI

struct HomeSavingsSectionView: View {
    @Environment(AppState.self) private var appState
    let card: HomeOnchainCard
    let showBTC: Bool

    @State private var isExpanded = false
    @State private var showOpenSheet = false
    @State private var confirmCancelOpen = false

    private var onchainUSD: Double {
        appState.btcPrice > 0
            ? BitcoinUnits.usd(sats: appState.onchainBalanceSats, price: appState.btcPrice)
            : 0
    }

    var body: some View {
        VStack(spacing: 6) {
            header

            if let summary = card.collapsedSummary, !isExpanded {
                Text(summaryText(summary))
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }

            if !card.isExpandable || isExpanded {
                VStack(spacing: 8) {
                    if let moveButton = card.moveButton {
                        actionRow(
                            moveLabel(moveButton),
                            button: String(localized: "button_swap", defaultValue: "Move")
                        ) { appState.sweepToChannel() }
                    }
                    ForEach(Array(card.rows.enumerated()), id: \.offset) { _, row in
                        pendingRow(row)
                    }
                    if card.showsCancelOpen {
                        actionRow(
                            String(
                                localized: "channel_open_unseen_row",
                                defaultValue: "Transaction not on the network"
                            ),
                            button: String(localized: "channel_open_cancel_button", defaultValue: "Cancel")
                        ) { confirmCancelOpen = true }
                    }
                    if card.offersOpen {
                        actionRow(
                            String(localized: "channel_open_row", defaultValue: "No Lightning account yet"),
                            button: String(localized: "channel_open_button", defaultValue: "Open account")
                        ) { showOpenSheet = true }
                    }
                }
                .transition(.opacity.combined(with: .move(edge: .top)))
            }

            if card.showsActivationHint {
                Text(String(
                    localized: "hint_create_wallet",
                    defaultValue: "Get your first payment over Lightning to activate your account"
                ))
                .font(.caption2)
                .foregroundStyle(.secondary)
            }
            if let note = card.openNote {
                Text(note)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }

            ForEach(Array(card.sendRows.enumerated()), id: \.offset) { _, row in
                pendingRow(row)
            }
        }
        .padding(10)
        .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 10))
        .contentShape(Rectangle())
        .onTapGesture {
            guard card.isExpandable else { return }
            withAnimation(.easeInOut(duration: 0.2)) { isExpanded.toggle() }
        }
        .accessibilityAddTraits(card.isExpandable ? .isButton : [])
        .sheet(isPresented: $showOpenSheet) {
            ChannelOpenSheet(model: ChannelOpenSheetModel(actions: .live(appState)))
        }
        .alert(
            String(localized: "channel_open_cancel_title", defaultValue: "Cancel opening the account?"),
            isPresented: $confirmCancelOpen
        ) {
            Button(String(localized: "channel_open_cancel_dismiss", defaultValue: "Not now"), role: .cancel) {}
            Button(
                String(localized: "channel_open_cancel_confirm", defaultValue: "Cancel opening"),
                role: .destructive
            ) {
                if let message = appState.channelOpenService.cancel().message {
                    appState.statusMessage = message
                }
            }
        } message: {
            Text(String(
                localized: "channel_open_cancel_text",
                defaultValue: "The account's transaction has not reached the network. Your bitcoin is still on-chain, and you can open an account again."
            ))
        }
    }

    private var header: some View {
        HStack {
            Text(String(localized: "label_on_chain", defaultValue: "Onchain Account"))
                .font(.caption.bold())
            Spacer()
            Text(showBTC
                ? "\(appState.onchainBalanceSats.btcSpacedFormatted) BTC"
                : onchainUSD.usdFormatted)
                .font(.caption)
                .foregroundStyle(.secondary)
            if card.isExpandable {
                Image(systemName: "chevron.right")
                    .font(.caption2.bold())
                    .foregroundStyle(.secondary)
                    .rotationEffect(.degrees(isExpanded ? 90 : 0))
                    .accessibilityLabel(isExpanded
                        ? String(localized: "a11y_collapse", defaultValue: "Collapse")
                        : String(localized: "a11y_expand", defaultValue: "Expand"))
            }
        }
    }

    /// A label with a small tonal button, like the Move row.
    private func actionRow(_ label: String, button: String, action: @escaping () -> Void) -> some View {
        HStack {
            Text(label)
                .font(.caption2)
                .foregroundStyle(.secondary)
            Spacer()
            Button(action: action) {
                Text(button)
                    .font(.caption.bold())
                    .padding(.horizontal, 16)
                    .padding(.vertical, 6)
                    .background(.blue.opacity(0.1))
                    .foregroundStyle(.blue)
                    .clipShape(Capsule())
            }
        }
    }

    private func pendingRow(_ row: HomeOnchainRow) -> some View {
        HStack(spacing: 6) {
            if let progress = row.progress {
                ConfirmationRing(progress: progress)
            } else {
                Image(systemName: "hourglass")
                    .font(.caption)
                    .foregroundStyle(.orange)
            }
            VStack(alignment: .leading, spacing: 1) {
                Text(label(row.kind))
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                if let caption = caption(row) {
                    Text(caption)
                        .font(.caption2)
                        .foregroundStyle(.tertiary)
                }
            }
            Spacer()
            if let txid = row.txid, let url = Constants.txExplorerLink(for: txid) {
                Link(destination: url) {
                    HStack(spacing: 2) {
                        Text(String(localized: "view_on_explorer", defaultValue: "View on explorer"))
                            .font(.caption2)
                        Image(systemName: "arrow.up.right.square")
                            .font(.caption2)
                    }
                    .foregroundStyle(.blue)
                }
            }
        }
    }

    // MARK: - Strings

    private func label(_ kind: HomeOnchainRow.Kind) -> String {
        switch kind {
        case .receiving, .depositFallback:
            String(localized: "status_onchain_receiving", defaultValue: "Receiving onchain...")
        case .sending, .splice(isOutgoing: true):
            String(localized: "status_onchain_sending", defaultValue: "Sending onchain...")
        case .splice(isOutgoing: false):
            String(localized: "status_sweeping", defaultValue: "Move pending...")
        case .channelClosing:
            String(localized: "status_channel_closing", defaultValue: "Channel closing...")
        case .channelClosingNoLink:
            String(localized: "info_close_pending_confirmation", defaultValue: "Channel closing - pending confirmation")
        case .channelOpening:
            String(localized: "status_account_opening", defaultValue: "Opening account onchain...")
        }
    }

    private func caption(_ row: HomeOnchainRow) -> String? {
        let amount = row.amountSats.map {
            HomeOnchainRows.amountText(sats: $0, btcPrice: appState.btcPrice, showBTC: showBTC, sign: row.sign)
        }
        let detail: String? = switch row.caption {
        case let .progress(confirmations, required):
            String(
                localized: "caption_confirmations_progress",
                defaultValue: "\(confirmations)/\(required) confirmations"
            )
        case .awaitingTxid:
            String(localized: "caption_pending_confirmation", defaultValue: "pending confirmation")
        case .amountOnly, .none:
            nil
        }
        let parts = [amount, detail].compactMap(\.self)
        return parts.isEmpty ? nil : parts.joined(separator: " \u{00B7} ")
    }

    private func moveLabel(_ moveButton: HomeOnchainCard.MoveButton) -> String {
        switch moveButton {
        case .plain:
            return String(localized: "move_to_trading", defaultValue: "Move to Lightning Account")
        case let .amount(sats):
            let amount = HomeOnchainRows.amountText(sats: sats, btcPrice: appState.btcPrice, showBTC: showBTC)
            return String(localized: "move_amount_to_lightning", defaultValue: "Move \(amount) to Lightning")
        }
    }

    private func summaryText(_ summary: HomeOnchainCard.Summary) -> String {
        let lead = switch summary.lead {
        case .readyToMove: String(localized: "summary_ready_to_move", defaultValue: "Ready to move")
        case .movePending: String(localized: "summary_move_pending", defaultValue: "Move pending")
        case .sendPending: String(localized: "summary_send_pending", defaultValue: "Send pending")
        }
        let receiving = String(localized: "summary_receiving_onchain", defaultValue: "Receiving onchain")
        let suffix = switch summary.receives {
        case .none: ""
        case let .progress(confirmations, required): " (\(confirmations)/\(required))"
        case let .count(count):
            " \u{00B7} " + String(localized: "summary_deposits_count", defaultValue: "\(count) deposits")
        }
        return "\(lead) \u{00B7} \(receiving)\(suffix)"
    }
}

/// Confirmation progress ring sized to sit in place of the hourglass.
private struct ConfirmationRing: View {
    let progress: Double

    var body: some View {
        ZStack {
            Circle().stroke(Color.blue.opacity(0.15), lineWidth: 2)
            Circle()
                .trim(from: 0, to: progress)
                .stroke(Color.blue, style: StrokeStyle(lineWidth: 2, lineCap: .round))
                .rotationEffect(.degrees(-90))
        }
        .frame(width: 12, height: 12)
        .accessibilityHidden(true)
    }
}

/// Review and confirm opening an account with the whole on-chain balance.
struct ChannelOpenSheet: View {
    @Environment(AppState.self) private var appState
    @Environment(\.dismiss) private var dismiss
    @State private var model: ChannelOpenSheetModel

    init(model: ChannelOpenSheetModel) {
        _model = State(initialValue: model)
    }

    private var title: String {
        String(localized: "channel_open_title", defaultValue: "Open account")
    }

    private var notes: [String] {
        [
            String(
                localized: "channel_open_note_all_funds",
                defaultValue: "This uses all of your on-chain bitcoin. It can't be cancelled or sped up once sent."
            ),
            String(
                localized: "channel_open_note_close_app",
                defaultValue: "You can close the app. Your account is ready the next time you open the app after the confirmations."
            ),
            StabilitySurface.current.showsStablePosition
                ? String(
                    localized: "channel_open_note_receive",
                    defaultValue: "At first you can send over Lightning but not receive. Receiving and BTC \u{2192} USD turn on once Stable Channels adds its side of your account."
                )
                : String(
                    localized: "channel_open_note_receive_only",
                    defaultValue: "At first you can send over Lightning but not receive. Receiving turns on once Stable Channels adds its side of your account."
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
                            String(localized: "channel_open_fee", defaultValue: "Network fee (estimate)"),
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
                                defaultValue: "Usually 1\u{2013}2 hours"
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
                    Button(String(localized: "button_cancel", defaultValue: "Cancel")) { dismiss() }
                        .disabled(model.isOpening)
                }
            }
        }
        .interactiveDismissDisabled(model.isOpening)
        .onChange(of: model.isDone) {
            if model.isDone { dismiss() }
        }
    }

    private func row(_ label: String, _ sats: UInt64?) -> some View {
        row(label, text: sats.map {
            HomeOnchainRows.amountText(sats: $0, btcPrice: appState.btcPrice, showBTC: false)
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
