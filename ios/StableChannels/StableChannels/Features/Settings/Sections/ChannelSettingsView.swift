import SwiftUI
import UIKit

struct ChannelSettingsView: View {
    @Environment(AppState.self) private var appState
    @State private var showCloseChannelAlert = false
    @State private var showForceCloseSheet = false

    var body: some View {
        // Read observable property on AppState to ensure view invalidation when channel state changes,
        // as NodeService is not directly observable.
        let _ = appState.hasReadyChannel
        let _ = appState.isOnline
        List {
            if let channel = appState.nodeService.channels.first {
                Section {
                    HStack {
                        Text(String(localized: "label_capacity", defaultValue: "Capacity"))
                        Spacer()
                        Text("\(channel.channelValueSats.btcSpacedFormatted) BTC")
                    }
                    HStack {
                        Text(String(localized: "label_status", defaultValue: "Status"))
                        Spacer()
                        channelStatusBadge(isReady: channel.isChannelReady)
                    }
                    HStack {
                        Text(String(localized: "label_outbound", defaultValue: "Outbound"))
                        Spacer()
                        Text("\((channel.outboundCapacityMsat / 1000).btcSpacedFormatted) BTC")
                    }
                    HStack {
                        Text(String(localized: "label_inbound", defaultValue: "Inbound"))
                        Spacer()
                        Text("\((channel.inboundCapacityMsat / 1000).btcSpacedFormatted) BTC")
                    }
                    if let reserve = channel.unspendablePunishmentReserve, reserve > 0 {
                        HStack {
                            Text(String(localized: "label_channel_reserve", defaultValue: "Channel Reserve"))
                            Spacer()
                            Text("\(reserve.btcSpacedFormatted) BTC")
                        }
                    }

                    if let closeTxid = appState.transactionLinkService.lastCloseTxid, !closeTxid.isEmpty {
                        HStack {
                            Text(String(localized: "label_close_tx", defaultValue: "Close Tx"))
                                .foregroundStyle(.secondary)
                            Spacer()
                            Text(String(closeTxid.prefix(8)) + "..." + String(closeTxid.suffix(8)))
                                .font(.system(.caption, design: .monospaced))
                                .foregroundStyle(.secondary)
                        }
                        if let url = Constants.txExplorerLink(for: closeTxid) {
                            Link(destination: url) {
                                HStack(spacing: 4) {
                                    Text(String(localized: "view_on_explorer", defaultValue: "View on explorer"))
                                    Image(systemName: "arrow.up.right.square")
                                }
                                .font(.caption)
                                .foregroundStyle(.blue)
                            }
                        }
                    } else if appState.isChannelClosing {
                        Text(String(
                            localized: "info_close_pending_confirmation",
                            defaultValue: "Channel closing — will appear on explorer after confirmation"
                        ))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    } else if let txid = appState.fundingTxid, !txid.isEmpty {
                        HStack {
                            Text(String(localized: "label_funding_tx", defaultValue: "Funding Tx"))
                                .foregroundStyle(.secondary)
                            Spacer()
                            Text(String(txid.prefix(8)) + "..." + String(txid.suffix(8)))
                                .font(.system(.caption, design: .monospaced))
                                .foregroundStyle(.secondary)
                        }
                        if let url = Constants.txExplorerLink(for: txid) {
                            Link(destination: url) {
                                HStack(spacing: 4) {
                                    Text(String(localized: "view_on_explorer", defaultValue: "View on explorer"))
                                    Image(systemName: "arrow.up.right.square")
                                }
                                .font(.caption)
                                .foregroundStyle(.blue)
                            }
                        }
                    }
                } footer: {
                    Text(String(
                        localized: "info_channel_balances_note",
                        defaultValue: "Outbound is your spendable Lightning balance. The channel reserve and onchain commitment and anchor reserves are held in the channel until it closes."
                    ))
                }

                if !appState.isChannelClosing {
                    Section {
                        Button(
                            String(localized: "button_close_channel", defaultValue: "Close channel"),
                            role: .destructive
                        ) {
                            showCloseChannelAlert = true
                        }
                        .disabled(!appState.isOnline)
                        .foregroundStyle(appState.isOnline ? .red : .secondary)
                    } footer: {
                        if !appState.isOnline {
                            Text(String(
                                localized: "info_close_channel_offline",
                                defaultValue: "Internet connection required to close channel."
                            ))
                        }
                    }

                } else {
                    Section {
                        HStack {
                            ProgressView()
                                .padding(.trailing, 8)
                            Text(String(localized: "status_closing_channel", defaultValue: "Closing channel..."))
                                .foregroundStyle(.secondary)
                        }
                    }
                }

                // Shown while the channel is listed, even when it is not usable or its close is
                // stuck (#363). A move spends the funding output the app's own close follows, until
                // LDK reports the splice's output (#456).
                let movePending = appState.emergencyCloseWaitsForMove(appState.nodeService.channels.first)
                Section {
                    Button(
                        String(localized: "button_force_close", defaultValue: "Emergency force close"),
                        role: .destructive
                    ) {
                        showForceCloseSheet = true
                    }
                    .disabled(!appState.isOnline || movePending)
                    .foregroundStyle(appState.isOnline && !movePending ? .red : .secondary)
                } footer: {
                    if movePending {
                        Text(EmergencyClose.movePending)
                    }
                }
            } else if appState.isChannelClosing {
                Section {
                    HStack {
                        ProgressView()
                            .padding(.trailing, 8)
                        Text(String(localized: "status_closing_channel", defaultValue: "Closing channel..."))
                            .foregroundStyle(.secondary)
                    }
                }
            } else if appState.hasActiveChannel {
                Section {
                    HStack {
                        Text(String(localized: "label_capacity", defaultValue: "Capacity"))
                        Spacer()
                        Text(appState.lightningBalanceSats.satsFormatted)
                    }
                    HStack {
                        Text(String(localized: "label_status", defaultValue: "Status"))
                        Spacer()
                        channelStatusBadge(isReady: appState.hasReadyChannel)
                    }
                    if let txid = appState.fundingTxid, !txid.isEmpty {
                        HStack {
                            Text(String(localized: "label_funding_tx", defaultValue: "Funding Tx"))
                                .foregroundStyle(.secondary)
                            Spacer()
                            Text(String(txid.prefix(8)) + "..." + String(txid.suffix(8)))
                                .font(.system(.caption, design: .monospaced))
                                .foregroundStyle(.secondary)
                        }
                    }
                } footer: {
                    Text(String(
                        localized: "info_channel_offline_note",
                        defaultValue: "Channel metrics cached. Reconnect to the internet for live balance synchronization."
                    ))
                }

                Section {
                    Button(
                        String(localized: "button_close_channel", defaultValue: "Close channel"),
                        role: .destructive
                    ) {
                        showCloseChannelAlert = true
                    }
                    .disabled(true)
                    .foregroundStyle(.secondary)
                } footer: {
                    Text(String(
                        localized: "info_close_channel_offline",
                        defaultValue: "Internet connection required to close channel."
                    ))
                }
            } else {
                Section {
                    Text(String(
                        localized: "info_no_channel_how_to_open",
                        defaultValue: "To open your first channel, receive bitcoin over Lightning or use confirmed onchain bitcoin from Home."
                    ))
                    .foregroundStyle(.secondary)
                }
            }
        }
        .navigationTitle(String(localized: "title_channel", defaultValue: "Channel"))
        .navigationBarTitleDisplayMode(.inline)
        .alert(
            String(localized: "alert_close_channel_title", defaultValue: "Close channel"),
            isPresented: $showCloseChannelAlert
        ) {
            Button(String(localized: "alert_close_channel_cancel", defaultValue: "Cancel"), role: .cancel) { }
            Button(String(localized: "alert_close_channel_confirm", defaultValue: "Close channel"),
                   role: .destructive) {
                closeChannel()
            }
        } message: {
            Text(String(
                localized: "alert_close_channel_message",
                defaultValue: "This will cooperatively close the channel and return your funds to your onchain wallet after confirmation."
            ))
        }
        .sheet(isPresented: $showForceCloseSheet) {
            ForceCloseSheet {
                closeChannel(emergency: true)
            }
        }
    }

    @MainActor
    private func closeChannel(emergency: Bool = false) {
        guard let channel = appState.nodeService.channels.first,
              let outpoint = channel.fundingTxo else {
            // Edge case: channel exists but no funding outpoint. Log and abort.
            // AuditService.log is synchronous — call directly.
            AuditService.log("CHANNEL_CLOSE_NO_OUTPOINT", data: [
                "user_channel_id": appState.stableChannel.userChannelId
            ])
            return
        }
        // Read again before the close starts.
        if emergency, appState.emergencyCloseWaitsForMove(channel) {
            appState.statusMessage = EmergencyClose.movePending
            return
        }
        let closeStarted = appState.isChannelClosing
        appState.isChannelClosing = true
        Task { @MainActor in
            do {
                let request = { (force: Bool) in
                    try await appState.requestChannelClose(
                        userChannelId: channel.userChannelId,
                        counterpartyNodeId: channel.counterparty.nodeId,
                        fundingOutpointTxid: "\(outpoint.txid)",
                        fundingOutpointVout: outpoint.vout,
                        force: force
                    )
                }
                if emergency {
                    // The emergency close (#363), as EmergencyClose decides. LDK knows of a close under
                    // way also after a restart, or when the LSP started it.
                    let node = appState.nodeService.node
                    let lspOnline = node?.listPeers().contains {
                        $0.nodeId == channel.counterparty.nodeId && $0.isConnected
                    } ?? false
                    let shutdownState = node?.listChannels()
                        .first { $0.userChannelId == channel.userChannelId }?.channelShutdownState
                    try await EmergencyClose.closeChannel(
                        force: EmergencyClose.forcesAtOnce(
                            closeStarted: closeStarted,
                            lspOnline: lspOnline,
                            shutdownState: shutdownState
                        ),
                        close: { try await request(false) },
                        forceClose: { try await request(true) }
                    )
                } else {
                    try await request(false)
                }
            } catch {
                appState.statusMessage = "Close channel failed: \(error.localizedDescription)"
                appState.isChannelClosing = false
            }
        }
    }

    private func channelStatusBadge(isReady: Bool) -> some View {
        HStack(spacing: 4) {
            if !appState.isOnline {
                Circle()
                    .fill(.orange)
                    .frame(width: 8, height: 8)
                Text(String(localized: "channel_status_offline", defaultValue: "Offline"))
                    .foregroundStyle(.orange)
            } else {
                Circle()
                    .fill(isReady ? .green : .orange)
                    .frame(width: 8, height: 8)
                Text(isReady
                    ? String(localized: "channel_status_ready", defaultValue: "Ready")
                    : String(localized: "channel_status_pending", defaultValue: "Pending"))
            }
        }
    }
}

private struct ForceCloseSheet: View {
    let onConfirm: () -> Void
    @Environment(AppState.self) private var appState
    @Environment(\.dismiss) private var dismiss
    @State private var input = ""

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    Text(String(
                        localized: "info_force_close_normal_first",
                        defaultValue: "The app first tries a normal close."
                    ))
                        + Text(" ")
                        + Text(String(
                            localized: "info_force_close_when",
                            defaultValue: "If the provider is offline or the close is stuck, it force closes."
                        ))
                        .foregroundStyle(.red)
                    Text(String(
                        localized: "info_force_close_funds",
                        defaultValue: "After a force close, your funds move to your onchain wallet."
                    ))
                        + Text(" ")
                        + Text(String(
                            localized: "info_force_close_about_a_day",
                            defaultValue: "This can take about a day."
                        ))
                        .foregroundStyle(.red)
                    Text(String(
                        localized: "info_force_close_keep_app",
                        defaultValue: "Do not uninstall the app or clear its data until the funds arrive."
                    ))
                    .foregroundStyle(.red)
                    + Text(" ")
                    + Text(String(
                        localized: "info_force_close_channel_data",
                        defaultValue: "The app needs its channel data to claim them."
                    ))
                }
                Section {
                    TextField(
                        String(
                            format: String(localized: "placeholder_force_close", defaultValue: "Type %@ to confirm"),
                            ForceCloseConfirmation.phrase
                        ),
                        text: $input
                    )
                    .textInputAutocapitalization(.characters)
                    .autocorrectionDisabled()
                }
                Section {
                    Button(
                        String(localized: "button_force_close_confirm", defaultValue: "Force close"),
                        role: .destructive
                    ) {
                        dismiss()
                        onConfirm()
                    }
                    // Coming back to the app can restore a pending move while the sheet is open.
                    .disabled(
                        !appState.isOnline
                            || appState.emergencyCloseWaitsForMove(appState.nodeService.channels.first)
                            || !ForceCloseConfirmation.isConfirmed(input)
                    )
                }
            }
            .navigationTitle(String(localized: "button_force_close", defaultValue: "Emergency force close"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(String(localized: "alert_close_channel_cancel", defaultValue: "Cancel")) { dismiss() }
                }
            }
        }
    }
}
