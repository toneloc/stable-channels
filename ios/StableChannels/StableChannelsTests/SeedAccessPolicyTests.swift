@testable import StableChannels
import XCTest

final class SeedAccessPolicyTests: XCTestCase {
    /// Seed words and the LSP token are typed into text fields; a third-party keyboard could log them.
    func testThirdPartyKeyboardsAreBlockedAppWide() {
        let delegate = AppDelegate()
        XCTAssertFalse(delegate.application(UIApplication.shared, shouldAllowExtensionPointIdentifier: .keyboard))
    }

    func testOtherExtensionsStayAllowed() {
        let delegate = AppDelegate()
        let shareSheet = UIApplication.ExtensionPointIdentifier(rawValue: "com.apple.share-services")
        XCTAssertTrue(delegate.application(UIApplication.shared, shouldAllowExtensionPointIdentifier: shareSheet))
    }

    func testNoAuthWhenBothTogglesAreOff() {
        XCTAssertFalse(SeedAccessPolicy.requiresAuth(appUnlockEnabled: false, paymentConfirmationEnabled: false))
    }

    func testAuthWhenEitherToggleIsOn() {
        XCTAssertTrue(SeedAccessPolicy.requiresAuth(appUnlockEnabled: true, paymentConfirmationEnabled: false))
        XCTAssertTrue(SeedAccessPolicy.requiresAuth(appUnlockEnabled: false, paymentConfirmationEnabled: true))
        XCTAssertTrue(SeedAccessPolicy.requiresAuth(appUnlockEnabled: true, paymentConfirmationEnabled: true))
    }

    func testOnlyBackgroundClosesSeedScreens() {
        XCTAssertTrue(SeedAccessPolicy.shouldCloseSeedScreens(for: .background))
        XCTAssertFalse(SeedAccessPolicy.shouldCloseSeedScreens(for: .inactive))
        XCTAssertFalse(SeedAccessPolicy.shouldCloseSeedScreens(for: .active))
    }

    func testLateAuthReplyOpensSeedScreenOnlyOutsideBackground() {
        XCTAssertTrue(SeedAccessPolicy.canOpenSeedScreen(after: .active))
        XCTAssertTrue(SeedAccessPolicy.canOpenSeedScreen(after: .inactive))
        XCTAssertFalse(SeedAccessPolicy.canOpenSeedScreen(after: .background))
    }

    @MainActor
    func testAppStatePromptsForSeedAccessOnlyWhenAToggleIsOn() async throws {
        let suiteName = "SeedAccessPolicyTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }
        let probe = SeedAuthProbe()
        let appState = AppState(seedAccessDefaults: defaults)
        appState.biometricAuth = probe

        let allowedWithBothOff = await appState.authorizeSeedAccess(reason: "test")
        XCTAssertTrue(allowedWithBothOff)
        XCTAssertEqual(probe.calls, 0)

        for key in [Constants.appUnlockEnabledKey, Constants.transactionAuthEnabledKey] {
            defaults.removePersistentDomain(forName: suiteName)
            defaults.set(true, forKey: key)
            let allowed = await appState.authorizeSeedAccess(reason: "test")
            XCTAssertFalse(allowed, "the probe denies, so a prompt must decide")
        }
        XCTAssertEqual(probe.calls, 2)
    }

    /// The halt screen and Settings open the restore sheet only on this answer.
    @MainActor
    func testSeedScreenOpensOnlyAfterAuthWithTheAppStillInFront() async throws {
        let suiteName = "SeedAccessPolicyTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }
        defaults.set(true, forKey: Constants.transactionAuthEnabledKey)
        let appState = AppState(seedAccessDefaults: defaults)

        appState.biometricAuth = SeedAuthProbe()
        let denied = await appState.canOpenSeedScreen(reason: "test", lifecycle: { .active })
        XCTAssertFalse(denied)

        appState.biometricAuth = AllowingAuth()
        let inFront = await appState.canOpenSeedScreen(reason: "test", lifecycle: { .active })
        let inBackground = await appState.canOpenSeedScreen(reason: "test", lifecycle: { .background })
        XCTAssertTrue(inFront)
        XCTAssertFalse(inBackground, "A reply that lands after leaving the app opens nothing")
    }

    // Locked means App Access is on and this session has not passed it yet; without App Access nothing locks.
    @MainActor
    func testAppIsLockedOnlyWhenAppAccessIsOnAndNotYetPassed() async throws {
        let suiteName = "SeedAccessPolicyTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }
        let appState = AppState(seedAccessDefaults: defaults)
        appState.biometricAuth = AllowingAuth()

        XCTAssertFalse(appState.isAppLocked)
        defaults.set(true, forKey: Constants.appUnlockEnabledKey)
        XCTAssertTrue(appState.isAppLocked)
        _ = await appState.authenticate()
        XCTAssertFalse(appState.isAppLocked)
    }
}

/// Stands in for biometrics and always lets the user in.
@MainActor
private final class AllowingAuth: BiometricAuthenticating {
    func authenticate(reason _: String, allowPasscodeFallback _: Bool) async throws -> Bool {
        true
    }
}

/// Stands in for biometrics: counts prompts and always denies.
@MainActor
private final class SeedAuthProbe: BiometricAuthenticating {
    private(set) var calls = 0

    func authenticate(reason _: String, allowPasscodeFallback _: Bool) async throws -> Bool {
        calls += 1
        return false
    }
}

final class RecoveryPhraseEntryTests: XCTestCase {
    /// The BIP39 test vector: 23 times "abandon", then "art".
    private let phrase24 = Array(repeating: "abandon", count: 23).joined(separator: " ") + " art"
    private let phrase12 = Array(repeating: "abandon", count: 11).joined(separator: " ") + " about"

    // MARK: - Suggestions

    func testSuggestsUpToFourListWordsForThePrefix() {
        XCTAssertEqual(RecoveryPhraseEntry.suggestions(for: "ab"), ["abandon", "ability", "able", "about"])
    }

    func testNoSuggestionsForAnEmptyBoxOrLettersNoWordStartsWith() {
        XCTAssertEqual(RecoveryPhraseEntry.suggestions(for: ""), [])
        XCTAssertEqual(RecoveryPhraseEntry.suggestions(for: "xq"), [])
    }

    func testSuggestionsMatchAScanOfTheWholeListAtItsEdges() {
        // The search starts at the prefix's place in the sorted list, so check the ends and a word
        // that is a prefix of the next ones against a plain scan.
        for prefix in ["a", "abandon", "act", "zoo", "zz", "z", "m"] {
            let scanned = Array(MnemonicUtils.bip39Words.filter { $0.hasPrefix(prefix) }.prefix(4))
            XCTAssertEqual(RecoveryPhraseEntry.suggestions(for: prefix), scanned, prefix)
        }
    }

    // MARK: - Invalid boxes

    func testLettersThatCanStillBecomeAWordAreNotMarkedWhileTyping() {
        XCTAssertFalse(RecoveryPhraseEntry.isInvalid("aba", isEditing: true))
    }

    func testLettersNoWordStartsWithAreMarkedWhileTyping() {
        XCTAssertTrue(RecoveryPhraseEntry.isInvalid("abandonx", isEditing: true))
    }

    func testABoxLeftWithAWordOutsideTheListIsMarked() {
        XCTAssertTrue(RecoveryPhraseEntry.isInvalid("aba", isEditing: false))
    }

    func testListWordsAndEmptyBoxesAreNeverMarked() {
        XCTAssertFalse(RecoveryPhraseEntry.isInvalid("abandon", isEditing: false))
        XCTAssertFalse(RecoveryPhraseEntry.isInvalid("", isEditing: false))
    }

    // MARK: - Typing

    func testAWordNoOtherWordStartsWithMovesOnOnce() {
        var entry = RecoveryPhraseEntry()
        XCTAssertEqual(entry.enter("zoo", at: 0), .box(1))
        XCTAssertEqual(entry.words[0], "zoo")
        XCTAssertEqual(entry.enter("zoo", at: 0), .stay)
    }

    func testAWordOtherWordsStartWithStays() {
        var entry = RecoveryPhraseEntry()
        XCTAssertEqual(entry.enter("act", at: 0), .stay)
    }

    func testASpaceAfterAWordMovesOnWithoutTheSpace() {
        var entry = RecoveryPhraseEntry()
        XCTAssertEqual(entry.enter("act ", at: 0), .box(1))
        XCTAssertEqual(entry.words[0], "act")
    }

    func testCapitalsAndPunctuationAreDropped() {
        var entry = RecoveryPhraseEntry()
        _ = entry.enter("Act\u{2019}", at: 2)
        XCTAssertEqual(entry.words[2], "act")
    }

    func testTheLastBoxFinishes() {
        var entry = RecoveryPhraseEntry()
        XCTAssertEqual(entry.enter("zoo", at: 11), .done)
    }

    func testChoosingASuggestionFillsTheBoxAndMovesOn() {
        var entry = RecoveryPhraseEntry()
        XCTAssertEqual(entry.choose("ability", at: 3), .box(4))
        XCTAssertEqual(entry.words[3], "ability")
    }

    // MARK: - Paste

    func testPasting24WordsIntoAnyBoxFillsAllAndSwitchesTo24() {
        var entry = RecoveryPhraseEntry()
        XCTAssertEqual(entry.enter(phrase24, at: 5), .done)
        XCTAssertEqual(entry.wordCount, 24)
        XCTAssertEqual(entry.phrase, phrase24)
        XCTAssertTrue(MnemonicUtils.isValidBIP39(entry.phrase))
    }

    func testPasting12WordsSwitchesBackTo12UnlessTheyFinishTheTypedFirstHalf() {
        var entry = RecoveryPhraseEntry()
        entry.setWordCount(24)
        _ = entry.enter(phrase12, at: 20)
        XCTAssertEqual(entry.wordCount, 12)
        XCTAssertEqual(entry.phrase, phrase12)
        // Unless they finish a 24-word phrase whose first 12 boxes are typed: then those are kept.
        let words = phrase24.split(separator: " ")
        var typed = RecoveryPhraseEntry()
        _ = typed.enter(words.prefix(12).joined(separator: " "), at: 0)
        typed.setWordCount(24)
        XCTAssertEqual(typed.enter(words.suffix(12).joined(separator: " "), at: 12), .done)
        XCTAssertEqual(typed.phrase, phrase24)
    }

    func testANumberedPasteKeepsOnlyTheWords() {
        var entry = RecoveryPhraseEntry()
        XCTAssertEqual(entry.enter("1. abandon\n2. ability", at: 0), .box(1))
        XCTAssertEqual(Array(entry.words.prefix(2)), ["abandon", "ability"])
    }

    /// A phrase pasted after or before letters already in the box arrives joined to them.
    func testAPasteBesideLettersInTheBoxDropsThem() {
        for pasted in ["ab" + phrase12, phrase12 + "ab"] {
            var entry = RecoveryPhraseEntry()
            XCTAssertEqual(entry.enter("ab", at: 0), .stay)
            XCTAssertEqual(entry.enter(pasted, at: 0), .done)
            XCTAssertEqual(entry.phrase, phrase12)
        }
    }

    /// A stray space or a dictated pair goes into this box and the next; the other boxes and the length stay.
    func testAFewWordsInOneBoxFillFromThereAndKeepTheRest() {
        var entry = RecoveryPhraseEntry(phrase: phrase24)
        XCTAssertEqual(entry.enter("abandon a", at: 4), .box(5))
        XCTAssertEqual(entry.wordCount, 24)
        XCTAssertEqual(Array(entry.words.prefix(6)), ["abandon", "abandon", "abandon", "abandon", "abandon", "a"])
        XCTAssertEqual(entry.words[23], "art")
        XCTAssertEqual(entry.enter("able ", at: 10), .box(11))
    }

    /// A few words that would run past the last box are refused, never cut off.
    func testAFewWordsPastTheLastBoxAreRefused() {
        var entry = RecoveryPhraseEntry(phrase: phrase12)
        let before = entry.words
        XCTAssertEqual(entry.enter("abandon ability able", at: 10), .stay)
        XCTAssertEqual(entry.words, before)
    }

    /// More than 24 words fill nothing and keep Restore off until a box is edited.
    func testMoreThan24WordsAreRefusedNotCutOff() {
        let phrase25 = "zoo " + phrase24
        var entry = RecoveryPhraseEntry(phrase: phrase12)
        let before = entry.words
        XCTAssertEqual(entry.enter(phrase25, at: 0), .stay)
        XCTAssertTrue(entry.hasTooManyWords)
        XCTAssertFalse(entry.isFilled)
        XCTAssertEqual(entry.words, before)

        _ = entry.enter("able", at: 0)
        XCTAssertFalse(entry.hasTooManyWords)
        XCTAssertTrue(entry.isFilled)

        let imported = RecoveryPhraseEntry(phrase: phrase25)
        XCTAssertTrue(imported.hasTooManyWords)
        XCTAssertFalse(imported.isFilled)
    }

    /// Going back to 12 after a 24-word paste hides words 13 to 24; Restore waits until 24 is chosen again,
    /// so the first 12 alone are never sent.
    func testHiddenWordsPastTheTwelfthKeepRestoreOff() {
        var entry = RecoveryPhraseEntry(phrase: phrase24)
        entry.setWordCount(12)
        XCTAssertTrue(entry.hasHiddenWords)
        XCTAssertFalse(entry.isFilled)
        entry.setWordCount(24)
        XCTAssertFalse(entry.hasHiddenWords)
        XCTAssertTrue(entry.isFilled)

        let twelve = RecoveryPhraseEntry(phrase: phrase12)
        XCTAssertFalse(twelve.hasHiddenWords)
        XCTAssertTrue(twelve.isFilled)
    }

    func testABackupPhraseFillsTheBoxes() {
        let entry = RecoveryPhraseEntry(phrase: phrase24)
        XCTAssertEqual(entry.wordCount, 24)
        XCTAssertTrue(entry.isFilled)
    }

    // MARK: - 12 or 24

    func testThe13thBoxTakesAWordIn24WordMode() {
        var entry = RecoveryPhraseEntry()
        entry.setWordCount(24)
        _ = entry.enter("abandon", at: 12)
        XCTAssertEqual(entry.words[12], "abandon")
        XCTAssertEqual(entry.next(after: 12), .box(13))
    }

    func testOnlyTheTwoPhraseLengthsAreAccepted() {
        var entry = RecoveryPhraseEntry()
        entry.setWordCount(13)
        XCTAssertEqual(entry.wordCount, 12)
    }

    func testFilledOnlyWhenEveryVisibleBoxHoldsAWord() {
        var entry = RecoveryPhraseEntry(phrase: phrase12)
        XCTAssertTrue(entry.isFilled)
        entry.setWordCount(24)
        XCTAssertFalse(entry.isFilled)
    }
}
