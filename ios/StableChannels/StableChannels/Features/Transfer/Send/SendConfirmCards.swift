import SwiftUI

/// Shared UI cards used across Send Confirm Step and Onchain Review Sheet.

extension View {
    /// Shared send-flow card chrome: inset plus rounded grouped background.
    func sendCard(padding: CGFloat = 14) -> some View {
        self.padding(padding)
            .background(
                Color(uiColor: .secondarySystemGroupedBackground),
                in: RoundedRectangle(cornerRadius: 14, style: .continuous)
            )
    }
}

/// Inline error message shown within the send flow.
struct SendErrorBanner: View {
    let message: String

    var body: some View {
        HStack {
            Image(systemName: "exclamationmark.circle.fill")
                .foregroundStyle(.red)
            Text(message)
                .font(.footnote)
                .foregroundStyle(.red)
            Spacer()
        }
        .padding(12)
        .background(
            Color(uiColor: .secondarySystemGroupedBackground),
            in: RoundedRectangle(cornerRadius: 14, style: .continuous)
        )
    }
}

/// Displays the cryptocurrency asset and route category.
struct SendConfirmAssetCard: View {
    let routeDescription: String

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(String(localized: "header_account_asset", defaultValue: "Asset & Network"))
                .font(.caption.weight(.medium))
                .foregroundStyle(.secondary)

            HStack(spacing: 12) {
                ZStack {
                    Circle().fill(Color.orange).frame(width: 32, height: 32)
                    Image(systemName: "bitcoinsign").font(.system(size: 16, weight: .bold)).foregroundStyle(.white)
                }

                VStack(alignment: .leading, spacing: 2) {
                    Text(String(localized: "label_bitcoin", defaultValue: "Bitcoin"))
                        .font(.headline)
                    Text(verbatim: routeDescription)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Spacer()
            }
            .sendCard()
        }
    }
}

/// Displays the destination address or invoice with visual chunking, tap-to-copy, and verification warning.
struct SendConfirmAddressCard: View {
    let headerTitle: String
    let representation: DestinationVisualRepresentation
    let rawAddress: String
    var avatar: CGImage?

    @State private var hasCopiedAddress = false

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text(headerTitle)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.secondary)
                Spacer()
                if hasCopiedAddress {
                    Text(String(localized: "label_copied", defaultValue: "Copied"))
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(.orange)
                        .transition(.opacity)
                }
            }

            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 10) {
                    if let avatar {
                        Image(decorative: avatar, scale: 1)
                            .resizable()
                            .scaledToFill()
                            .frame(width: 32, height: 32)
                            .clipShape(Circle())
                    }
                    AddressVisualChunkView(representation: representation)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .sendCard(padding: 12)
            .contentShape(Rectangle())
            .onTapGesture {
                UIPasteboard.general.string = rawAddress
                UINotificationFeedbackGenerator().notificationOccurred(.success)
                withAnimation(.easeInOut(duration: 0.2)) { hasCopiedAddress = true }
                Task {
                    try? await Task.sleep(nanoseconds: 1_800_000_000)
                    withAnimation(.easeInOut(duration: 0.2)) { hasCopiedAddress = false }
                }
            }
        }
    }
}

/// Displays the net amount the recipient will receive in USD and BTC.
struct SendConfirmReceivesCard: View {
    let amountSats: UInt64
    let btcPrice: Double

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(String(localized: "header_recipient_receives", defaultValue: "Recipient Receives"))
                .font(.caption.weight(.medium))
                .foregroundStyle(.secondary)

            VStack(alignment: .leading, spacing: 4) {
                let usd = BitcoinUnits.usd(sats: amountSats, price: btcPrice)
                if btcPrice > 0 {
                    Text(usd.usdFormatted)
                        .font(.system(size: 26, weight: .bold, design: .rounded))
                        .foregroundStyle(.primary)
                }
                Text(verbatim: "\(amountSats.btcSpacedFormatted) BTC (\(amountSats.formatted()) sats)")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .sendCard()
        }
    }
}

/// Status of the LNURL invoice the slide will pay: a loading row while it is fetched and validated,
/// or a retryable error. A valid invoice shows nothing extra; its amount is the one already shown.
struct SendConfirmLNURLInvoiceCard: View {
    let isLoading: Bool
    let errorMessage: String?
    let onRetry: () -> Void

    var body: some View {
        if let errorMessage {
            VStack(alignment: .leading, spacing: 8) {
                SendErrorBanner(message: errorMessage)
                Button(String(localized: "button_retry", defaultValue: "Retry"), action: onRetry)
                    .buttonStyle(.bordered)
            }
        } else if isLoading {
            HStack(spacing: 8) {
                ProgressView()
                Text(String(localized: "label_fetching_invoice", defaultValue: "Fetching invoice..."))
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                Spacer()
            }
            .sendCard()
        }
    }
}

/// Displays the fee breakdown and total debit from user's balance.
struct SendConfirmFeeTotalCard: View {
    var feeLabel: String = .init(localized: "label_total_fees", defaultValue: "Network Fee")
    /// Every fee in this send, including `serviceFeeSats`.
    let estimatedFeeSats: UInt64
    /// The Stable Channels payment fee within `estimatedFeeSats`, shown on its own row when non-zero.
    var serviceFeeSats: UInt64 = 0
    var rateSatVb: Double?
    let totalDebitSats: UInt64
    let btcPrice: Double

    var body: some View {
        VStack(spacing: 8) {
            if serviceFeeSats > 0 {
                HStack {
                    HStack(spacing: 4) {
                        Text(String(localized: "label_service_fee", defaultValue: "Service Fee"))
                            .font(.subheadline)
                            .foregroundStyle(.secondary)
                        Text(verbatim: "(\(PaymentFeeEstimator.lightningServiceFeeRateText))")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    feeAmount(serviceFeeSats)
                }
                .padding(.horizontal, 4)
            }

            HStack {
                HStack(spacing: 4) {
                    Text(feeLabel)
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                    if let rate = rateSatVb, rate > 0 {
                        let formattedRate = rate
                            .truncatingRemainder(dividingBy: 1) == 0 ? String(format: "%.0f", rate) : String(
                                format: "%.1f",
                                rate
                            )
                        Text(verbatim: "(\(formattedRate) sat/vB)")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                Spacer()
                feeAmount(networkFeeSats)
            }
            .padding(.horizontal, 4)

            Divider()

            HStack {
                Text(String(localized: "label_total_spent", defaultValue: "Total Debit"))
                    .font(.subheadline.weight(.semibold))
                Spacer()
                let totalUSD = BitcoinUnits.usd(sats: totalDebitSats, price: btcPrice)
                VStack(alignment: .trailing, spacing: 1) {
                    let totalBTCText = "\(totalDebitSats.btcSpacedFormatted) BTC"
                    if hasPrice {
                        Text(totalUSD.usdFormatted)
                            .font(.headline.weight(.bold))
                        Text(verbatim: totalBTCText)
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    } else {
                        Text(verbatim: totalBTCText)
                            .font(.headline.weight(.bold))
                    }
                }
            }
            .padding(.horizontal, 4)
        }
        .sendCard()
    }

    /// The rest of the fee once the service fee has its own row.
    private var networkFeeSats: UInt64 {
        estimatedFeeSats > serviceFeeSats ? estimatedFeeSats - serviceFeeSats : 0
    }

    private func feeAmount(_ sats: UInt64) -> some View {
        VStack(alignment: .trailing, spacing: 1) {
            let feeSatsText = "\(sats.formatted()) sats"
            if hasPrice {
                Text(BitcoinUnits.usd(sats: sats, price: btcPrice).usdFormatted)
                    .font(.subheadline.weight(.medium))
                Text(verbatim: feeSatsText)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            } else {
                Text(verbatim: feeSatsText)
                    .font(.subheadline.weight(.medium))
            }
        }
    }

    /// USD amounts are hidden without a price so the card never shows "$0.00".
    private var hasPrice: Bool {
        btcPrice > 0
    }
}
