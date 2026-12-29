//! Asking for money: invoices, the first payment that opens the channel, offers and addresses.

use crate::destination::grouped;
use crate::money::usable_price;
use crate::node::{ChannelView, Lightning};
use serde_json::json;
use stable_channels::audit::audit_event;
use stable_channels::constants::SATS_IN_BTC;

/// How long an invoice can be paid.
pub const INVOICE_EXPIRY_SECS: u32 = 3600;
/// Until then no account can be opened with on-chain bitcoin, because this invoice can't be taken back.
pub const FIRST_INVOICE_EXPIRY_SECS: u32 = 900;
/// The largest first payment, in cents.
const FIRST_PAYMENT_MAX_CENTS: u64 = 10_000;
/// The opening fee the wallet accepts without asking: this much, or 1 % where that is more.
const OPENING_FEE_FLOOR_MSAT: u64 = 1_000_000;

/// What the wallet can receive over Lightning now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReceiveOptions {
    /// There is a channel, but it is not ready: another first payment would open a second one.
    #[default]
    NotReady,
    /// There is no channel at all, so the first payment opens one. No limit is known without a trusted price.
    FirstPayment {
        max_sats: Option<u64>,
    },
    Channel {
        max_sats: u64,
    },
}

/// How much the user asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asked {
    /// The payer chooses.
    Anything,
    Sats(u64),
    Cents(u64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invoice {
    pub text: String,
    pub sats: Option<u64>,
    /// Paying it opens the channel.
    pub first_payment: bool,
}

/// Why nothing can be asked for. The text is shown as it is.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReceiveRefusal {
    #[error("Your channel is not ready yet. You can receive over Lightning once it is open.")]
    NotReady,
    #[error("Waiting for a current bitcoin price. It is needed so you receive the full amount.")]
    NoPrice,
    #[error("Enter a valid amount and try again.")]
    NoAmount,
    #[error("The first payment can be at most $100.")]
    AboveFirstPayment,
    #[error("You can receive up to {} sats over Lightning right now.", grouped(.max_sats))]
    AboveLimit { max_sats: u64 },
    #[error("You can't receive over Lightning yet. Your limit grows when you send a payment or Stable Channels adds funds.")]
    NothingToReceive,
    #[error("This could not be created. Check your connection and try again.")]
    NotMade,
}

pub fn options(channels: &[ChannelView], lsp_node_id: &str, price: Option<f64>) -> ReceiveOptions {
    if channels.is_empty() {
        let max_sats = price.and_then(|price| sats_for(FIRST_PAYMENT_MAX_CENTS, price));
        return ReceiveOptions::FirstPayment { max_sats };
    }
    let ready = channels
        .iter()
        .find(|channel| channel.ready && channel.counterparty == lsp_node_id);
    ready.map_or(ReceiveOptions::NotReady, |channel| {
        ReceiveOptions::Channel {
            max_sats: channel.lsp_sats,
        }
    })
}

/// Makes an invoice. A first payment asks the LSP, so this can take seconds.
pub fn invoice(
    node: &dyn Lightning,
    options: ReceiveOptions,
    amount: Asked,
    price: Option<f64>,
) -> Result<Invoice, ReceiveRefusal> {
    if options == ReceiveOptions::NotReady {
        return Err(ReceiveRefusal::NotReady);
    }
    let sats = match amount {
        Asked::Anything => None,
        Asked::Sats(sats) => Some(sats),
        Asked::Cents(cents) => Some(
            price
                .and_then(|price| sats_for(cents, price))
                .ok_or(ReceiveRefusal::NoPrice)?,
        ),
    };
    if sats == Some(0) {
        return Err(ReceiveRefusal::NoAmount);
    }
    let (text, first_payment) = match options {
        ReceiveOptions::FirstPayment { max_sats } => {
            let sats = sats.ok_or(ReceiveRefusal::NoAmount)?;
            if sats > max_sats.ok_or(ReceiveRefusal::NoPrice)? {
                return Err(ReceiveRefusal::AboveFirstPayment);
            }
            let msat = sats * 1000;
            (
                node.first_payment_invoice(msat, (msat / 100).max(OPENING_FEE_FLOOR_MSAT)),
                true,
            )
        }
        ReceiveOptions::Channel { max_sats: 0 } => return Err(ReceiveRefusal::NothingToReceive),
        ReceiveOptions::Channel { max_sats } => {
            if sats.is_some_and(|sats| sats > max_sats) {
                return Err(ReceiveRefusal::AboveLimit { max_sats });
            }
            (node.invoice(sats.map(|sats| sats * 1000)), false)
        }
        ReceiveOptions::NotReady => return Err(ReceiveRefusal::NotReady),
    };
    Ok(Invoice {
        text: made(text)?,
        sats,
        first_payment,
    })
}

/// A code that can be paid again and again, with any amount.
pub fn reusable_offer(
    node: &dyn Lightning,
    options: ReceiveOptions,
) -> Result<String, ReceiveRefusal> {
    match options {
        ReceiveOptions::Channel { .. } => made(node.offer()),
        _ => Err(ReceiveRefusal::NotReady),
    }
}

pub fn new_address(node: &dyn Lightning) -> Result<String, ReceiveRefusal> {
    made(node.new_address())
}

/// Rounded up, so the payment is worth at least the dollars asked for. None without a usable price.
fn sats_for(cents: u64, price: f64) -> Option<u64> {
    let sats = cents as f64 / 100.0 / price * SATS_IN_BTC as f64;
    // The small step back keeps an amount that comes out even from growing by a sat.
    usable_price(price).then(|| (sats - 1e-6).ceil() as u64)
}

fn made(answer: Result<String, String>) -> Result<String, ReceiveRefusal> {
    answer.map_err(|error| {
        audit_event("RECEIVE_NOT_MADE", json!({"error": error}));
        ReceiveRefusal::NotMade
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{lsp_channel, FakeNode, LSP};

    const PRICE: Option<f64> = Some(100_000.0);

    fn node(channels: Vec<ChannelView>) -> FakeNode {
        let node = FakeNode::default();
        node.with(|state| state.channels = channels);
        node
    }

    fn ask(node: &FakeNode, amount: Asked, price: Option<f64>) -> Result<Invoice, ReceiveRefusal> {
        invoice(node, options(&node.channels(), LSP, price), amount, price)
    }

    #[test]
    fn the_first_payment_is_offered_only_with_no_channel() {
        let none = node(vec![]);
        let first = ask(&none, Asked::Sats(20_000), PRICE).unwrap();
        assert_eq!(
            first,
            Invoice {
                text: "first payment of 20000000".to_string(),
                sats: Some(20_000),
                first_payment: true
            }
        );
        let opening = node(vec![ChannelView {
            ready: false,
            usable: false,
            ..lsp_channel(0, 0)
        }]);
        assert_eq!(
            ask(&opening, Asked::Sats(20_000), PRICE),
            Err(ReceiveRefusal::NotReady)
        );
        assert_eq!(
            ask(&opening, Asked::Anything, PRICE),
            Err(ReceiveRefusal::NotReady)
        );
        let stranger = node(vec![ChannelView {
            counterparty: "03other".to_string(),
            ..lsp_channel(1, 1)
        }]);
        assert_eq!(
            ask(&stranger, Asked::Sats(20_000), PRICE),
            Err(ReceiveRefusal::NotReady)
        );
        let open = node(vec![lsp_channel(200_000, 500_000)]);
        assert!(
            !ask(&open, Asked::Sats(20_000), PRICE)
                .unwrap()
                .first_payment
        );
        for node in [&opening, &stranger, &open] {
            assert!(node.state.lock().unwrap().first_payments.is_empty());
        }
    }

    #[test]
    fn a_first_payment_above_100_dollars_is_refused() {
        let node = node(vec![]);
        assert!(ask(&node, Asked::Sats(100_000), PRICE).is_ok());
        assert!(ask(&node, Asked::Cents(10_000), PRICE).is_ok());
        assert_eq!(
            ask(&node, Asked::Sats(100_001), PRICE),
            Err(ReceiveRefusal::AboveFirstPayment)
        );
        assert_eq!(
            ask(&node, Asked::Cents(10_001), PRICE),
            Err(ReceiveRefusal::AboveFirstPayment)
        );
        // At any price $100 is allowed and a cent more is not.
        for price in [63_217.43, 97_531.07, 118_004.99] {
            assert!(
                ask(&node, Asked::Cents(10_000), Some(price)).is_ok(),
                "{price}"
            );
            assert!(
                ask(&node, Asked::Cents(10_001), Some(price)).is_err(),
                "{price}"
            );
        }
    }

    #[test]
    fn a_first_payment_needs_an_amount_and_a_trusted_price() {
        let node = node(vec![]);
        assert_eq!(
            ask(&node, Asked::Sats(20_000), None),
            Err(ReceiveRefusal::NoPrice)
        );
        assert_eq!(
            ask(&node, Asked::Cents(1_000), None),
            Err(ReceiveRefusal::NoPrice)
        );
        assert_eq!(
            ask(&node, Asked::Anything, PRICE),
            Err(ReceiveRefusal::NoAmount)
        );
        assert_eq!(
            ask(&node, Asked::Sats(0), PRICE),
            Err(ReceiveRefusal::NoAmount)
        );
        assert_eq!(
            ask(&node, Asked::Cents(0), PRICE),
            Err(ReceiveRefusal::NoAmount)
        );
    }

    #[test]
    fn the_opening_fee_has_a_low_ceiling() {
        let node = node(vec![]);
        ask(&node, Asked::Sats(20_000), PRICE).unwrap();
        ask(&node, Asked::Cents(10_000), Some(50_000.0)).unwrap();
        // 1,000 sats, or 1 % where that is more.
        assert_eq!(
            node.state.lock().unwrap().first_payments,
            [(20_000_000, 1_000_000), (200_000_000, 2_000_000)]
        );
    }

    #[test]
    fn an_invoice_above_the_lsp_side_is_refused() {
        let node = node(vec![lsp_channel(200_000, 50_000)]);
        assert_eq!(
            ask(&node, Asked::Sats(50_000), None).unwrap().text,
            "invoice for 50000000"
        );
        assert_eq!(
            ask(&node, Asked::Sats(50_001), None),
            Err(ReceiveRefusal::AboveLimit { max_sats: 50_000 })
        );
        let any = ask(&node, Asked::Anything, None).unwrap();
        assert_eq!(
            (any.text.as_str(), any.sats),
            ("invoice for anything", None)
        );
        node.with(|state| state.channels[0].lsp_sats = 0);
        for amount in [Asked::Anything, Asked::Sats(1)] {
            assert_eq!(
                ask(&node, amount, None),
                Err(ReceiveRefusal::NothingToReceive)
            );
        }
    }

    #[test]
    fn a_dollar_amount_is_priced_when_the_invoice_is_made() {
        let node = node(vec![lsp_channel(200_000, 500_000)]);
        assert_eq!(
            ask(&node, Asked::Cents(1_000), PRICE).unwrap().sats,
            Some(10_000)
        );
        assert_eq!(
            ask(&node, Asked::Cents(1_000), Some(80_000.0))
                .unwrap()
                .sats,
            Some(12_500)
        );
        // Rounded up, so the user receives at least the dollars they asked for.
        assert_eq!(
            ask(&node, Asked::Cents(1_000), Some(99_999.0))
                .unwrap()
                .sats,
            Some(10_001)
        );
        assert_eq!(
            ask(&node, Asked::Cents(1_000), None),
            Err(ReceiveRefusal::NoPrice)
        );
        assert_eq!(
            ask(&node, Asked::Cents(u64::MAX), PRICE),
            Err(ReceiveRefusal::AboveLimit { max_sats: 500_000 })
        );
    }

    #[test]
    fn a_node_that_cannot_make_one_says_so() {
        let node = node(vec![]);
        node.with(|state| state.receive_fails = true);
        assert_eq!(
            ask(&node, Asked::Sats(20_000), PRICE),
            Err(ReceiveRefusal::NotMade)
        );
        assert_eq!(new_address(&node), Err(ReceiveRefusal::NotMade));
        node.with(|state| state.receive_fails = false);
        assert_eq!(new_address(&node), Ok("bc1qnew".to_string()));
    }

    #[test]
    fn an_offer_needs_a_channel() {
        let node = node(vec![lsp_channel(200_000, 500_000)]);
        assert_eq!(
            reusable_offer(&node, options(&node.channels(), LSP, None)),
            Ok("offer".to_string())
        );
        assert_eq!(
            reusable_offer(&node, options(&[], LSP, PRICE)),
            Err(ReceiveRefusal::NotReady)
        );
    }
}
