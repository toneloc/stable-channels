import SwiftUI

/// One numbered word box, as the Reveal Recovery Phrase screen draws it. The restore screen puts a text
/// field in it and marks a word outside the BIP39 list with a quiet red hairline.
struct SeedWordCell<Word: View>: View {
    /// Full size on the phrase screens; miniature in the onboarding picture of Backup.
    enum Size {
        case regular, miniature
    }

    let number: Int
    var isInvalid = false
    var size = Size.regular
    @ViewBuilder let word: () -> Word

    var body: some View {
        HStack(spacing: 4) {
            Text("\(number).")
                .font(numberFont)
                .foregroundStyle(.secondary)
                .fixedSize()
            word()
        }
        .padding(.horizontal, 8)
        .padding(.vertical, size == .regular ? 4 : 0)
        .frame(minHeight: size == .regular ? 38 : 28)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(uiColor: .systemGroupedBackground))
        .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .stroke(isInvalid ? Color.red.opacity(0.6) : Color.revealHairline, lineWidth: 1)
        )
    }

    private var numberFont: Font {
        switch size {
        case .regular: .system(.caption, design: .monospaced).bold()
        case .miniature: .system(size: 9, weight: .semibold, design: .monospaced)
        }
    }
}

extension DynamicTypeSize {
    /// Fewer columns as text grows, so the longest (8-letter) words never truncate.
    var seedGridColumnCount: Int {
        isAccessibilitySize ? 1 : (self > .large ? 2 : 3)
    }
}

/// The restore screen's numbered boxes, 12 or 24. While a box is typed in, up to four list words that
/// start with its letters sit above the keyboard; tapping one fills the box and moves to the next.
struct SeedWordGridView: View {
    @Binding var entry: RecoveryPhraseEntry
    let isEditable: Bool

    @Environment(\.dynamicTypeSize) private var dynamicTypeSize
    @FocusState private var focusedBox: Int?
    /// Bumped when an edit leaves the entry unchanged, so the field drops text the entry refused.
    @State private var redraws = 0

    var body: some View {
        let columns = dynamicTypeSize.seedGridColumnCount
        let _ = redraws
        // Not lazy: every box must exist for focus to move to it.
        VStack(spacing: 8) {
            ForEach(Array(stride(from: 0, to: entry.wordCount, by: columns)), id: \.self) { start in
                HStack(spacing: 8) {
                    ForEach(start ..< min(start + columns, entry.wordCount), id: \.self) { box($0) }
                }
            }
        }
        .toolbar {
            ToolbarItemGroup(placement: .keyboard) { suggestionBar }
        }
    }

    private func box(_ index: Int) -> some View {
        let word = entry.words[index]
        let isInvalid = RecoveryPhraseEntry.isInvalid(word, isEditing: focusedBox == index)
        return SeedWordCell(number: index + 1, isInvalid: isInvalid) {
            if isEditable {
                TextField("", text: Binding(
                    get: { entry.words[index] },
                    set: { text in
                        let before = entry
                        move(entry.enter(text, at: index))
                        if entry == before { redraws += 1 }
                    }
                ))
                .focused($focusedBox, equals: index)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
                .keyboardType(.asciiCapable)
                .submitLabel(index + 1 < entry.wordCount ? .next : .done)
                .onSubmit { move(entry.next(after: index)) }
                .font(.system(.footnote, design: .monospaced).weight(.medium))
                .accessibilityLabel(label(for: index, isInvalid: isInvalid))
            } else {
                Text(word)
                    .font(.system(.footnote, design: .monospaced).weight(.medium))
                    .lineLimit(1)
                    .minimumScaleFactor(0.8)
                    .accessibilityLabel(label(for: index, isInvalid: isInvalid))
            }
        }
    }

    @ViewBuilder
    private var suggestionBar: some View {
        if let index = focusedBox, index < entry.wordCount {
            HStack {
                ForEach(RecoveryPhraseEntry.suggestions(for: entry.words[index]), id: \.self) { word in
                    Button(word) { move(entry.choose(word, at: index)) }
                        .font(.system(.body, design: .monospaced))
                        .frame(maxWidth: .infinity)
                }
            }
        }
    }

    private func label(for index: Int, isInvalid: Bool) -> String {
        let word = String(localized: "restore_word_label", defaultValue: "Word \(index + 1)")
        guard isInvalid else { return word }
        return word + ", " + String(localized: "restore_word_invalid", defaultValue: "not in the word list")
    }

    private func move(_ focus: RecoveryPhraseEntry.Focus) {
        switch focus {
        case .stay: break
        case .box(let index): focusedBox = index
        case .done: focusedBox = nil
        }
    }
}
