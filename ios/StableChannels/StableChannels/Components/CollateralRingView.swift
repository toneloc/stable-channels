import SwiftUI

/// Eight-petal radial collateral gauge with adaptive light/dark semantic colors.
struct CollateralRingView: View {
    let status: LspCollateralStatus?
    var size: CGFloat = 112
    var showsPercent: Bool = true
    /// Sweeps the fill in from zero on first appearance, like the Activity rings. Off for small inline badges.
    var animatesIn: Bool = false

    @Environment(\.colorScheme) private var colorScheme
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var hasAppeared = false

    private var trackColor: Color {
        colorScheme == .dark ? Color.white.opacity(0.11) : Color.black.opacity(0.08)
    }

    private var innerFraction: CGFloat {
        showsPercent ? 0.54 : 0.44
    }

    var body: some View {
        ZStack {
            RadialPetalsShape(innerFraction: innerFraction)
                .fill(trackColor)

            if let status {
                RadialPetalsShape(innerFraction: innerFraction)
                    .fill(status.health.color)
                    .clipShape(ClockwiseSectorShape(progress: animatesIn && !hasAppeared ? 0 : status.ringProgress))
                    .animation(reduceMotion ? nil : .easeOut(duration: 0.25), value: status.ringProgress)
            }

            if !showsPercent {
                // The i tells people the gauge opens the collateral details.
                Image(systemName: "info")
                    .font(.system(size: size * 0.3, weight: .bold))
                    .foregroundStyle(.primary)
            }

            if showsPercent {
                Text(status.map { "\($0.collateralPercent)%" } ?? "\u{2014}")
                    .font(.system(size: size * 0.19, weight: .medium))
                    .monospacedDigit()
                    .lineLimit(1)
                    .minimumScaleFactor(0.75)
                    .padding(.horizontal, size * 0.24)
                    .foregroundStyle(status == nil ? AnyShapeStyle(.secondary) : AnyShapeStyle(.primary))
            }
        }
        .frame(width: size, height: size)
        .onAppear {
            guard animatesIn, !hasAppeared else { return }
            withAnimation(reduceMotion ? nil : .easeOut(duration: 0.8)) { hasAppeared = true }
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(String(
            localized: "a11y_collateral_ring_label",
            defaultValue: "Provider collateral"
        ))
        .accessibilityValue(
            status?.accessibilityValue
                ?? String(localized: "a11y_collateral_ring_inactive", defaultValue: "Not active")
        )
    }
}

extension LspCollateralHealth {
    /// System tints adapt to light, dark and increased contrast on their own.
    var color: Color {
        switch self {
        case .healthy: return .green
        case .caution: return .yellow
        case .low: return .red
        }
    }

    var label: String {
        switch self {
        case .healthy: return String(localized: "collateral_health_healthy", defaultValue: "Healthy")
        case .caution: return String(localized: "collateral_health_caution", defaultValue: "Caution")
        case .low: return String(localized: "collateral_health_low", defaultValue: "Low")
        }
    }
}

extension LspCollateralStatus {
    var coverageText: String {
        let provider = USD(amount: providerUSD).formatted
        let stabilized = USD(amount: stabilizedUSD).formatted
        return String(
            localized: "collateral_coverage",
            defaultValue: "\(provider) provider backing for \(stabilized) stabilized"
        )
    }

    var guidanceText: String {
        switch health {
        case .healthy:
            return String(
                localized: "collateral_guidance_healthy",
                defaultValue: "Provider liquidity covers your stabilized balance at the current price."
            )
        case .caution:
            return String(
                localized: "collateral_guidance_caution",
                defaultValue: "Provider liquidity is moderate. Sharp price drops could test the reserve limit."
            )
        case .low:
            return String(
                localized: "collateral_guidance_low",
                defaultValue: "Provider liquidity is low. Sharp price drops may hit the reserve limit."
            )
        }
    }

    var accessibilityValue: String {
        String(
            localized: "a11y_collateral_ring_value",
            defaultValue: "\(collateralPercent) percent, \(health.label)"
        )
    }
}

private struct RadialPetalsShape: Shape {
    let innerFraction: CGFloat

    private let petalCount = 8

    func path(in rect: CGRect) -> Path {
        var path = Path()
        let side = min(rect.width, rect.height)
        guard side > 0 else { return path }

        let center = CGPoint(x: rect.midX, y: rect.midY)
        let outerR = side / 2
        let innerR = outerR * innerFraction
        let step = (2 * Double.pi) / Double(petalCount)
        let outerHalf = step * 0.39
        let innerHalf = outerHalf * 0.52
        let shoulderR = outerR * 0.12
        let shoulderAngle = min(outerHalf * 0.35, Double(shoulderR / max(outerR, 1)))
        let innerTipDrop = max(outerR * 0.08, (outerR - innerR) * 0.18)

        for index in 0..<petalCount {
            // Start first petal cleanly past 12 o'clock so 50% splits on the vertical axis.
            let midAngle = -Double.pi / 2 + (Double(index) + 0.5) * step
            let aStart = midAngle - outerHalf
            let aEnd = midAngle + outerHalf
            let iStart = midAngle - innerHalf
            let iEnd = midAngle + innerHalf

            let innerStart = point(center, radius: innerR + innerTipDrop, angle: iStart)
            let outerStartFlank = point(center, radius: outerR - shoulderR, angle: aStart)
            let outerStartCorner = point(center, radius: outerR, angle: aStart)
            let outerStartArc = point(center, radius: outerR, angle: aStart + shoulderAngle)
            let outerEndCorner = point(center, radius: outerR, angle: aEnd)
            let outerEndFlank = point(center, radius: outerR - shoulderR, angle: aEnd)
            let innerEnd = point(center, radius: innerR + innerTipDrop, angle: iEnd)
            let innerTipControl = point(center, radius: innerR * 0.86, angle: midAngle)

            path.move(to: innerStart)
            path.addLine(to: outerStartFlank)
            path.addQuadCurve(to: outerStartArc, control: outerStartCorner)
            path.addArc(
                center: center,
                radius: outerR,
                startAngle: .radians(aStart + shoulderAngle),
                endAngle: .radians(aEnd - shoulderAngle),
                clockwise: false
            )
            path.addQuadCurve(to: outerEndFlank, control: outerEndCorner)
            path.addLine(to: innerEnd)
            path.addQuadCurve(to: innerStart, control: innerTipControl)
            path.closeSubpath()
        }
        return path
    }

    private func point(_ center: CGPoint, radius: CGFloat, angle: Double) -> CGPoint {
        CGPoint(
            x: center.x + radius * CGFloat(cos(angle)),
            y: center.y + radius * CGFloat(sin(angle))
        )
    }
}

private struct ClockwiseSectorShape: Shape {
    var progress: Double

    var animatableData: Double {
        get { progress }
        set { progress = newValue }
    }

    func path(in rect: CGRect) -> Path {
        let clamped = min(max(progress, 0), 1)
        var path = Path()
        guard clamped > 0 else { return path }
        if clamped >= 1 {
            path.addRect(rect)
            return path
        }
        let center = CGPoint(x: rect.midX, y: rect.midY)
        let radius = hypot(rect.width, rect.height)
        let start = Angle.radians(-Double.pi / 2)
        let end = Angle.radians(-Double.pi / 2 + 2 * Double.pi * clamped)
        path.move(to: center)
        path.addArc(center: center, radius: radius, startAngle: start, endAngle: end, clockwise: false)
        path.closeSubpath()
        return path
    }
}

#Preview("Collateral Health Tiers (Light)") {
    CollateralHealthPreviewGallery()
        .preferredColorScheme(.light)
}

#Preview("Collateral Health Tiers (Dark)") {
    CollateralHealthPreviewGallery()
        .preferredColorScheme(.dark)
}

private struct CollateralHealthPreviewGallery: View {
    private let samples: [LspCollateralStatus] = [
        LspCollateralPolicy.evaluate(
            stabilizedUSD: 1_000,
            providerSats: 1_000_000,
            price: 100_000
        )!,
        LspCollateralPolicy.evaluate(
            stabilizedUSD: 1_000,
            providerSats: 500_000,
            price: 100_000
        )!,
        LspCollateralPolicy.evaluate(
            stabilizedUSD: 1_000,
            providerSats: 150_000,
            price: 100_000
        )!
    ]

    var body: some View {
        VStack(spacing: 24) {
            HStack(spacing: 20) {
                ForEach(samples, id: \.collateralPercent) { status in
                    VStack(spacing: 8) {
                        CollateralRingView(status: status, size: 104, showsPercent: true)
                        Text(status.health.label)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
            }
            HStack(spacing: 24) {
                ForEach(samples, id: \.collateralPercent) { status in
                    CollateralRingView(status: status, size: 30, showsPercent: false)
                }
            }
        }
        .padding(24)
    }
}
