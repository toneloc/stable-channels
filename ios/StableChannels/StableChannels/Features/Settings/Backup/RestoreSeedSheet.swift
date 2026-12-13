import SwiftUI

/// Restore from the recovery phrase, from Settings (replacing this wallet) and from the first-launch intro
/// (no wallet yet). The words go into numbered boxes like the Reveal screen's; a whole phrase pasted into
/// any box fills them all.
struct RestoreSeedSheet: View {
    @Environment(\.dismiss) private var dismiss
    @Environment(AppState.self) private var appState

    @Binding var entry: RecoveryPhraseEntry
    /// A phrase from a backup file is shown, not edited.
    var isReadOnly = false
    /// Settings replaces a wallet that may hold funds; the intro has none yet, so it leaves the note out.
    var warnsAboutReplacing = true
    let onCancel: () -> Void
    let onSuccess: () -> Void

    @State private var isRestoring = false
    @State private var restoreError: String?
    @State private var showForceCloseConfirm = false
    @State private var showGuardUnavailableConfirm = false

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(spacing: 24) {
                    Text(isReadOnly
                        ? String(
                            localized: "restore_phrase_review_instruction",
                            defaultValue: "Review the recovery phrase from your backup, then tap Restore."
                        )
                        : String(
                            localized: "restore_phrase_instruction",
                            defaultValue: "Enter each word in order, or paste your full recovery phrase into any box."
                        ))
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                        .multilineTextAlignment(.center)

                    if warnsAboutReplacing {
                        replaceNote
                    }

                    wordCountPicker

                    SeedWordGridView(entry: $entry, isEditable: !isReadOnly && !isRestoring)
                        .padding(14)
                        .background(
                            Color(uiColor: .secondarySystemGroupedBackground),
                            in: RoundedRectangle(cornerRadius: 18, style: .continuous)
                        )
                        .overlay(
                            RoundedRectangle(cornerRadius: 18, style: .continuous)
                                .stroke(Color.revealHairline, lineWidth: 1)
                        )

                    if let message = restoreError ?? inputNote {
                        Text(message)
                            .font(.footnote)
                            .foregroundStyle(.red)
                            .multilineTextAlignment(.center)
                    }

                    restoreButton
                }
                .padding(.horizontal, 20)
                .padding(.vertical, 24)
            }
            .scrollDismissesKeyboard(.interactively)
            .navigationTitle(String(localized: "restore_phrase_title", defaultValue: "Restore wallet"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(String(localized: "button_cancel", defaultValue: "Cancel")) {
                        onCancel()
                        dismiss()
                    }
                    .disabled(!WalletRestorePolicy.canLeave(isRestoring: isRestoring))
                }
            }
            .alert(
                String(localized: "title_open_channel_detected", defaultValue: "Open Channel Detected"),
                isPresented: $showForceCloseConfirm
            ) {
                Button(String(localized: "button_cancel", defaultValue: "Cancel"), role: .cancel) {}
                Button(
                    String(localized: "button_restore_anyway", defaultValue: "Restore Anyway"),
                    role: .destructive
                ) {
                    Task { await restoreWallet(acknowledgeForceClose: true) }
                }
            } message: {
                Text(String(
                    localized: "message_restore_force_close",
                    defaultValue: "This wallet still has an open Lightning channel with the LSP. Restoring from seed alone cannot restore the channel and it will be force-closed on-chain. If the channel was open on this phone, the app then moves your funds to your onchain wallet automatically. Only continue if this is your only way back into the wallet."
                ))
            }
            .alert(
                String(localized: "title_channel_check_unavailable", defaultValue: "Couldn't Verify Channel Status"),
                isPresented: $showGuardUnavailableConfirm
            ) {
                Button(String(localized: "button_cancel", defaultValue: "Cancel"), role: .cancel) {}
                Button(
                    String(localized: "button_continue_anyway", defaultValue: "Continue Anyway"),
                    role: .destructive
                ) {
                    Task { await restoreWallet(acknowledgeForceClose: true) }
                }
            } message: {
                Text(String(
                    localized: "message_channel_check_unavailable",
                    defaultValue: "The server couldn't be reached to check whether this wallet still has an open Lightning channel. If it does, restoring from seed alone will force-close it on-chain. Continue only if you're sure, or try again with a network connection."
                ))
            }
        }
        .interactiveDismissDisabled(!WalletRestorePolicy.canLeave(isRestoring: isRestoring))
        // The words leave memory with the screen; a running restore keeps its own copy.
        .onDisappear { entry = RecoveryPhraseEntry() }
    }

    // MARK: - Subviews

    private var replaceNote: some View {
        HStack(alignment: .top, spacing: 12) {
            Image(systemName: "exclamationmark.triangle")
                .foregroundStyle(Color.brandOrange)
            VStack(alignment: .leading, spacing: 4) {
                Text(String(
                    localized: "restore_replace_title",
                    defaultValue: "This replaces the wallet on this phone"
                ))
                .font(.subheadline.weight(.semibold))
                Text(String(
                    localized: "restore_replace_message",
                    defaultValue: "Withdraw all bitcoin from the wallet on this phone before continuing. Your recovery phrase restores onchain funds, but not open Lightning channels. Recovering Lightning funds may require your provider to close the channel, and funds may be lost."
                ))
                .font(.footnote)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            }
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            Color(uiColor: .secondarySystemGroupedBackground),
            in: RoundedRectangle(cornerRadius: 14, style: .continuous)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .stroke(Color.revealHairline, lineWidth: 1)
        )
        .accessibilityElement(children: .combine)
    }

    private var wordCountPicker: some View {
        Picker(
            String(localized: "restore_word_count", defaultValue: "Phrase length"),
            selection: Binding(get: { entry.wordCount }, set: { entry.setWordCount($0) })
        ) {
            ForEach(RecoveryPhraseEntry.wordCounts, id: \.self) { count in
                Text(String(localized: "restore_word_count_option", defaultValue: "\(count) words")).tag(count)
            }
        }
        .pickerStyle(.segmented)
        .disabled(isReadOnly || isRestoring)
    }

    /// Why Restore is off for what is in the boxes, when the boxes alone explain it.
    private var inputNote: String? {
        if entry.hasTooManyWords {
            return String(localized: "error_seed_word_count")
        }
        if entry.hasHiddenWords {
            return String(
                localized: "restore_hidden_words",
                defaultValue: "Words 13 to 24 are filled. Switch to 24 words to restore."
            )
        }
        return nil
    }

    private var restoreButton: some View {
        Button {
            Task { await restoreWallet() }
        } label: {
            HStack(spacing: 8) {
                if isRestoring {
                    ProgressView()
                        .tint(Color.revealButtonLabel)
                }
                Text(isRestoring
                    ? String(localized: "restoring", defaultValue: "Restoring...")
                    : String(localized: "button_restore", defaultValue: "Restore"))
            }
            .revealPrimaryButton()
        }
        .disabled(!entry.isFilled || isRestoring)
        .opacity(entry.isFilled ? 1 : 0.4)
    }

    private func restoreWallet(acknowledgeForceClose: Bool = false) async {
        isRestoring = true
        restoreError = nil

        let input = entry.phrase

        do {
            try await appState.restoreWalletFromMnemonic(
                input,
                acknowledgeForceClose: acknowledgeForceClose
            )
            entry = RecoveryPhraseEntry()
            isRestoring = false
            onSuccess()
            dismiss()
        } catch AppState.WalletRestoreError.invalidMnemonic {
            isRestoring = false
            restoreError = String(localized: "error_seed_words")
        } catch AppState.WalletRestoreError.activeChannelDetected {
            // Divergence guard tripped: restoring would force-close a live
            // channel. Ask the user to opt in explicitly.
            isRestoring = false
            showForceCloseConfirm = true
        } catch AppState.WalletRestoreError.channelCheckUnavailable {
            // Guard couldn't run: fail-warn instead of silently proceeding.
            isRestoring = false
            showGuardUnavailableConfirm = true
        } catch AppState.WalletRestoreError.interrupted {
            // The typed words stay so the user can restore again.
            restoreError = String(localized: "error_restore_interrupted")
            isRestoring = false
        } catch {
            restoreError = String(localized: "error_restore_failed", defaultValue: "Couldn’t restore your wallet: ") +
                error.localizedDescription
            isRestoring = false
        }
    }
}
