import SwiftUI

struct ErrorDisplayView: View {
    let message: String
    @Environment(AppState.self) private var appState

    var body: some View {
        VStack(spacing: 16) {
            Image(systemName: "exclamationmark.triangle")
                .font(.largeTitle)
                .foregroundStyle(.red)
            Text(String(localized: "error_title", defaultValue: "Error"))
                .font(.title2.bold())
            Text(message)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .padding(.horizontal)

            Button(String(localized: "try_again", defaultValue: "Try Again")) {
                appState.phase = .loading
                Task { await appState.start() }
            }
            .buttonStyle(.bordered)
            .padding(.top, 8)
        }
    }
}

/// Shown when the LDK store check stopped the node start (`LdkStoreIntegrity`). There is no Try Again:
/// the same start stops again, and starting without the check would lose the channel.
struct StoreHaltView: View {
    @Environment(AppState.self) private var appState
    @Environment(\.scenePhase) private var scenePhase
    @State private var confirmsRestore = false
    @State private var showsRestore = false
    @State private var entry = RecoveryPhraseEntry()
    /// Mirrors `scenePhase` in state: the auth task reads it after an await, when an environment copy would be stale.
    @State private var lifecyclePhase = AppLifecyclePhase.active

    var body: some View {
        ScrollView {
            VStack(spacing: 16) {
                Image(systemName: "exclamationmark.shield")
                    .font(.largeTitle)
                    .foregroundStyle(Color.brandOrange)
                    .accessibilityHidden(true)
                Text(String(localized: "store_halt_title", defaultValue: "Your wallet did not start"))
                    .font(.title2.bold())
                    .multilineTextAlignment(.center)
                Text(String(
                    localized: "store_halt_message",
                    defaultValue: "Part of the wallet's saved channel data is missing on this phone. Starting anyway could close your Lightning channel, so the app stopped here. Your funds are still held in the channel's saved records. Export the database and send it to support."
                ))
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)

                Button(String(localized: "store_halt_export", defaultValue: "Export database for support")) {
                    ShareSheetPresenter.present(items: [appState.nodeService.ldkDatabaseURL])
                }
                .buttonStyle(.borderedProminent)
                .padding(.top, 8)

                Button(
                    String(localized: "store_halt_restore", defaultValue: "Restore from recovery phrase"),
                    role: .destructive
                ) {
                    confirmsRestore = true
                }
                .buttonStyle(.bordered)
            }
            .padding(24)
            .frame(maxWidth: .infinity)
        }
        .alert(
            String(localized: "store_halt_restore_title", defaultValue: "Restore from recovery phrase?"),
            isPresented: $confirmsRestore
        ) {
            Button(String(localized: "button_cancel", defaultValue: "Cancel"), role: .cancel) {}
            Button(String(localized: "button_continue", defaultValue: "Continue"), role: .destructive) {
                openRestore()
            }
        } message: {
            Text(String(
                localized: "store_halt_restore_message",
                defaultValue: "Restoring replaces the wallet data on this phone. Your recovery phrase brings back onchain funds, not the open Lightning channel. Export the database first so support can still help with the channel."
            ))
        }
        .sheet(isPresented: $showsRestore) {
            RestoreSeedSheet(entry: $entry, warnsAboutReplacing: false, onCancel: {}, onSuccess: {})
        }
        .closesSeedScreenOnBackground {
            showsRestore = false
            entry = RecoveryPhraseEntry()
        }
        .onChange(of: scenePhase, initial: true) { _, phase in lifecyclePhase = AppLifecyclePhase(phase) }
    }

    /// Replacing the wallet asks for the same Face ID or passcode here as in Settings.
    private func openRestore() {
        Task {
            showsRestore = await appState.canOpenSeedScreen(
                reason: "Authenticate to restore from a recovery phrase",
                lifecycle: { lifecyclePhase }
            )
        }
    }
}
