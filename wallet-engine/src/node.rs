//! What the wallet needs from a Lightning node, in plain types, so the money rules never see the real one.

use crate::config::LspPeer;
use ring::digest::{digest, SHA256};
use serde::{Deserialize, Serialize};
use std::fmt;

/// One output of a transaction.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Outpoint {
    pub txid: String,
    pub vout: u32,
}

impl fmt::Display for Outpoint {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}:{}", self.txid, self.vout)
    }
}

/// One of the node's channels. All amounts are whole sats.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelView {
    pub user_channel_id: String,
    pub channel_id: String,
    pub counterparty: String,
    pub ready: bool,
    /// Ready and the other side is connected.
    pub usable: bool,
    /// The wallet's whole balance, its channel reserve included.
    pub receiver_sats: u64,
    pub spendable_sats: u64,
    /// What the other side can send to the wallet.
    pub lsp_sats: u64,
    /// Both sides together.
    pub value_sats: u64,
    /// The output that holds the channel's money. It changes when a splice is final.
    pub funding: Option<Outpoint>,
    pub confirmations: u32,
    pub confirmations_required: Option<u32>,
    /// Opened by this wallet.
    pub outbound: bool,
    /// One side has started to close it.
    pub shutting_down: bool,
    /// How many blocks the wallet's money stays locked when the wallet closes the channel alone.
    pub lock_blocks: Option<u16>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OnchainView {
    pub total_sats: u64,
    pub spendable_sats: u64,
}

/// A transaction that the on-chain wallet knows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OnchainTx {
    pub txid: String,
    pub incoming: bool,
    /// Without the fee.
    pub sats: u64,
    pub fee_sats: u64,
    /// The block it is in, once confirmed.
    pub height: Option<u32>,
    pub seen_at: i64,
}

/// Money of a channel that is not, or not certainly, in the on-chain wallet yet. Open channels have one too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosingPart {
    pub channel_id: Option<String>,
    pub sats: u64,
    pub state: ClosingState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClosingState {
    /// No closing transaction is confirmed.
    NotOnChain,
    /// An agreed close is confirmed; it pays the on-chain wallet directly.
    PaidDirectly,
    /// Confirmed, and free from this block on.
    Locked { until: u32 },
    /// The other side could still claim it, so the node is about to.
    Disputed,
    /// The node sends it to the on-chain wallet; the txid is there once it did.
    Sweep { txid: Option<String> },
}

/// The wallet's own signed close of a channel, and a transaction that pays its fee.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseTxs {
    pub txid: String,
    /// The channel output it spends.
    pub funding: Outpoint,
    pub hex: String,
    pub bump_hex: String,
}

/// A signed transaction that brings the money of a lost channel to the wallet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SweepTx {
    pub txid: String,
    pub hex: String,
    /// What arrives.
    pub sats: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaymentState {
    Pending,
    Succeeded,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaymentView {
    pub state: PaymentState,
    pub amount_msat: Option<u64>,
    pub fee_msat: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeEvent {
    ChannelPending {
        user_channel_id: String,
        funding: Outpoint,
    },
    ChannelReady {
        user_channel_id: String,
    },
    ChannelClosed {
        user_channel_id: String,
        channel_id: String,
        reason: String,
        /// Both sides signed the close, so it pays the wallet at once.
        agreed: bool,
    },
    /// Both sides signed a new funding for the channel. It counts once it is confirmed.
    SpliceNegotiated {
        user_channel_id: String,
        funding: Outpoint,
    },
    SpliceFailed {
        user_channel_id: String,
    },
    PaymentSucceeded {
        payment_id: String,
        fee_msat: Option<u64>,
    },
    PaymentFailed {
        payment_id: String,
        reason: Option<String>,
    },
    PaymentReceived {
        payment_id: String,
        amount_msat: u64,
        records: Vec<(u64, Vec<u8>)>,
    },
    /// Nothing the wallet acts on; the name is only logged.
    Other(String),
}

/// Why a send returned an error.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SendFailure {
    /// The payment certainly did not leave.
    #[error("{0}")]
    NotSent(String),
    /// It may have left: only the node's later answer settles it.
    #[error("{0}")]
    Unknown(String),
}

/// A payment to a node id that carries a message. Its id is known before it is sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Keysend {
    pub preimage: [u8; 32],
    pub amount_msat: u64,
    pub to: String,
    pub record_type: u64,
    pub record: Vec<u8>,
}

/// The id a payment with this preimage gets: the hash of the preimage.
pub fn payment_id_of(preimage: &[u8; 32]) -> String {
    hex::encode(digest(&SHA256, preimage).as_ref())
}

/// Why the node does not run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartError {
    pub reason: String,
    pub cause: Cause,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    Network,
    /// This computer did not let it open its data, such as with a full disk.
    Computer,
    /// The data was read, but it makes no sense.
    Data,
}

/// Why a node can't go on. It still answers, but it moves nothing any more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Broken {
    /// Something could not be written to the disk.
    NotSaved,
    Crashed,
}

pub trait Lightning: Send + Sync {
    fn node_id(&self) -> String;

    /// The oldest unhandled event; the same one comes back until `event_handled`.
    fn next_event(&self) -> Option<NodeEvent>;
    fn event_handled(&self) -> Result<(), String>;

    fn channels(&self) -> Vec<ChannelView>;
    fn onchain(&self) -> OnchainView;
    fn onchain_txs(&self) -> Vec<OnchainTx>;
    fn closing_parts(&self) -> Vec<ClosingPart>;
    /// The newest block the node knows.
    fn height(&self) -> u32;
    /// Reads the chain now instead of at the next interval. Blocks.
    fn sync(&self) -> Result<(), String>;
    fn payment(&self, payment_id: &str) -> Option<PaymentView>;
    /// Whether any outgoing Lightning payment is still undecided; its sats are missing from the balance until then.
    fn outbound_in_flight(&self) -> bool;
    /// When the node last checked its channels against the chain, in unix seconds.
    fn last_chain_check(&self) -> Option<u64>;
    fn lsp_connected(&self) -> bool;
    /// Blocks until the LSP answers or the connection fails.
    fn connect_lsp(&self) -> Result<(), String>;
    /// Leaves every peer that is neither the LSP nor at the other end of a channel. Tells whether there was one.
    fn forget_earlier_lsps(&self) -> bool;
    /// Whether this LSP answers at its address with its key. Blocks.
    fn reaches(&self, lsp: &LspPeer) -> Result<(), String>;
    fn broken(&self) -> Option<Broken>;
    /// Blocks until the node has saved everything and stopped.
    fn stop(&self);

    fn sign(&self, message: &[u8]) -> String;
    fn verify(&self, message: &[u8], signature: &str, node_id: &str) -> bool;
    fn keysend(&self, payment: &Keysend) -> Result<(), SendFailure>;
    /// The payment's id is the invoice's payment hash. The amount is only given for an invoice without one.
    fn pay_invoice(
        &self,
        invoice: &str,
        amount_msat: Option<u64>,
        max_fee_msat: u64,
    ) -> Result<(), SendFailure>;
    /// Returns the payment's id, which the node picks while it sends.
    fn pay_offer(
        &self,
        offer: &str,
        amount_msat: u64,
        max_fee_msat: u64,
    ) -> Result<String, SendFailure>;
    /// Returns the txid. No amount means everything, the network fee taken out of it.
    fn send_onchain(&self, address: &str, sats: Option<u64>) -> Result<String, SendFailure>;

    /// Opens a channel with the LSP with everything that is on-chain and returns its user channel id. Blocks while it connects.
    fn open_channel(&self) -> Result<String, SendFailure>;
    /// Adds everything that is on-chain to the channel. An error means that nothing started; the result comes as an event.
    fn move_in(&self, user_channel_id: &str) -> Result<(), String>;
    /// Pays an address out of the channel, the network fee on top. An error means that nothing started.
    fn move_out(&self, user_channel_id: &str, address: &str, sats: u64) -> Result<(), String>;
    /// With `force` the channel ends at once and the wallet must send the closing transaction itself.
    fn close(&self, user_channel_id: &str, force: bool) -> Result<(), String>;
    /// The wallet's own close of a channel that the node has dropped. Refused before that, because a newer state could follow.
    fn close_txs(&self, channel_id: &str) -> Result<CloseTxs, String>;
    /// The number of the wallet's key that an output of a close pays to, after the channel's data was lost.
    fn recovery_key(&self, script_hex: &str) -> Option<u16>;
    /// None when the money is not worth its fee.
    fn sweep_lost(
        &self,
        key_index: u16,
        from: &Outpoint,
        sats: u64,
        address: &str,
        rate: f64,
    ) -> Option<SweepTx>;

    /// No amount lets the payer choose it.
    fn invoice(&self, amount_msat: Option<u64>) -> Result<String, String>;
    /// Asks the LSP for an invoice that opens the channel when it is paid. This can take seconds.
    fn first_payment_invoice(&self, amount_msat: u64, max_fee_msat: u64) -> Result<String, String>;
    fn offer(&self) -> Result<String, String>;
    fn new_address(&self) -> Result<String, String>;
}
