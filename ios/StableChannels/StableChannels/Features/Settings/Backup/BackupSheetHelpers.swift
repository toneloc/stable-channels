import SwiftUI
import UniformTypeIdentifiers

// MARK: - Shared Types & Helpers

extension UTType {
    static var stableBackup: UTType {
        UTType(filenameExtension: "stablebackup") ?? .data
    }
}

struct ShareSheet: UIViewControllerRepresentable {
    let items: [Any]

    func makeUIViewController(context _: Context) -> UIActivityViewController {
        UIActivityViewController(activityItems: items, applicationActivities: nil)
    }

    func updateUIViewController(_: UIActivityViewController, context _: Context) {}
}

// MARK: - Seed Screen Access

extension AppState {
    /// Whether a screen that shows the seed or replaces the wallet may open: the user passed the auth they turned
    /// on, and the app is still in front. `lifecycle` is read after the prompt, which can answer late.
    func canOpenSeedScreen(reason: String, lifecycle: () -> AppLifecyclePhase) async -> Bool {
        guard await authorizeSeedAccess(reason: reason) else { return false }
        return SeedAccessPolicy.canOpenSeedScreen(after: lifecycle())
    }
}

// MARK: - Background Close

extension View {
    /// Runs `close` when the app goes to the background, per `SeedAccessPolicy`, and keeps `phase` current: an auth
    /// task reads it after an await, when an environment copy would be stale.
    func closesSeedScreenOnBackground(
        tracking phase: Binding<AppLifecyclePhase>,
        _ close: @escaping () -> Void
    ) -> some View {
        modifier(SeedScreenBackgroundCloser(lifecyclePhase: phase, close: close))
    }
}

private struct SeedScreenBackgroundCloser: ViewModifier {
    @Environment(\.scenePhase) private var scenePhase
    @Binding var lifecyclePhase: AppLifecyclePhase
    let close: () -> Void

    func body(content: Content) -> some View {
        content.onChange(of: scenePhase, initial: true) { _, phase in
            lifecyclePhase = AppLifecyclePhase(phase)
            if SeedAccessPolicy.shouldCloseSeedScreens(for: lifecyclePhase) { close() }
        }
    }
}

extension AppLifecyclePhase {
    init(_ phase: ScenePhase) {
        switch phase {
        case .background: self = .background
        case .inactive: self = .inactive
        default: self = .active
        }
    }
}

// MARK: - Shared UI Components

struct PassphraseCard: View {
    let label: String
    let prompt: String
    @Binding var text: String
    let isNew: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(label)
                .font(.caption)
                .foregroundStyle(.secondary)

            SecureField(prompt, text: $text)
                .textContentType(isNew ? .newPassword : .password)
                .padding(16)
                .background(Color(uiColor: .secondarySystemGroupedBackground))
                .clipShape(.rect(cornerRadius: 12))
        }
    }
}

struct RequirementBadge: View {
    let text: String
    let isMet: Bool

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: isMet ? "checkmark.circle.fill" : "circle")
                .font(.caption)
                .foregroundStyle(isMet ? .green : .secondary)

            Text(text)
                .font(.caption)
                .foregroundStyle(.secondary)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(.secondarySystemGroupedBackground).opacity(0.5))
        .clipShape(.rect(cornerRadius: 8))
    }
}

struct SheetErrorBanner: View {
    @Binding var message: String?

    var body: some View {
        if let error = message {
            HStack(spacing: 10) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .foregroundStyle(.red)

                Text(error)
                    .font(.subheadline)
                    .foregroundStyle(.red)

                Spacer()
            }
            .padding(14)
            .frame(maxWidth: .infinity)
            .background(Color.red.opacity(0.08))
            .clipShape(.rect(cornerRadius: 12))
        }
    }
}
