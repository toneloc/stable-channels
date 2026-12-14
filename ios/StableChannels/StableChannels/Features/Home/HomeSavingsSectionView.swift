import SwiftUI

struct HomeSavingsSectionView: View {
    @Environment(AppState.self) private var appState
    let card: HomeOnchainCard
    let showBTC: Bool

    @State private var isExpanded = false
    @State private var showOpenSheet = false
    @State private var confirmCancelOpen = false

    private var onchainUSDText: String {
        HomeOnchainRows.headerUSDText(sats: appState.onchainBalanceSats, btcPrice: appState.btcPrice)
            ?? String(localized: "label_dash", defaultValue: "—")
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
                                defaultValue: "Opening transaction not found"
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
                    localized: "hint_activate_account",
                    defaultValue: "To activate your account, receive a payment over Lightning or open it with confirmed onchain bitcoin."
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
            ChannelOpenSheet(model: ChannelOpenSheetModel(actions: .live(appState)), showBTC: showBTC)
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
                Task {
                    let outcome = await appState.channelOpenService.cancel(chainURLs: appState.chainLookupURLs)
                    // The cancel synced the wallet, so the open and balances are read again.
                    appState.refreshBalances()
                    if let message = outcome.message { appState.statusMessage = message }
                }
            }
        } message: {
            Text(String(
                localized: "channel_open_cancel_text",
                defaultValue: "The opening transaction hasn’t been found on the Bitcoin network. We’ll check again before cancelling. If cancellation succeeds, your bitcoin stays in your Onchain Account."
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
                : onchainUSDText)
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
            String(localized: "status_account_opening", defaultValue: "Opening your Lightning account…")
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
