import SwiftUI

/// The Backup row of Settings, with the hidden Secret Recovery Phrase it leads to rising into view.
struct OnboardingControlIllustration: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var isOpen = false

    private let wordCount = 12
    private let columns = Array(repeating: GridItem(.flexible(), spacing: 8), count: 3)

    var body: some View {
        OnboardingIllustrationStage {
            VStack(spacing: 12) {
                backupRow
                phraseGrid
                    .opacity(isOpen ? 1 : 0)
                    .offset(y: isOpen ? 0 : 12)
            }
            .padding(20)
        }
        .onAppear {
            guard !reduceMotion else { return isOpen = true }
            withAnimation(OnboardingMotion.calm.delay(OnboardingMotion.quickSeconds)) {
                isOpen = true
            }
        }
        .onDisappear { isOpen = false }
    }

    private var backupRow: some View {
        HStack(spacing: 12) {
            // The Settings row's orange icon, without the tinted tile behind it.
            Image(systemName: "lock.doc.fill")
                .font(.subheadline)
                .foregroundStyle(.orange)
            Text(String(localized: "link_backup", defaultValue: "Backup"))
                .font(.subheadline)
            Spacer()
            Image(systemName: "chevron.right")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.tertiary)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 12)
        .onboardingScreenCard(cornerRadius: 16)
    }

    /// The phrase grid of Backup with every word still hidden, as it opens. Cells round at 8 inside
    /// 12 of padding, so the card rounds at 20.
    private var phraseGrid: some View {
        LazyVGrid(columns: columns, spacing: 8) {
            ForEach(1...wordCount, id: \.self) { number in
                HStack(spacing: 4) {
                    Text("\(number).")
                        .font(.system(size: 9, weight: .semibold, design: .monospaced))
                        .foregroundStyle(.secondary)
                    Text(verbatim: "•••••")
                        .font(.system(size: 10, weight: .medium, design: .monospaced))
                }
                .padding(.horizontal, 8)
                .frame(maxWidth: .infinity, minHeight: 28, alignment: .leading)
                .background(
                    Color(uiColor: .tertiarySystemGroupedBackground),
                    in: RoundedRectangle(cornerRadius: 8, style: .continuous)
                )
            }
        }
        .padding(12)
        .onboardingScreenCard()
    }
}

#Preview {
    OnboardingControlIllustration()
        .padding(24)
}
