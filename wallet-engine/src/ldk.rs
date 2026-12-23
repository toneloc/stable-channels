//! The real Lightning node.

use crate::config::{EngineConfig, LspPeer};
use crate::node::*;
use crate::receive::{FIRST_INVOICE_EXPIRY_SECS, INVOICE_EXPIRY_SECS};
use crate::recovery::{sweep, RecoveryKeys};
use crate::safe_node::SafeNode;
use crate::wallet::unix_now;
use ldk_node::bip39::Mnemonic;
use ldk_node::bitcoin::address::ParseError;
use ldk_node::bitcoin::consensus::encode::deserialize_hex;
use ldk_node::bitcoin::secp256k1::PublicKey;
use ldk_node::bitcoin::{Address, Transaction};
use ldk_node::config::{AnchorChannelsConfig, Config};
use ldk_node::entropy::NodeEntropy;
use ldk_node::lightning::events::ClosureReason;
use ldk_node::lightning::ln::channel_state::ChannelShutdownState;
use ldk_node::lightning::ln::channelmanager::PaymentId;
use ldk_node::lightning::ln::types::ChannelId;
use ldk_node::lightning::offers::offer::Offer;
use ldk_node::lightning::routing::router::RouteParametersConfig;
use ldk_node::lightning::types::payment::{PaymentHash, PaymentPreimage};
use ldk_node::lightning_invoice::{Bolt11Invoice, Bolt11InvoiceDescription, Description};
use ldk_node::logger::LogLevel;
use ldk_node::payment::{
    ConfirmationStatus, PaymentDetails, PaymentDirection, PaymentKind, PaymentStatus,
};
use ldk_node::{
    Builder, ChannelDetails, CustomTlvRecord, Event, LightningBalance, NodeError,
    PendingSweepBalance, UserChannelId,
};
use rusqlite::{Connection, OpenFlags};
use sc_force_close::{build_force_close, StoredValue};
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::OnceLock;

/// Kept on-chain for each channel with anyone but the LSP, to pay for closing it.
const ANCHOR_RESERVE_SATS: u64 = 25_000;
/// What the payer sees.
const DESCRIPTION: &str = "Stable Channels";
/// A payment that is still open and in no channel after this time never left. The node itself gives up after seconds.
const FORGOTTEN_AFTER_SECS: u64 = 60 * 60;

pub struct LdkNode {
    node: SafeNode,
    lsp: LspPeer,
    seed: [u8; 64],
    store: PathBuf,
    /// Made on first use: a thousand keys take a moment.
    recovery: OnceLock<Option<RecoveryKeys>>,
}

impl LdkNode {
    pub fn build(
        config: &EngineConfig,
        chain_url: &str,
        words: &Mnemonic,
        scan: bool,
    ) -> Result<Self, StartError> {
        let mut builder = Builder::from_config(Config {
            anchor_channels_config: Some(AnchorChannelsConfig {
                trusted_peers_no_reserve: vec![config.lsp.node_id],
                per_channel_reserve_sats: ANCHOR_RESERVE_SATS,
            }),
            ..Default::default()
        });
        builder.set_network(config.network);
        builder.set_storage_dir_path(config.node_dir().to_string_lossy().into_owned());
        builder.set_filesystem_logger(None, Some(LogLevel::Info));
        builder.set_chain_source_esplora(chain_url.to_string(), None);
        if let Some(url) = &config.gossip_url {
            builder.set_gossip_source_rgs(url.clone());
        }
        // This also lets the LSP open a channel that is ready before it is confirmed.
        builder.set_liquidity_source_lsps2(config.lsp.node_id, config.lsp.address.clone(), None);
        if scan {
            builder.set_wallet_recovery_mode();
        }
        let entropy = NodeEntropy::from_bip39_mnemonic(words.clone(), None);
        let node = SafeNode::build(&mut builder, entropy, config.node_dir()).map_err(
            |(error, cause)| StartError {
                reason: format!("The wallet could not be opened: {error}"),
                cause,
            },
        )?;
        Ok(Self {
            node,
            lsp: config.lsp.clone(),
            seed: words.to_seed(""),
            store: config.node_store(),
            recovery: OnceLock::new(),
        })
    }

    pub fn start(&self) -> Result<(), StartError> {
        self.node.start().map_err(|error| {
            let reason = match error {
                NodeError::FeerateEstimationUpdateFailed
                | NodeError::FeerateEstimationUpdateTimeout => {
                    "The block explorer does not answer.".to_string()
                }
                other => format!("The wallet could not start: {other}"),
            };
            StartError {
                reason,
                cause: Cause::Network,
            }
        })
    }
}

impl LdkNode {
    fn address(&self, address: &str) -> Result<Address, ParseError> {
        Address::from_str(address)?.require_network(self.node.config().network)
    }

    /// Until a payment has failed for good, its sats are missing from the balance and may come back.
    fn state(&self, payment: &PaymentDetails) -> PaymentState {
        let nothing_waits = || {
            let channels = self.node.list_channels();
            channels.is_empty() || channels.iter().any(|channel| channel.is_usable)
        };
        payment_state(
            payment.status,
            unix_now().abs_diff(payment.latest_update_timestamp as i64),
            || self.is_held(&payment.kind),
            nothing_waits,
        )
    }

    /// Whether a channel still holds this payment, so it can go either way.
    fn is_held(&self, kind: &PaymentKind) -> bool {
        let hash = match kind {
            PaymentKind::Bolt11 { hash, .. } | PaymentKind::Spontaneous { hash, .. } => Some(hash),
            PaymentKind::Bolt12Offer { hash, .. } | PaymentKind::Bolt12Refund { hash, .. } => {
                hash.as_ref()
            }
            _ => None,
        };
        let balances = || self.node.list_balances().lightning_balances;
        hash.is_some_and(|hash| still_held(hash, &balances()))
    }

    fn recovery(&self) -> Option<&RecoveryKeys> {
        let keys = self.recovery.get_or_init(|| RecoveryKeys::new(&self.seed));
        keys.as_ref()
    }
}

impl Lightning for LdkNode {
    fn node_id(&self) -> String {
        self.node.node_id().to_string()
    }

    fn next_event(&self) -> Option<NodeEvent> {
        self.node.next_event().map(node_event)
    }

    fn event_handled(&self) -> Result<(), String> {
        self.node.event_handled().map_err(text)
    }

    fn channels(&self) -> Vec<ChannelView> {
        self.node.list_channels().iter().map(channel_view).collect()
    }

    fn onchain(&self) -> OnchainView {
        let balances = self.node.list_balances();
        OnchainView {
            total_sats: balances.total_onchain_balance_sats,
            spendable_sats: balances.spendable_onchain_balance_sats,
        }
    }

    fn onchain_txs(&self) -> Vec<OnchainTx> {
        self.node
            .list_payments()
            .iter()
            .filter_map(onchain_tx)
            .collect()
    }

    fn closing_parts(&self) -> Vec<ClosingPart> {
        let balances = self.node.list_balances();
        let closing = balances.lightning_balances.iter().filter_map(closing_part);
        let sweeps = &balances.pending_balances_from_channel_closures;
        closing
            .chain(sweeps.iter().filter_map(sweep_part))
            .collect()
    }

    fn height(&self) -> u32 {
        self.node.status().current_best_block.height
    }

    fn sync(&self) -> Result<(), String> {
        self.node.sync_wallets().map_err(text)
    }

    fn payment(&self, payment_id: &str) -> Option<PaymentView> {
        let id: [u8; 32] = hex::decode(payment_id).ok()?.try_into().ok()?;
        if let Some(payment) = self.node.payment(&PaymentId(id)) {
            return Some(PaymentView {
                state: self.state(&payment),
                amount_msat: payment.amount_msat,
                fee_msat: payment.fee_paid_msat,
            });
        }
        // The node could not save its row, but the payment left.
        let balances = self.node.list_balances().lightning_balances;
        lists(&PaymentHash(id), &balances).then_some(PaymentView {
            state: PaymentState::Pending,
            amount_msat: None,
            fee_msat: None,
        })
    }

    fn outbound_in_flight(&self) -> bool {
        let open = self.node.list_payments_with_filter(|payment| {
            payment.direction == PaymentDirection::Outbound
                && payment.status == PaymentStatus::Pending
                && !matches!(payment.kind, PaymentKind::Onchain { .. })
        });
        let undecided = |payment: &PaymentDetails| self.state(payment) == PaymentState::Pending;
        open.iter().any(undecided) || any_held(&self.node.list_balances().lightning_balances)
    }

    fn last_chain_check(&self) -> Option<u64> {
        self.node.status().latest_lightning_wallet_sync_timestamp
    }

    fn lsp_connected(&self) -> bool {
        self.node
            .list_peers()
            .iter()
            .any(|peer| peer.node_id == self.lsp.node_id && peer.is_connected)
    }

    fn connect_lsp(&self) -> Result<(), String> {
        self.node
            .connect(self.lsp.node_id, self.lsp.address.clone(), true)
            .map_err(text)
    }

    /// The node keeps calling every peer it ever knew.
    fn forget_earlier_lsps(&self) -> bool {
        let channels = self.node.list_channels();
        let mut found = false;
        for peer in self.node.list_peers() {
            let needed = peer.node_id == self.lsp.node_id
                || channels
                    .iter()
                    .any(|channel| channel.counterparty_node_id == peer.node_id);
            if !needed {
                found = true;
                let _ = self.node.disconnect(peer.node_id);
            }
        }
        found
    }

    fn reaches(&self, lsp: &LspPeer) -> Result<(), String> {
        // An open connection would answer for an address that is wrong.
        let _ = self.node.disconnect(lsp.node_id);
        self.node
            .connect(lsp.node_id, lsp.address.clone(), false)
            .map_err(text)
    }

    fn broken(&self) -> Option<Broken> {
        self.node.broken()
    }

    fn stop(&self) {
        self.node.stop();
    }

    fn recovery_key(&self, script_hex: &str) -> Option<u16> {
        self.recovery()?.find(script_hex)
    }

    fn sweep_lost(
        &self,
        key_index: u16,
        from: &Outpoint,
        sats: u64,
        address: &str,
        rate: f64,
    ) -> Option<SweepTx> {
        let address = self.address(address).ok()?;
        sweep(self.recovery()?, key_index, from, sats, &address, rate)
    }

    fn sign(&self, message: &[u8]) -> String {
        self.node.sign_message(message)
    }

    fn verify(&self, message: &[u8], signature: &str, node_id: &str) -> bool {
        PublicKey::from_str(node_id)
            .is_ok_and(|key| self.node.verify_signature(message, signature, &key))
    }

    fn keysend(&self, payment: &Keysend) -> Result<(), SendFailure> {
        let to = PublicKey::from_str(&payment.to).map_err(not_sent)?;
        let record = CustomTlvRecord {
            type_num: payment.record_type,
            value: payment.record.clone(),
        };
        self.node
            .spontaneous_payment()
            .send_with_preimage_and_custom_tlvs(
                payment.amount_msat,
                to,
                vec![record],
                PaymentPreimage(payment.preimage),
                None,
            )
            .map(|_| ())
            .map_err(send_failure)
    }

    fn pay_invoice(
        &self,
        invoice: &str,
        amount_msat: Option<u64>,
        max_fee_msat: u64,
    ) -> Result<(), SendFailure> {
        let invoice = Bolt11Invoice::from_str(invoice).map_err(not_sent)?;
        let payments = self.node.bolt11_payment();
        let sent = match amount_msat {
            Some(msat) => payments.send_using_amount(&invoice, msat, capped(max_fee_msat)),
            None => payments.send(&invoice, capped(max_fee_msat)),
        };
        sent.map(|_| ()).map_err(send_failure)
    }

    fn pay_offer(
        &self,
        offer: &str,
        amount_msat: u64,
        max_fee_msat: u64,
    ) -> Result<String, SendFailure> {
        let offer =
            Offer::from_str(offer).map_err(|error| SendFailure::NotSent(format!("{error:?}")))?;
        self.node
            .bolt12_payment()
            .send_using_amount(&offer, amount_msat, None, None, capped(max_fee_msat))
            .map(|id| hex::encode(id.0))
            .map_err(send_failure)
    }

    fn send_onchain(&self, address: &str, sats: Option<u64>) -> Result<String, SendFailure> {
        let address = self.address(address).map_err(not_sent)?;
        let payments = self.node.onchain_payment();
        let sent = match sats {
            Some(sats) => payments.send_to_address(&address, sats, None),
            None => payments.send_all_to_address(&address, true, None),
        };
        // Broadcasting is the node's last step here, so an error always means that nothing left.
        sent.map(|txid| txid.to_string()).map_err(not_sent)
    }

    fn open_channel(&self) -> Result<String, SendFailure> {
        self.node
            .open_0reserve_channel_with_all(self.lsp.node_id, self.lsp.address.clone(), None, None)
            .map(|id| id.0.to_string())
            .map_err(|error| match error {
                NodeError::NotRunning
                | NodeError::ConnectionFailed
                | NodeError::InsufficientFunds
                | NodeError::InvalidAmount
                | NodeError::ChannelCreationFailed => SendFailure::NotSent(error.to_string()),
                other => SendFailure::Unknown(other.to_string()),
            })
    }

    fn move_in(&self, user_channel_id: &str) -> Result<(), String> {
        let id = channel_id(user_channel_id)?;
        self.node
            .splice_in_with_all(&id, self.lsp.node_id)
            .map_err(text)
    }

    fn move_out(&self, user_channel_id: &str, address: &str, sats: u64) -> Result<(), String> {
        let id = channel_id(user_channel_id)?;
        let address = self.address(address).map_err(text)?;
        self.node
            .splice_out(&id, self.lsp.node_id, &address, sats)
            .map_err(text)
    }

    fn close(&self, user_channel_id: &str, force: bool) -> Result<(), String> {
        let id = channel_id(user_channel_id)?;
        let closed = if force {
            self.node.force_close_channel(&id, self.lsp.node_id, None)
        } else {
            self.node.close_channel(&id, self.lsp.node_id)
        };
        closed.map_err(text)
    }

    fn close_txs(&self, channel_id: &str) -> Result<CloseTxs, String> {
        let listed = |channel: &ChannelDetails| channel.channel_id.to_string() == channel_id;
        if self.node.list_channels().iter().any(listed) {
            return Err("the channel is still open".to_string());
        }
        let stored = stored_monitors(&self.store).map_err(text)?;
        let built = build_force_close(channel_id.to_string(), self.seed.to_vec(), stored);
        let close = built.map_err(text)?;
        let tx: Transaction = deserialize_hex(&close.close_tx_hex).map_err(text)?;
        let spends = tx.input.first().ok_or("the close spends nothing")?;
        Ok(CloseTxs {
            txid: close.close_txid,
            funding: Outpoint {
                txid: spends.previous_output.txid.to_string(),
                vout: spends.previous_output.vout,
            },
            hex: close.close_tx_hex,
            bump_hex: close.anchor_child_hex,
        })
    }

    fn invoice(&self, amount_msat: Option<u64>) -> Result<String, String> {
        let payments = self.node.bolt11_payment();
        let made = match amount_msat {
            Some(msat) => payments.receive(msat, &description()?, INVOICE_EXPIRY_SECS),
            None => payments.receive_variable_amount(&description()?, INVOICE_EXPIRY_SECS),
        };
        made.map(|invoice| invoice.to_string()).map_err(text)
    }

    fn first_payment_invoice(&self, amount_msat: u64, max_fee_msat: u64) -> Result<String, String> {
        self.node
            .bolt11_payment()
            .receive_via_jit_channel(
                amount_msat,
                &description()?,
                FIRST_INVOICE_EXPIRY_SECS,
                Some(max_fee_msat),
            )
            .map(|invoice| invoice.to_string())
            .map_err(text)
    }

    fn offer(&self) -> Result<String, String> {
        let made = self
            .node
            .bolt12_payment()
            .receive_variable_amount(DESCRIPTION, None);
        made.map(|offer| offer.to_string()).map_err(text)
    }

    fn new_address(&self) -> Result<String, String> {
        self.node
            .onchain_payment()
            .new_address()
            .map(|address| address.to_string())
            .map_err(text)
    }
}

fn description() -> Result<Bolt11InvoiceDescription, String> {
    Description::new(DESCRIPTION.to_string())
        .map(Bolt11InvoiceDescription::Direct)
        .map_err(text)
}

fn capped(max_fee_msat: u64) -> Option<RouteParametersConfig> {
    Some(RouteParametersConfig {
        max_total_routing_fee_msat: Some(max_fee_msat),
        ..Default::default()
    })
}

fn text(error: impl Display) -> String {
    error.to_string()
}

fn not_sent(error: impl Display) -> SendFailure {
    SendFailure::NotSent(error.to_string())
}

/// Only errors that the node returns before a payment leaves count as "not sent"; every other one is open.
fn send_failure(error: NodeError) -> SendFailure {
    match error {
        NodeError::NotRunning
        | NodeError::PaymentSendingFailed
        | NodeError::InvoiceRequestCreationFailed
        | NodeError::InvalidCustomTlvs
        | NodeError::InvalidAmount
        | NodeError::InvalidInvoice
        | NodeError::InvalidOffer
        | NodeError::InvalidQuantity
        | NodeError::UnsupportedCurrency
        | NodeError::InsufficientFunds => SendFailure::NotSent(error.to_string()),
        other => SendFailure::Unknown(other.to_string()),
    }
}

fn channel_id(user_channel_id: &str) -> Result<UserChannelId, String> {
    user_channel_id.parse().map(UserChannelId).map_err(text)
}

/// The node's stored channel states and their newest updates. One query, so they belong together.
fn stored_monitors(store: &Path) -> rusqlite::Result<Vec<StoredValue>> {
    let conn = Connection::open_with_flags(store, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut statement = conn.prepare("SELECT primary_namespace, secondary_namespace, key, value FROM ldk_node_data WHERE primary_namespace IN ('monitors', 'monitor_updates')")?;
    let rows = statement.query_map([], |row| {
        Ok(StoredValue {
            primary_namespace: row.get(0)?,
            secondary_namespace: row.get(1)?,
            key: row.get(2)?,
            value: row.get(3)?,
        })
    })?;
    rows.collect()
}

fn onchain_tx(payment: &PaymentDetails) -> Option<OnchainTx> {
    let PaymentKind::Onchain { txid, status } = &payment.kind else {
        return None;
    };
    let (height, block_time) = match status {
        ConfirmationStatus::Confirmed {
            height, timestamp, ..
        } => (Some(*height), Some(*timestamp)),
        ConfirmationStatus::Unconfirmed => (None, None),
    };
    Some(OnchainTx {
        txid: txid.to_string(),
        incoming: payment.direction == PaymentDirection::Inbound,
        sats: payment.amount_msat.unwrap_or(0) / 1000,
        fee_sats: payment.fee_paid_msat.unwrap_or(0) / 1000,
        height,
        seen_at: block_time.unwrap_or(payment.latest_update_timestamp) as i64,
    })
}

/// `held`: a channel has it. `nothing_waits`: no payment is left that the provider has to be there for.
fn payment_state(
    status: PaymentStatus,
    age_secs: u64,
    held: impl Fn() -> bool,
    nothing_waits: impl Fn() -> bool,
) -> PaymentState {
    match status {
        PaymentStatus::Succeeded => PaymentState::Succeeded,
        // A payment back with the same hash also makes the node say this, while its own is still open.
        PaymentStatus::Failed if !held() => PaymentState::Failed,
        PaymentStatus::Pending
            if age_secs >= FORGOTTEN_AFTER_SECS && nothing_waits() && !held() =>
        {
            PaymentState::Failed
        }
        PaymentStatus::Failed | PaymentStatus::Pending => PaymentState::Pending,
    }
}

/// The hash of an own payment that this balance is about.
fn held_hash(balance: &LightningBalance) -> Option<&PaymentHash> {
    match balance {
        LightningBalance::MaybeTimeoutClaimableHTLC {
            payment_hash,
            outbound_payment: true,
            ..
        } => Some(payment_hash),
        _ => None,
    }
}

/// Whether the channel holds an own payment that is too small to be listed.
fn holds_a_small_one(balance: &LightningBalance) -> bool {
    matches!(balance, LightningBalance::ClaimableOnChannelClose { outbound_payment_htlc_rounded_msat, .. } if *outbound_payment_htlc_rounded_msat > 0)
}

/// Whether the channel holds this very payment. A small one is never listed.
fn lists(hash: &PaymentHash, balances: &[LightningBalance]) -> bool {
    let mut all = balances.iter();
    all.any(|balance| held_hash(balance) == Some(hash))
}

/// A small one that is not listed could be this one.
fn still_held(hash: &PaymentHash, balances: &[LightningBalance]) -> bool {
    lists(hash, balances) || balances.iter().any(holds_a_small_one)
}

fn any_held(balances: &[LightningBalance]) -> bool {
    let mut all = balances.iter();
    all.any(|balance| held_hash(balance).is_some() || holds_a_small_one(balance))
}

fn closing_part(balance: &LightningBalance) -> Option<ClosingPart> {
    let part = |channel_id: &ChannelId, sats: &u64, state| {
        Some(ClosingPart {
            channel_id: Some(channel_id.to_string()),
            sats: *sats,
            state,
        })
    };
    match balance {
        LightningBalance::ClaimableOnChannelClose {
            channel_id,
            amount_satoshis,
            ..
        } => part(channel_id, amount_satoshis, ClosingState::NotOnChain),
        LightningBalance::ClaimableAwaitingConfirmations {
            channel_id,
            amount_satoshis,
            confirmation_height,
            source,
            ..
        } => {
            let state = confirmed_close(&format!("{source:?}"), *confirmation_height);
            part(channel_id, amount_satoshis, state)
        }
        LightningBalance::ContentiousClaimable {
            channel_id,
            amount_satoshis,
            ..
        }
        | LightningBalance::CounterpartyRevokedOutputClaimable {
            channel_id,
            amount_satoshis,
            ..
        }
        | LightningBalance::MaybeTimeoutClaimableHTLC {
            channel_id,
            amount_satoshis,
            outbound_payment: false,
            ..
        } => part(channel_id, amount_satoshis, ClosingState::Disputed),
        // The wallet's own unfinished payment, or one it can only claim with a preimage it lacks.
        LightningBalance::MaybeTimeoutClaimableHTLC { .. }
        | LightningBalance::MaybePreimageClaimableHTLC { .. } => None,
    }
}

/// The node does not export the type of `source`, only its name.
fn confirmed_close(source: &str, height: u32) -> ClosingState {
    match source {
        "CoopClose" => ClosingState::PaidDirectly,
        _ => ClosingState::Locked { until: height },
    }
}

fn sweep_part(sweep: &PendingSweepBalance) -> Option<ClosingPart> {
    let (channel_id, sats, txid) = match sweep {
        PendingSweepBalance::PendingBroadcast {
            channel_id,
            amount_satoshis,
        } => (channel_id, amount_satoshis, None),
        PendingSweepBalance::BroadcastAwaitingConfirmation {
            channel_id,
            amount_satoshis,
            latest_spending_txid,
            ..
        }
        // Confirmed, but the on-chain wallet may not have read that block yet.
        | PendingSweepBalance::AwaitingThresholdConfirmations {
            channel_id,
            amount_satoshis,
            latest_spending_txid,
            ..
        } => (channel_id, amount_satoshis, Some(latest_spending_txid)),
    };
    Some(ClosingPart {
        channel_id: channel_id.map(|id| id.to_string()),
        sats: *sats,
        state: ClosingState::Sweep {
            txid: txid.map(|txid| txid.to_string()),
        },
    })
}

fn channel_view(channel: &ChannelDetails) -> ChannelView {
    let spendable_sats = channel.outbound_capacity_msat / 1000;
    ChannelView {
        user_channel_id: channel.user_channel_id.0.to_string(),
        channel_id: channel.channel_id.to_string(),
        counterparty: channel.counterparty_node_id.to_string(),
        ready: channel.is_channel_ready,
        usable: channel.is_usable,
        // The reserve cannot be sent, but it is the user's money all the same.
        receiver_sats: spendable_sats + channel.unspendable_punishment_reserve.unwrap_or(0),
        spendable_sats,
        lsp_sats: channel.inbound_capacity_msat / 1000,
        value_sats: channel.channel_value_sats,
        funding: channel.funding_txo.map(outpoint),
        confirmations: channel.confirmations.unwrap_or(0),
        confirmations_required: channel.confirmations_required,
        outbound: channel.is_outbound,
        shutting_down: channel
            .channel_shutdown_state
            .is_some_and(|state| state != ChannelShutdownState::NotShuttingDown),
        lock_blocks: channel.force_close_spend_delay,
    }
}

fn outpoint(funding: ldk_node::bitcoin::OutPoint) -> Outpoint {
    Outpoint {
        txid: funding.txid.to_string(),
        vout: funding.vout,
    }
}

fn is_agreed(reason: &ClosureReason) -> bool {
    matches!(
        reason,
        ClosureReason::LegacyCooperativeClosure
            | ClosureReason::CounterpartyInitiatedCooperativeClosure
            | ClosureReason::LocallyInitiatedCooperativeClosure
    )
}

fn node_event(event: Event) -> NodeEvent {
    let id = |payment_id: Option<PaymentId>, hash: Option<PaymentHash>| {
        let bytes = payment_id.map(|id| id.0).or(hash.map(|hash| hash.0));
        hex::encode(bytes.unwrap_or_default())
    };
    let channel = |id: UserChannelId| id.0.to_string();
    match event {
        Event::PaymentSuccessful {
            payment_id,
            payment_hash,
            fee_paid_msat,
            ..
        } => NodeEvent::PaymentSucceeded {
            payment_id: id(payment_id, Some(payment_hash)),
            fee_msat: fee_paid_msat,
        },
        Event::PaymentFailed {
            payment_id,
            payment_hash,
            reason,
        } => NodeEvent::PaymentFailed {
            payment_id: id(payment_id, payment_hash),
            reason: reason.map(|reason| format!("{reason:?}")),
        },
        Event::PaymentReceived {
            payment_id,
            payment_hash,
            amount_msat,
            custom_records,
        } => NodeEvent::PaymentReceived {
            payment_id: id(payment_id, Some(payment_hash)),
            amount_msat,
            records: custom_records
                .into_iter()
                .map(|record| (record.type_num, record.value))
                .collect(),
        },
        Event::ChannelPending {
            user_channel_id,
            funding_txo,
            ..
        } => NodeEvent::ChannelPending {
            user_channel_id: channel(user_channel_id),
            funding: outpoint(funding_txo),
        },
        Event::ChannelReady {
            user_channel_id, ..
        } => NodeEvent::ChannelReady {
            user_channel_id: channel(user_channel_id),
        },
        Event::ChannelClosed {
            user_channel_id,
            channel_id,
            reason,
            ..
        } => NodeEvent::ChannelClosed {
            user_channel_id: channel(user_channel_id),
            channel_id: channel_id.to_string(),
            agreed: reason.as_ref().is_some_and(is_agreed),
            reason: reason.map(|reason| reason.to_string()).unwrap_or_default(),
        },
        Event::SpliceNegotiated {
            user_channel_id,
            new_funding_txo,
            ..
        } => NodeEvent::SpliceNegotiated {
            user_channel_id: channel(user_channel_id),
            funding: outpoint(new_funding_txo),
        },
        Event::SpliceNegotiationFailed {
            user_channel_id, ..
        } => NodeEvent::SpliceFailed {
            user_channel_id: channel(user_channel_id),
        },
        other => NodeEvent::Other(format!("{other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seed::parse_words;
    use ldk_node::io::sqlite_store::{SqliteStore, KV_TABLE_NAME, SQLITE_DB_FILE_NAME};
    use ldk_node::lightning::ln::types::ChannelId;
    use ldk_node::lightning::util::persist::KVStoreSync;

    const WORDS: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
    const OTHER: &str =
        "legal winner thank year wave sausage worth useful legal winner thank yellow";

    fn node(folder: &std::path::Path, words: &str) -> LdkNode {
        let config = EngineConfig {
            gossip_url: None,
            ..EngineConfig::standard(folder.to_path_buf())
        };
        // Nothing listens there, so no test ever reaches the network.
        LdkNode::build(
            &config,
            "http://127.0.0.1:1",
            &parse_words(words).unwrap(),
            false,
        )
        .unwrap()
    }

    #[test]
    fn the_same_words_give_the_same_node() {
        let folders = [(); 3].map(|()| tempfile::tempdir().unwrap());
        let first = node(folders[0].path(), WORDS);
        assert_eq!(first.node_id(), node(folders[1].path(), WORDS).node_id());
        assert_ne!(first.node_id(), node(folders[2].path(), OTHER).node_id());
        let signature = first.sign(b"hello");
        assert!(first.verify(b"hello", &signature, &first.node_id()));
        assert!(!first.verify(b"hellO", &signature, &first.node_id()));
        assert!(!first.verify(b"hello", &signature, "nonsense"));
        assert_eq!(
            (
                first.channels(),
                first.outbound_in_flight(),
                first.last_chain_check()
            ),
            (vec![], false, None)
        );
        assert_eq!(
            (first.payment("nonsense"), first.payment(&"01".repeat(32))),
            (None, None)
        );
    }

    #[test]
    fn a_node_without_an_explorer_does_not_start() {
        let folder = tempfile::tempdir().unwrap();
        let node = node(folder.path(), WORDS);
        let error = node.start().unwrap_err();
        assert!(error.reason.contains("block explorer"), "{}", error.reason);
        node.stop();
    }

    #[test]
    fn events_keep_their_ids() {
        let hash = PaymentHash([7; 32]);
        let sent = |payment_id| Event::PaymentSuccessful {
            payment_id,
            payment_hash: hash,
            payment_preimage: None,
            fee_paid_msat: Some(12),
            bolt12_invoice: None,
        };
        let expected = |byte: &str| NodeEvent::PaymentSucceeded {
            payment_id: byte.repeat(32),
            fee_msat: Some(12),
        };
        assert_eq!(node_event(sent(Some(PaymentId([9; 32])))), expected("09"));
        assert_eq!(node_event(sent(None)), expected("07"));
        let received = Event::PaymentReceived {
            payment_id: None,
            payment_hash: hash,
            amount_msat: 1,
            custom_records: vec![CustomTlvRecord {
                type_num: 13377331,
                value: b"hi".to_vec(),
            }],
        };
        assert_eq!(
            node_event(received),
            NodeEvent::PaymentReceived {
                payment_id: "07".repeat(32),
                amount_msat: 1,
                records: vec![(13377331, b"hi".to_vec())]
            }
        );
        let closed = Event::ChannelClosed {
            channel_id: ChannelId([1; 32]),
            user_channel_id: UserChannelId(u128::MAX),
            counterparty_node_id: None,
            reason: None,
        };
        assert!(
            matches!(node_event(closed), NodeEvent::ChannelClosed { user_channel_id, .. } if user_channel_id == u128::MAX.to_string())
        );
    }

    #[test]
    fn splices_and_closes_say_what_they_are() {
        let funding = ldk_node::bitcoin::OutPoint {
            txid: "ab".repeat(32).parse().unwrap(),
            vout: 2,
        };
        let peer = PublicKey::from_str(stable_channels::constants::DEFAULT_LSP_PUBKEY).unwrap();
        let (channel_id, id) = (ChannelId([1; 32]), UserChannelId(7));
        let negotiated = Event::SpliceNegotiated {
            channel_id,
            user_channel_id: id,
            counterparty_node_id: peer,
            new_funding_txo: funding,
        };
        let expected = NodeEvent::SpliceNegotiated {
            user_channel_id: "7".to_string(),
            funding: Outpoint {
                txid: "ab".repeat(32),
                vout: 2,
            },
        };
        assert_eq!(node_event(negotiated), expected);
        let failed = Event::SpliceNegotiationFailed {
            channel_id,
            user_channel_id: id,
            counterparty_node_id: peer,
        };
        let expected = NodeEvent::SpliceFailed {
            user_channel_id: "7".to_string(),
        };
        assert_eq!(node_event(failed), expected);
        for (reason, by_both) in [
            (ClosureReason::CounterpartyInitiatedCooperativeClosure, true),
            (ClosureReason::LocallyInitiatedCooperativeClosure, true),
            (ClosureReason::CommitmentTxConfirmed, false),
        ] {
            let closed = Event::ChannelClosed {
                channel_id,
                user_channel_id: id,
                counterparty_node_id: Some(peer),
                reason: Some(reason),
            };
            assert!(
                matches!(node_event(closed), NodeEvent::ChannelClosed { agreed, channel_id, .. } if agreed == by_both && channel_id == "01".repeat(32))
            );
        }
    }

    #[test]
    fn money_of_a_closing_channel_says_where_it_is() {
        let channel_id = ChannelId([1; 32]);
        let peer = PublicKey::from_str(stable_channels::constants::DEFAULT_LSP_PUBKEY).unwrap();
        let revoked = LightningBalance::CounterpartyRevokedOutputClaimable {
            channel_id,
            counterparty_node_id: peer,
            amount_satoshis: 700,
        };
        assert_eq!(
            closing_part(&revoked),
            Some(ClosingPart {
                channel_id: Some("01".repeat(32)),
                sats: 700,
                state: ClosingState::Disputed
            })
        );
        assert_eq!(
            confirmed_close("CoopClose", 900),
            ClosingState::PaidDirectly
        );
        assert_eq!(
            confirmed_close("HolderForceClosed", 900),
            ClosingState::Locked { until: 900 }
        );
        let txid = "ab".repeat(32);
        let sent = PendingSweepBalance::BroadcastAwaitingConfirmation {
            channel_id: None,
            latest_broadcast_height: 1,
            latest_spending_txid: txid.parse().unwrap(),
            amount_satoshis: 5,
        };
        assert_eq!(
            sweep_part(&sent).unwrap().state,
            ClosingState::Sweep { txid: Some(txid) }
        );
    }

    #[test]
    fn a_close_needs_the_stored_channel() {
        let folder = tempfile::tempdir().unwrap();
        let node = node(folder.path(), WORDS);
        assert_eq!(
            node.close_txs(&"01".repeat(32)),
            Err("ChannelNotFound".to_string())
        );
    }

    #[test]
    fn only_a_certain_failure_counts_as_not_sent() {
        for error in [
            NodeError::PaymentSendingFailed,
            NodeError::NotRunning,
            NodeError::InvalidInvoice,
            NodeError::InsufficientFunds,
        ] {
            assert!(
                matches!(send_failure(error), SendFailure::NotSent(_)),
                "{error:?}"
            );
        }
        for error in [
            NodeError::PersistenceFailed,
            NodeError::DuplicatePayment,
            NodeError::WalletOperationTimeout,
        ] {
            assert!(
                matches!(send_failure(error), SendFailure::Unknown(_)),
                "{error:?}"
            );
        }
    }

    #[test]
    fn data_that_cannot_be_opened_is_told_apart_from_a_network_that_does_not_answer() {
        let folder = tempfile::tempdir().unwrap();
        let error = node(folder.path(), WORDS).start().unwrap_err();
        assert_eq!(error.cause, Cause::Network, "{}", error.reason);
        let config = EngineConfig::standard(folder.path().to_path_buf());
        std::fs::write(config.node_store(), [7; 20_000]).unwrap();
        let words = parse_words(WORDS).unwrap();
        let built = LdkNode::build(&config, "http://127.0.0.1:1", &words, false);
        assert_eq!(built.err().unwrap().cause, Cause::Computer);
    }

    /// SQLite finds nothing wrong with such a file.
    #[test]
    fn data_that_makes_no_sense_is_told_apart_from_a_disk_that_does_not_answer() {
        let folder = tempfile::tempdir().unwrap();
        drop(node(folder.path(), WORDS));
        let config = EngineConfig::standard(folder.path().to_path_buf());
        let (file, table) = (SQLITE_DB_FILE_NAME.to_string(), KV_TABLE_NAME.to_string());
        let store = SqliteStore::new(config.node_dir(), Some(file), Some(table)).unwrap();
        KVStoreSync::write(&store, "", "", "manager", vec![0, 1]).unwrap();
        drop(store);
        let words = parse_words(WORDS).unwrap();
        let built = LdkNode::build(&config, "http://127.0.0.1:1", &words, false);
        assert_eq!(built.err().unwrap().cause, Cause::Data);
    }

    /// ldk-node starts over with an empty list of channels when it can't read the old one.
    #[test]
    fn a_channel_list_that_can_not_be_read_stops_the_start() {
        let folder = tempfile::tempdir().unwrap();
        drop(node(folder.path(), WORDS));
        let config = EngineConfig::standard(folder.path().to_path_buf());
        let (file, table) = (SQLITE_DB_FILE_NAME.to_string(), KV_TABLE_NAME.to_string());
        let store = SqliteStore::new(config.node_dir(), Some(file), Some(table)).unwrap();
        KVStoreSync::write(&store, "", "", "manager", vec![0, 1]).unwrap();
        drop(store);
        let rows = Connection::open(config.node_store()).unwrap();
        // Text where bytes belong is an error for every reader, like a sector that is gone.
        rows.execute(
            "UPDATE ldk_node_data SET value = 'text' WHERE key = 'manager'",
            [],
        )
        .unwrap();
        let words = parse_words(WORDS).unwrap();
        let built = LdkNode::build(&config, "http://127.0.0.1:1", &words, false);
        assert_eq!(built.err().unwrap().cause, Cause::Computer);
        let kept: String = rows
            .query_row(
                "SELECT value FROM ldk_node_data WHERE key = 'manager'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(kept, "text");
    }

    /// Nothing changes the node's row of a payment that it forgot, for example when the computer went off as it left.
    #[test]
    fn a_payment_that_the_node_forgot_has_failed() {
        let state = |status, age, held, usable| payment_state(status, age, || held, || usable);
        use PaymentStatus::{Failed, Pending, Succeeded};
        for (status, age, held, usable, expected) in [
            (Pending, 5, false, true, PaymentState::Pending),
            (Pending, 3_600, false, true, PaymentState::Failed),
            (Pending, 3_600, true, true, PaymentState::Pending),
            // Until the provider is back, the node may still wait to hand it over.
            (Pending, 900_000, false, false, PaymentState::Pending),
            (Failed, 5, false, true, PaymentState::Failed),
            (Failed, 5, true, true, PaymentState::Pending),
            (Succeeded, 900_000, true, true, PaymentState::Succeeded),
        ] {
            assert_eq!(
                state(status, age, held, usable),
                expected,
                "{status:?} {age} {held} {usable}"
            );
        }
    }

    /// Without a channel nothing can still leave or come back.
    #[test]
    fn a_forgotten_payment_blocks_nothing() {
        use ldk_node::lightning::util::persist::KVStoreSync;
        use ldk_node::lightning::util::ser::Writeable;
        let folder = tempfile::tempdir().unwrap();
        drop(node(folder.path(), WORDS));
        let config = EngineConfig::standard(folder.path().to_path_buf());
        let save = |byte: u8, age: i64| {
            let details = PaymentDetails {
                id: PaymentId([byte; 32]),
                kind: PaymentKind::Spontaneous {
                    hash: PaymentHash([byte; 32]),
                    preimage: None,
                },
                amount_msat: Some(3_000_000),
                fee_paid_msat: None,
                direction: PaymentDirection::Outbound,
                status: PaymentStatus::Pending,
                latest_update_timestamp: (unix_now() - age) as u64,
            };
            let table = |name: &str| Some(name.to_string());
            let (file, name) = (table("ldk_node_data.sqlite"), table("ldk_node_data"));
            let store = ldk_node::io::sqlite_store::SqliteStore::new(config.node_dir(), file, name);
            let key = hex::encode([byte; 32]);
            let store = store.unwrap();
            KVStoreSync::write(&store, "payments", "", &key, details.encode()).unwrap();
        };
        let state = |node: &LdkNode, byte: u8| {
            let payment = node.payment(&hex::encode([byte; 32]));
            payment.unwrap().state
        };
        save(1, 3_700);
        let first = node(folder.path(), WORDS);
        assert_eq!(state(&first, 1), PaymentState::Failed);
        assert!(!first.outbound_in_flight());
        drop(first);
        save(2, 60);
        let second = node(folder.path(), WORDS);
        assert_eq!(state(&second, 2), PaymentState::Pending);
        assert!(second.outbound_in_flight());
    }

    #[test]
    fn a_payment_the_channel_still_holds_has_not_failed() {
        const LSP: &str = crate::fake::LSP;
        let (mine, other) = (PaymentHash([1; 32]), PaymentHash([2; 32]));
        let channel = |rounded| LightningBalance::ClaimableOnChannelClose {
            channel_id: ChannelId([3; 32]),
            counterparty_node_id: LSP.parse().unwrap(),
            amount_satoshis: 50_000,
            transaction_fee_satoshis: 0,
            outbound_payment_htlc_rounded_msat: rounded,
            outbound_forwarded_htlc_rounded_msat: 0,
            inbound_claiming_htlc_rounded_msat: 0,
            inbound_htlc_rounded_msat: 0,
        };
        let held = |payment_hash, outbound_payment| LightningBalance::MaybeTimeoutClaimableHTLC {
            channel_id: ChannelId([3; 32]),
            counterparty_node_id: LSP.parse().unwrap(),
            amount_satoshis: 20_000,
            claimable_height: 900,
            payment_hash,
            outbound_payment,
        };
        assert!(still_held(&mine, &[channel(0), held(mine, true)]));
        assert!(!still_held(&mine, &[channel(0), held(other, true)]));
        assert!(!still_held(&mine, &[channel(0)]));
        assert!(
            still_held(&mine, &[channel(400)]),
            "one is too small to be listed"
        );
        assert!(lists(&mine, &[channel(0), held(mine, true)]));
        assert!(!lists(&mine, &[channel(400), held(other, true)]));
        assert!(any_held(&[channel(0), held(other, true)]) && any_held(&[channel(400)]));
        assert!(
            !any_held(&[channel(0), held(other, false)]),
            "only the wallet's own payments"
        );
    }
}
