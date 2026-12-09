import SwiftUI

extension Color {
    static let stablePrimary = Color(red: 0/255, green: 163/255, blue: 224/255)
    /// Bitcoin orange: the brand accent.
    static let brandOrange = Color(red: 247/255, green: 147/255, blue: 26/255)
    static let trendPositive = Color(red: 0.06, green: 0.73, blue: 0.51)
    static let trendNegative = Color(red: 0.94, green: 0.27, blue: 0.27)
    static let receiveGreen = Color(red: 0.25, green: 0.85, blue: 0.55)
    /// The tile behind the mark on the app icon.
    static let appIconCharcoal = Color(red: 45/255, green: 45/255, blue: 45/255)
    static let sendBlue = Color.blue
    static let deepSendBlue = Color(red: 0.08, green: 0.35, blue: 0.78)
    static let deepSendNavy = Color(red: 0.05, green: 0.22, blue: 0.55)
}

/// Recovery phrase reveal tones; they invert with the system appearance.
extension Color {
    /// Filled call to action: white in dark mode, black in light mode.
    static let revealButtonFill = Color.primary
    static let revealButtonLabel = Color(uiColor: .systemBackground)
    static let revealHairline = Color.primary.opacity(0.1)
    /// Covers the blurred words until tapped.
    static let revealVeil = Color(uiColor: .systemGroupedBackground).opacity(0.55)
}

extension View {
    /// The filled capsule call to action of the recovery phrase screens and the email prompt.
    func revealPrimaryButton() -> some View {
        font(.headline)
            .foregroundStyle(Color.revealButtonLabel)
            .frame(maxWidth: .infinity, minHeight: Constants.primaryButtonMinHeight)
            .background(Color.revealButtonFill, in: Capsule())
    }
}

extension ShapeStyle where Self == Color {
    static var trendPositive: Color { Color.trendPositive }
    static var trendNegative: Color { Color.trendNegative }
}
