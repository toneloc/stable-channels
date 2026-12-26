import Foundation

/// When showing or replacing the recovery phrase asks for Face ID or the passcode.
/// The user's App Access choices decide. Payment Confirmation counts too: a copied phrase
/// could otherwise be spent from another device without it.
enum SeedAccessPolicy {
    static func requiresAuth(appUnlockEnabled: Bool, paymentConfirmationEnabled: Bool) -> Bool {
        appUnlockEnabled || paymentConfirmationEnabled
    }

    /// Leaving the app closes every screen showing the phrase or backup secrets, because sheets sit
    /// above the app lock overlay. Not `.inactive`: Face ID and system prompts raise it.
    static func shouldCloseSeedScreens(for phase: AppLifecyclePhase) -> Bool {
        phase == .background
    }

    /// An auth reply that lands after the app left must not open a seed screen. `.inactive` still
    /// counts as in the app, because the Face ID prompt itself raises it.
    static func canOpenSeedScreen(after phase: AppLifecyclePhase) -> Bool {
        !shouldCloseSeedScreens(for: phase)
    }
}

/// What a restore from the recovery phrase may do while it runs, from Settings and from the intro alike.
enum WalletRestorePolicy {
    /// A running restore wipes the wallet and starts the restored one, so its screen stays up until it
    /// ends: Cancel and the swipe down both wait.
    static func canLeave(isRestoring: Bool) -> Bool {
        !isRestoring
    }

    /// A failed restore removes the phrase and files it saved only when the phone had no wallet before it and
    /// no node runs: the user still holds the words, and the next start makes a new wallet, not the typed
    /// one. Over a wallet it replaced, the phrase stays, so no later start makes a new wallet in its place.
    static func removesFailedRestore(hadWallet: Bool, isNodeRunning: Bool) -> Bool {
        !hadWallet && !isNodeRunning
    }

    /// The screen a restore paused after its wipe goes back to. The old store is gone, so the halt screen
    /// would offer a restore that already ran, and its halt turns away the start that opens the restored wallet.
    static func phaseAfterPausedRestore(prior: AppState.Phase) -> AppState.Phase {
        prior == .storeHalt ? .offline : prior
    }
}

/// The app lifecycle states seed screens react to, kept free of SwiftUI so the rule stays testable.
enum AppLifecyclePhase {
    case active
    case inactive
    case background
}

/// The words typed into the restore screen's numbered boxes. It only shapes the input: which list words a
/// box's letters can still become, which boxes hold a word outside the list, and a pasted phrase spread
/// over the boxes. The checksum is still checked on Restore.
struct RecoveryPhraseEntry: Equatable {
    /// Where the keyboard goes after an edit.
    enum Focus: Equatable {
        case stay, box(Int), done
    }

    static let wordCounts = [SeedConstants.wordCount12, SeedConstants.wordCount24]
    static let suggestionLimit = 4

    private(set) var words = Array(repeating: "", count: SeedConstants.maxWordCount)
    private(set) var wordCount = SeedConstants.wordCount12
    /// The last paste or backup phrase had more than 24 words. Nothing was filled, and Restore stays off
    /// until a box is edited, so extra words are never cut off into a phrase that might still pass.
    private(set) var hasTooManyWords = false

    init() {}

    /// A phrase from a backup file fills the boxes as a paste does.
    init(phrase: String) {
        fill(with: Self.letterRuns(in: phrase))
    }

    /// The visible boxes' words, in order.
    var phrase: String {
        words.prefix(wordCount).joined(separator: " ")
    }

    /// Restore is offered once every visible box holds something.
    var isFilled: Bool {
        !hasTooManyWords && !hasHiddenWords && !words.prefix(wordCount).contains("")
    }

    /// Words typed or pasted past the 12th while 12 is chosen. They are kept, not lost, so Restore waits
    /// until 24 is chosen again: restoring the first 12 alone could pass the checksum and open another wallet.
    var hasHiddenWords: Bool {
        words.dropFirst(wordCount).contains { !$0.isEmpty }
    }

    /// 12 or 24 boxes. Words past the 12th stay hidden, not lost, while 12 is chosen.
    mutating func setWordCount(_ count: Int) {
        guard Self.wordCounts.contains(count) else { return }
        wordCount = count
    }

    /// Typing or pasting into box `index`. Twelve or more words are a pasted phrase and fill the boxes from
    /// the first, unless they exactly finish a phrase whose earlier boxes are already filled. A few words, as a stray
    /// space makes, go into this box and the ones after it, and are
    /// refused if they would run past the last box. One word stays in its box, and a space after it, or a
    /// list word no other word starts with, moves to the next box. Anything but the letters a to z only
    /// separates words.
    mutating func enter(_ text: String, at index: Int) -> Focus {
        // The field hands back its unchanged text when focused; that is no edit and must not move the cursor.
        guard words.indices.contains(index), text != words[index] else { return .stay }
        let typed = Self.letterRuns(in: text)
        hasTooManyWords = false
        // The second half of a phrase pasted after the first was typed fills only the boxes it reaches.
        let finishesTypedPhrase = index > 0 && index + typed.count == wordCount && !words.prefix(index).contains("")
        if typed.count >= SeedConstants.wordCount12, finishesTypedPhrase {
            words.replaceSubrange(index ..< wordCount, with: typed)
            return .done
        }
        if typed.count >= SeedConstants.wordCount12 {
            fill(with: Self.separating(words[index], from: typed))
            guard !hasTooManyWords else { return .stay }
            return words.prefix(wordCount).firstIndex(of: "").map(Focus.box) ?? .done
        }
        if typed.count > 1 {
            let last = index + typed.count - 1
            guard last < wordCount else { return .stay }
            words.replaceSubrange(index ... last, with: typed)
            return Self.endsWithSeparator(text) ? next(after: last) : .box(last)
        }
        let word = typed.first ?? ""
        words[index] = word
        let endsWord = !word.isEmpty && Self.endsWithSeparator(text)
        let isUnique = Self.suggestions(for: word) == [word]
        return endsWord || isUnique ? next(after: index) : .stay
    }

    /// A chosen suggestion fills the box and moves on.
    mutating func choose(_ word: String, at index: Int) -> Focus {
        guard words.indices.contains(index) else { return .stay }
        hasTooManyWords = false
        words[index] = word
        return next(after: index)
    }

    func next(after index: Int) -> Focus {
        index + 1 < wordCount ? .box(index + 1) : .done
    }

    /// Up to four list words starting with the letters typed; none for an empty box.
    static func suggestions(for prefix: String) -> [String] {
        guard !prefix.isEmpty else { return [] }
        // The list is sorted, so the matches are one run starting at the prefix's lower bound.
        let words = MnemonicUtils.bip39Words
        let start = words.lowerBound(for: prefix)
        return Array(words[start...].prefix { $0.hasPrefix(prefix) }.prefix(suggestionLimit))
    }

    /// Marked once the letters can no longer become a list word, or once the box is left holding one that
    /// is not in the list. Typing is never blocked.
    static func isInvalid(_ word: String, isEditing: Bool) -> Bool {
        guard !word.isEmpty, !MnemonicUtils.isBIP39Word(word) else { return false }
        return !isEditing || suggestions(for: word).isEmpty
    }

    private mutating func fill(with typed: [String]) {
        guard typed.count <= SeedConstants.maxWordCount else {
            hasTooManyWords = true
            return
        }
        words = MnemonicUtils.wordsToFields(typed)
        wordCount = typed.count > SeedConstants.wordCount12 ? SeedConstants.wordCount24 : SeedConstants.wordCount12
    }

    /// A phrase pasted beside letters already in the box arrives joined to them ("ab" + "abandon ..."). The
    /// letters are dropped from the end word they joined when that alone turns it into a list word.
    private static func separating(_ letters: String, from runs: [String]) -> [String] {
        guard !letters.isEmpty, let first = runs.first, let last = runs.last else { return runs }
        let splits = { (joined: String, word: Substring) in
            !MnemonicUtils.isBIP39Word(joined) && MnemonicUtils.isBIP39Word(String(word))
        }
        var runs = runs
        if first.hasPrefix(letters), splits(first, first.dropFirst(letters.count)) {
            runs[0] = String(first.dropFirst(letters.count))
        } else if last.hasSuffix(letters), splits(last, last.dropLast(letters.count)) {
            runs[runs.count - 1] = String(last.dropLast(letters.count))
        }
        return runs
    }

    private static func letterRuns(in text: String) -> [String] {
        text.lowercased().split { !isWordLetter($0) }.map(String.init)
    }

    private static func endsWithSeparator(_ text: String) -> Bool {
        text.lowercased().last.map(isWordLetter) == false
    }

    private static func isWordLetter(_ character: Character) -> Bool {
        ("a" ... "z").contains(character)
    }
}
