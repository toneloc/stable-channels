import SwiftUI
import UserNotifications

struct HomeView: View {
    @Environment(AppState.self) private var appState
    @Environment(PaymentDetailCoordinator.self) private var paymentCoordinator
    @Environment(\.scenePhase) private var scenePhase

    @AppStorage(StanSession.enabledKey) private var stanEnabled = true
    @State private var showStan = false
    private let selectTab: (MainTabView.Tab) -> Void
    @State private var showSendSheet = false
    @State private var showReceiveSheet = false
    @State private var showBuySheet = false
    @State private var showSellSheet = false
    @State private var prefillTradeAmount: Double = 0
    @State private var tradeRequest: TradeRequest?
    @State private var emailPrompt: EmailSettingsModel?
    private let emailPromptStore: EmailPromptStoring & SavedEmailStoring

    init(
        emailPromptStore: EmailPromptStoring & SavedEmailStoring = EmailPromptStore.shared,
        selectTab: @escaping (MainTabView.Tab) -> Void = { _ in }
    ) {
        self.selectTab = selectTab
        self.emailPromptStore = emailPromptStore
    }

    @State private var flashScale: CGFloat = 1.0
    @State private var showBTC = false
    @State private var notificationsEnabled = true
    @State private var pendingOnchainReceives: [PaymentRecord] = []
    @State private var pendingOnchainSends: [PaymentRecord] = []
    @State private var pendingSpliceRow: PaymentRecord?

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(spacing: 16) {
                    if !notificationsEnabled {
                        HomeNotificationBannerView()
                    }

                    HomeBalanceSectionView(showBTC: $showBTC, flashScale: flashScale)

                    HomeSyncSpinnerView()

                    if StabilitySurface.current.showsBalanceBar {
                        balanceBarSection
                            .transition(.opacity.combined(with: .scale(scale: 0.98)))
                    }

                    // Funds of a closed channel the total leaves out, until they reach the wallet
                    if let funds = appState.closedChannelFunds {
                        HomeClosedChannelView(funds: funds, btcPrice: appState.btcPrice)
                    }

                    if let state = appState.ownForceCloseState, state.isSlow(now: Date().timeIntervalSince1970),
                       let closeTxid = state.closeTxid {
                        HomeOwnForceCloseView(closeTxid: closeTxid)
                    }

                    // Ticks while a live first-payment invoice holds the open back, so its minutes stay current.
                    // Only with a card, so an empty timeline adds no gap to the stack.
                    if onchainCard != nil {
                        TimelineView(.periodic(
                            from: .now,
                            by: ChannelOpenPolicy
                                .noteRedrawSecs(invoiceSecsLeft: appState.channelOpenService.invoiceSecsLeft())
                        )) { _ in
                            if let onchainCard {
                                HomeSavingsSectionView(card: onchainCard, showBTC: showBTC)
                            }
                        }
                    }

                    PriceChartCard(compact: true)
                        .equatable()
                        .padding(.bottom, 8)

                    if !appState.hasReadyChannel && appState.totalBalanceSats == 0 && !appState.isOpeningChannel {
                        receiveHintText
                    }

                    HomeActionButtonsView(
                        hasReadyChannel: appState.hasReadyChannel,
                        pulseReceive: !appState.hasReadyChannel && appState.totalBalanceSats == 0 && !appState
                            .isOpeningChannel,
                        isOffline: !appState.isOnline,
                        onSend: { showSendSheet = true },
                        onReceive: { showReceiveSheet = true },
                        onBuy: StabilitySurface.current.tradeAction { showBuySheet = true },
                        onSell: StabilitySurface.current.tradeAction { showSellSheet = true }
                    )

                    if stanEnabled {
                        StanHomeButton { showStan = true }
                    }

                    HomeSyncStatusSectionView(onOpenPaymentDetail: { openPaymentDetail() })
                }
                .animation(.easeInOut(duration: 0.3), value: appState.statusMessage)
                .padding(.horizontal)
                .padding(.bottom)
            }
            .scrollBounceBehavior(.always)
            .navigationBarHidden(true)
            .refreshable {
                await appState.userInitiatedRefresh()
                await appState.channelOpenService.refreshFee(balanceSats: appState.spendableOnchainSats)
            }
        }
        .task(id: HomeOnchainReloadKey(appState)) { loadPendingOnchain() }
        .task(id: appState.spendableOnchainSats) {
            await appState.channelOpenService.refreshFee(balanceSats: appState.spendableOnchainSats)
        }
        .task { await presentEmailPromptIfDue() }
        .onAppear {
            checkNotifications()
            emailPromptStore.recordLaunchOnce()
            Task.detached { [appState] in appState.ensureLSPConnected() }
        }
        .onChange(of: scenePhase) {
            if scenePhase == .active {
                checkNotifications()
                Task.detached { [appState] in appState.ensureLSPConnected() }
                Task { await appState.channelOpenService.refreshFee(balanceSats: appState.spendableOnchainSats) }
            }
        }
        .sheet(isPresented: $showStan) {
            StanView { tab in
                showStan = false
                selectTab(tab)
            }
        }
        .onChange(of: appState.isAppLocked || !stanEnabled) {
            if appState.isAppLocked || !stanEnabled { showStan = false }
        }
        .sheet(isPresented: $showSendSheet) { SendView() }
        .sheet(item: $emailPrompt) { EmailPromptSheet(model: $0) }
        .sheet(isPresented: $showReceiveSheet) { ReceiveView() }
        .sheet(isPresented: $showBuySheet) { BuyView(prefillAmountUSD: prefillTradeAmount) }
        .sheet(isPresented: $showSellSheet) { SellView(prefillAmountUSD: prefillTradeAmount) }
        .sheet(item: $tradeRequest) { request in
            if request.direction == .buy {
                BuyView(prefillAmountUSD: request.amountUSD)
            } else {
                SellView(prefillAmountUSD: request.amountUSD)
            }
        }
        .onChange(of: appState.paymentFlash) {
            if appState.paymentFlash {
                withAnimation(.easeOut(duration: 0.3)) { flashScale = 1.08 }
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.3) {
                    withAnimation(.easeInOut(duration: 0.4)) { flashScale = 1.0 }
                }
            }
        }
    }

    // MARK: - Email Prompt

    private var isShowingAnySheet: Bool {
        showStan || showSendSheet || showReceiveSheet || showBuySheet || showSellSheet || tradeRequest != nil
            || paymentCoordinator.paymentId != nil
    }

    /// Runs as the Home `.task`, so leaving Home before the delay ends cancels it.
    private func presentEmailPromptIfDue() async {
        // Wait so the prompt never covers the first look at the balance.
        guard await (try? Task.sleep(for: .seconds(Constants.emailPromptShowDelaySeconds))) != nil,
              EmailPromptPolicy.shouldShow(
                  launches: emailPromptStore.launches,
                  timesShown: emailPromptStore.timesShown,
                  lastShownLaunch: emailPromptStore.lastShownLaunch,
                  hasResponded: emailPromptStore.hasResponded,
                  isAppLocked: appState.isAppLocked,
                  isOtherSheetShowing: isShowingAnySheet
              ) else { return }
        emailPromptStore.recordShown()
        // Built once here, not in the sheet, so Home redraws never rebuild the form state.
        emailPrompt = EmailSettingsModel(
            service: EmailSubmissionService(signer: appState.nodeService),
            store: emailPromptStore,
            onSaved: emailPromptStore.markResponded
        )
    }

    // MARK: - Balance Bar (Stable / Native)

    private var allocation: ChannelAllocation {
        ChannelAllocation(
            stableUSD: appState.stableUSD,
            lightningBalanceSats: appState.lightningBalanceSats,
            btcPrice: appState.btcPrice,
            backingSatsOverride: appState.stableChannel.backingSats
        )
    }

    private var balanceBarSection: some View {
        VStack(spacing: 6) {
            BalanceBarView(
                allocation: allocation,
                maxSellUSD: Double(appState.tradeService?.maxSellCents(
                    sc: appState.stableChannel,
                    price: appState.effectiveTradePrice
                ) ?? 0) / 100,
                isTrading: tradeRequest != nil,
                isOnline: appState.isOnline,
                onDragStarted: { appState.ensureLSPConnected() },
                onTradeRequest: appState.hasReadyChannel ? { request in
                    guard appState.isOnline else { return }
                    tradeRequest = request
                } : nil,
                onEmptyInteraction: {
                    showReceiveSheet = true
                }
            )
            .opacity(appState.isOnline ? 1.0 : 0.85)
            .padding(.horizontal, 24)

            HStack(alignment: .top) {
                VStack(alignment: .leading, spacing: 1) {
                    HStack(spacing: 4) {
                        Image(systemName: "shield.fill")
                            .font(.caption2)
                        Text(String(localized: "label_usd", defaultValue: "USD"))
                            .font(.caption.bold())
                    }
                    .foregroundStyle(.green)
                    RollingDigitLabel(
                        text: showBTC ? "\(allocation.stableSats.btcSpacedFormatted) BTC" : appState.stableUSD
                            .usdFormatted,
                        value: showBTC ? Double(allocation.stableSats) : appState.stableUSD,
                        font: .caption,
                        baseColor: .primary
                    )
                }

                Spacer()

                VStack(alignment: .trailing, spacing: 1) {
                    HStack(spacing: 4) {
                        Text(String(localized: "label_btc", defaultValue: "BTC"))
                            .font(.caption.bold())
                        Image(systemName: "bitcoinsign.circle.fill")
                            .font(.caption2)
                    }
                    .foregroundStyle(.orange)
                    RollingDigitLabel(
                        text: showBTC ? "\(allocation.nativeSats.btcSpacedFormatted) BTC" : allocation.nativeUSD
                            .usdFormatted,
                        value: showBTC ? Double(allocation.nativeSats) : allocation.nativeUSD,
                        font: .caption,
                        baseColor: .primary
                    )
                }
            }
            .onTapGesture {
                withAnimation(.easeInOut(duration: 0.2)) {
                    showBTC.toggle()
                }
            }

            if appState.lspLiquidity.showsUnfundedNote(
                stabilityShown: StabilitySurface.current.showsStablePosition,
                stableUSD: appState.stableChannel.expectedUSD.amount
            ) {
                Text(TradeValidationError.lspSideUnfunded.errorDescription ?? "")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
        }
    }

    // MARK: - Onchain Account

    /// Pending onchain rows reload whenever a payment is saved or confirms, or the onchain balance moves.
    private func loadPendingOnchain() {
        (pendingOnchainReceives, pendingOnchainSends) = appState.paymentQueries.pendingOnchainActivity()
        pendingSpliceRow = appState.spliceTxid.flatMap(appState.paymentQueries.payment(txid:))
    }

    private var onchainCard: HomeOnchainCard? {
        HomeOnchainRows.card(HomeOnchainRows.Inputs(
            appState,
            spliceRow: pendingSpliceRow,
            pendingReceives: pendingOnchainReceives,
            pendingSends: pendingOnchainSends
        ))
    }

    // MARK: - Helpers

    private var receiveHintText: some View {
        Text(String(
            localized: "home_hint_receive",
            defaultValue: "Receive bitcoin over Lightning to get started"
        ))
        .font(.caption)
        .foregroundStyle(.secondary)
        .padding(.bottom, 4)
    }

    private func checkNotifications() {
        UNUserNotificationCenter.current().getNotificationSettings { settings in
            DispatchQueue.main.async {
                notificationsEnabled = settings.authorizationStatus == .authorized
            }
        }
    }

    private func openPaymentDetail() {
        let shownRowId = appState.receivedBanner?.paymentRowId(showing: appState.statusMessage)
        guard let payment = shownRowId.flatMap({ try? appState.paymentQueries.payment(byId: $0) })
            ?? appState.paymentQueries.latestReceivedPayment() else { return }
        paymentCoordinator.open(payment)
    }
}
