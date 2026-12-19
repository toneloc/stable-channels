import SwiftUI

struct StanContactsView: View {
    @Environment(AppState.self) private var wallet
    @Environment(\.dismiss) private var dismiss
    @Binding var profile: StanProfile
    @State private var name = ""
    @State private var destination = ""
    @State private var error: String?

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    TextField("Name", text: $name)
                    TextField("Payment address or offer", text: $destination, axis: .vertical)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .font(.system(.body, design: .monospaced))
                    Button("Save contact") { addContact() }
                        .disabled(name.isEmpty || destination.isEmpty)
                    if let error { Text(error).foregroundStyle(.red) }
                } header: {
                    Text("New contact")
                } footer: {
                    Text("Use a Lightning address, Bitcoin address or BOLT12 offer. Contacts are saved on this device.")
                }

                if !profile.contacts.isEmpty {
                    Section("Saved contacts") {
                        ForEach(profile.contacts) { contact in
                            VStack(alignment: .leading, spacing: 4) {
                                Text(verbatim: contact.name)
                                Text(verbatim: contact.destination)
                                    .font(.system(.footnote, design: .monospaced))
                                    .foregroundStyle(.secondary)
                                    .textSelection(.enabled)
                            }
                        }
                        .onDelete { offsets in
                            var updated = profile
                            updated.contacts.remove(atOffsets: offsets)
                            save(updated)
                        }
                    }
                }
            }
            .navigationTitle("Contacts")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }
                }
            }
        }
    }

    private func addContact() {
        guard let contact = StanContact(name: name, destination: destination,
                                        network: wallet.nodeService.activeNetwork) else {
            error = "Use a name without numbers and a reusable payment address for the active wallet network."
            return
        }
        guard !profile.contacts.contains(where: { $0.name.lowercased() == contact.name.lowercased() }) else {
            error = "That name is already saved. Choose a different name."
            return
        }
        var updated = profile
        updated.contacts.append(contact)
        save(updated)
        if error == nil {
            name = ""
            destination = ""
        }
    }

    private func save(_ updated: StanProfile) {
        guard !wallet.isAppLocked else { return }
        do {
            try updated.save(in: wallet.nodeService.dataDir)
            wallet.stan.contactsChanged(from: profile.contacts, to: updated.contacts)
            profile = updated
            error = nil
        } catch {
            self.error = "Couldn’t save contacts. Try again."
        }
    }
}

struct StanBasisView: View {
    @Environment(AppState.self) private var wallet
    @Environment(\.dismiss) private var dismiss
    let rows: [StanReview]
    @Binding var profile: StanProfile
    let onSaved: () -> Void
    private let day = StanRequest.localDay
    @State private var changes: [Int64: Entry] = [:]
    @State private var saveFailed = false

    private struct Entry {
        var usd: String
        var date: Date
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    Text(
                        "Enter the total USD cost and date you acquired each receipt. Clear the amount to remove a saved cost. Changes stay on this device."
                    )
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                }
                ForEach(rows) { row in
                    let entry = binding(for: row)
                    let received = day.date(from: row.received) ?? Date()
                    Section {
                        Text(row.label)
                        HStack {
                            Text("Cost (USD)")
                            TextField("Unknown", text: entry.usd)
                                .multilineTextAlignment(.trailing)
                                .keyboardType(.decimalPad)
                        }
                        DatePicker("Acquired", selection: entry.date, in: ...received, displayedComponents: .date)
                        if !entry.wrappedValue.usd.isEmpty {
                            Button("Clear cost", role: .destructive) { entry.wrappedValue.usd = "" }
                        }
                    }
                }
            }
            .navigationTitle("Cost basis")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Recalculate") { save() }
                        .disabled(changes.isEmpty)
                }
            }
            .alert("Check your USD amounts and try saving again.", isPresented: $saveFailed) {}
        }
    }

    private func binding(for row: StanReview) -> Binding<Entry> {
        Binding(get: {
            changes[row.id] ?? Entry(
                usd: row.usd.map { String(format: "%.2f", $0) } ?? "",
                date: day.date(from: row.date) ?? Date()
            )
        }, set: { changes[row.id] = $0 })
    }

    private func save() {
        guard !wallet.isAppLocked else { return }
        var updated = profile
        updated.basis.removeAll { changes[$0.id] != nil }
        for (id, entry) in changes where !entry.usd.isEmpty {
            let amount = entry.usd.replacingOccurrences(of: ",", with: ".")
            guard let cost = SendAmountCalculator.parseDecimal(amount),
                  cost == SendAmountCalculator.roundedDown(cost, scale: 2),
                  cost * 1_000_000 < Decimal(Int64.max) else {
                saveFailed = true
                return
            }
            updated.basis.append(StanBasis(
                id: id,
                usd: NSDecimalNumber(decimal: cost).doubleValue,
                date: day.string(from: entry.date)
            ))
        }
        do {
            try updated.save(in: wallet.nodeService.dataDir)
            profile = updated
            onSaved()
        } catch {
            saveFailed = true
        }
    }
}

struct StanSettingsView: View {
    @Environment(AppState.self) private var wallet
    @AppStorage(StanSession.enabledKey) private var enabled = true
    @State private var confirmClear = false
    @State private var clearFailed = false

    var body: some View {
        Form {
            Section {
                Toggle("Show Stan on Home", isOn: $enabled)
                    .onChange(of: enabled) { if !enabled { wallet.stan.clear() } }
            } footer: {
                Text(
                    "Stan answers in English on this device. The conversation is kept in memory until you clear it, lock the wallet or turn Stan off."
                )
            }
            Section {
                Button("Clear conversation") { wallet.stan.clear() }
                    .disabled(wallet.stan.messages.isEmpty && wallet.stan.draft.isEmpty && !wallet.stan.isBusy)
                Button("Delete Stan data", role: .destructive) { confirmClear = true }
            } footer: {
                Text("Deleting Stan data clears the conversation, saved contacts and cost basis on this device.")
            }
        }
        .navigationTitle("Stan")
        .navigationBarTitleDisplayMode(.inline)
        .confirmationDialog("Delete Stan data?", isPresented: $confirmClear, titleVisibility: .visible) {
            Button("Delete Stan data", role: .destructive) {
                wallet.stan.clear()
                do {
                    try FileManager.default
                        .removeItem(at: wallet.nodeService.dataDir.appendingPathComponent(StanProfile.filename))
                } catch CocoaError.fileNoSuchFile {
                    return
                } catch {
                    clearFailed = true
                }
            }
        }
        .alert("Couldn’t delete saved Stan data. Try again.", isPresented: $clearFailed) {}
    }
}
