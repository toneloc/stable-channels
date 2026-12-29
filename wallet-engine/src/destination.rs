//! What people paste into the Send screen, turned into something the wallet can pay.

use ldk_node::bitcoin::address::NetworkUnchecked;
use ldk_node::bitcoin::constants::ChainHash;
use ldk_node::bitcoin::{Address, Network};
use ldk_node::lightning::offers::offer::{Amount, Offer};
use ldk_node::lightning_invoice::Bolt11Invoice;
use std::str::FromStr;

const MAX_SATS: u64 = 21_000_000 * 100_000_000;

/// Where a payment goes. An amount is there when the payee asked for one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Destination {
    Invoice {
        text: String,
        payment_id: String,
        msat: Option<u64>,
        expires_at: i64,
    },
    Offer {
        text: String,
        msat: Option<u64>,
        expires_at: Option<i64>,
    },
    Onchain {
        address: String,
        sats: Option<u64>,
    },
}

/// Why a payment was not made. The text is shown as it is.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SendRefusal {
    #[error("This is not a Lightning invoice, offer or bitcoin address this wallet can pay.")]
    Unreadable,
    #[error("Lightning addresses are not supported yet. Ask for an invoice instead.")]
    NeedsInvoice,
    #[error("This belongs to a different bitcoin network.")]
    WrongNetwork,
    #[error("This offer asks for another currency, which this wallet cannot pay.")]
    OtherCurrency,
    #[error("This invoice has expired. Ask for a new one.")]
    Expired,
    #[error("This is your own invoice. Send it to the person who should pay you.")]
    OwnInvoice,
    #[error("This invoice is already paid.")]
    AlreadyPaid,
    #[error("This invoice is already being paid.")]
    InProgress,
    #[error("Enter a valid amount and try again.")]
    NoAmount,
    #[error("This request is for exactly {} sats.", grouped(.sats))]
    OtherAmount { sats: u64 },
    #[error("You can send up to {} sats, the network fee included.", grouped(.max_sats))]
    TooMuch { max_sats: u64 },
    #[error("There is no open channel to pay from yet.")]
    NoChannel,
    #[error("Stable Channels is offline right now. Try again when the connection is back.")]
    LspOffline,
    #[error("Part of your balance is still settling. Try again in a few minutes, or send less.")]
    Settling,
    #[error("Your last bitcoin payment is still being recorded. Try again in a minute.")]
    Recording,
    #[error("Your last move is still being confirmed. Try again when it is done.")]
    Moving,
    #[error("Your account is still being confirmed. Try again in a few minutes.")]
    NotConfirmed,
    #[error("Your account is still being opened. Try again when it is done.")]
    Opening,
    #[error("The smallest amount for a bitcoin address is {} sats.", grouped(.min_sats))]
    TooSmall { min_sats: u64 },
    #[error("Your balance changed. Check the amount and try again.")]
    Changed,
    #[error("The payment could not be sent. Nothing left your wallet.")]
    NotSent,
    #[error("The payment may have been sent. Check your history before you try again.")]
    Unsure,
    #[error("The payment could not be saved, so nothing was sent.")]
    NotSaved,
}

/// A number with a comma after every three digits.
pub(crate) fn grouped(number: &u64) -> String {
    let digits = number.to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

/// Reads an invoice, an offer, an address or a `bitcoin:` link. `lightning` says whether a channel is ready:
/// a link that offers both ways is then paid over Lightning.
pub fn parse_destination(
    input: &str,
    network: Network,
    lightning: bool,
) -> Result<Destination, SendRefusal> {
    let text = input.trim();
    if let Some(link) = strip_scheme(text, "bitcoin:") {
        return parse_link(link, network, lightning);
    }
    let text = strip_scheme(text, "lightning:").unwrap_or(text);
    let lower = text.to_lowercase();
    // Before the "ln" prefixes: a name such as lnbits@example.com starts with them.
    if text.contains('@') || lower.starts_with("lnurl") {
        Err(SendRefusal::NeedsInvoice)
    } else if lower.starts_with("lno") {
        parse_offer(text, network)
    } else if lower.starts_with("ln") {
        parse_invoice(text, network)
    } else {
        parse_address(text, network, None)
    }
}

/// Whether this node made the invoice.
pub(crate) fn is_invoice_of(text: &str, node_id: &str) -> bool {
    Bolt11Invoice::from_str(text)
        .is_ok_and(|invoice| invoice.recover_payee_pub_key().to_string() == node_id)
}

/// Whole sats in a bitcoin amount, worked out without fractions of a float.
pub fn parse_btc(text: &str) -> Option<u64> {
    let (whole, part) = text.split_once('.').unwrap_or((text, "0"));
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    if !digits(whole) || !digits(part) || part.len() > 8 {
        return None;
    }
    let sats = whole
        .parse::<u64>()
        .ok()?
        .checked_mul(100_000_000)?
        .checked_add(format!("{part:0<8}").parse().ok()?)?;
    (1..=MAX_SATS).contains(&sats).then_some(sats)
}

/// The text after the scheme. Some links have two slashes there.
fn strip_scheme<'a>(text: &'a str, scheme: &str) -> Option<&'a str> {
    let (head, rest) = text.split_at_checked(scheme.len())?;
    head.eq_ignore_ascii_case(scheme)
        .then(|| rest.strip_prefix("//").unwrap_or(rest))
}

fn parse_link(link: &str, network: Network, lightning: bool) -> Result<Destination, SendRefusal> {
    let (address, query) = link.split_once('?').unwrap_or((link, ""));
    let (mut amount, mut invoice, mut offer) = (None, None, None);
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let name = name.to_lowercase();
        let slot = match name.as_str() {
            "amount" => &mut amount,
            "lightning" => &mut invoice,
            "lno" => &mut offer,
            // The payee insists on something this wallet does not know.
            _ if name.starts_with("req-") => return Err(SendRefusal::Unreadable),
            _ => continue,
        };
        // Two amounts or two payees: nobody can tell which one is meant.
        if slot.replace(percent_decode(value)).is_some() {
            return Err(SendRefusal::Unreadable);
        }
    }
    let sats = amount.as_deref().and_then(parse_btc);
    let mut over_lightning = [invoice, offer]
        .into_iter()
        .flatten()
        .filter_map(|text| parse_destination(&text, network, lightning).ok())
        .filter(|found| !matches!(found, Destination::Onchain { .. }));
    if lightning || address.is_empty() {
        if let Some(mut found) = over_lightning.next() {
            if let Destination::Invoice { msat, .. } | Destination::Offer { msat, .. } = &mut found
            {
                *msat = msat.or(sats.map(|sats| sats * 1000));
            }
            return Ok(found);
        }
    }
    parse_address(address, network, sats)
}

fn parse_invoice(text: &str, network: Network) -> Result<Destination, SendRefusal> {
    let invoice = Bolt11Invoice::from_str(text).map_err(|_| SendRefusal::Unreadable)?;
    if invoice.network() != network {
        return Err(SendRefusal::WrongNetwork);
    }
    let expires_at = invoice.expires_at().map_or(u64::MAX, |at| at.as_secs());
    Ok(Destination::Invoice {
        text: invoice.to_string(),
        payment_id: hex::encode(invoice.payment_hash().0),
        msat: invoice.amount_milli_satoshis(),
        expires_at: i64::try_from(expires_at).unwrap_or(i64::MAX),
    })
}

fn parse_offer(text: &str, network: Network) -> Result<Destination, SendRefusal> {
    let offer = Offer::from_str(text).map_err(|_| SendRefusal::Unreadable)?;
    if !offer.supports_chain(ChainHash::using_genesis_block(network)) {
        return Err(SendRefusal::WrongNetwork);
    }
    let msat = match offer.amount() {
        None => None,
        Some(Amount::Bitcoin { amount_msats }) => Some(amount_msats),
        Some(_) => return Err(SendRefusal::OtherCurrency),
    };
    Ok(Destination::Offer {
        text: offer.to_string(),
        msat,
        expires_at: offer
            .absolute_expiry()
            .and_then(|at| i64::try_from(at.as_secs()).ok()),
    })
}

fn parse_address(
    text: &str,
    network: Network,
    sats: Option<u64>,
) -> Result<Destination, SendRefusal> {
    let address =
        Address::<NetworkUnchecked>::from_str(text).map_err(|_| SendRefusal::Unreadable)?;
    let address = address
        .require_network(network)
        .map_err(|_| SendRefusal::WrongNetwork)?;
    Ok(Destination::Onchain {
        address: address.to_string(),
        sats,
    })
}

/// The smallest amount the network passes on to this address.
pub(crate) fn smallest_output(address: &str) -> Option<u64> {
    let address = Address::<NetworkUnchecked>::from_str(address).ok()?;
    let script = address.assume_checked().script_pubkey();
    Some(script.minimal_non_dust().to_sat())
}

/// A literal `+` stays: offers use it.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let byte = (bytes[at] == b'%')
            .then(|| text.get(at + 1..at + 3))
            .flatten()
            .and_then(|digits| u8::from_str_radix(digits, 16).ok());
        decoded.push(byte.unwrap_or(bytes[at]));
        at += if byte.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{invoice, offer};
    use ldk_node::bitcoin::Network::{Bitcoin, Signet};

    const SEGWIT: &str = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
    const NOW: i64 = 1_800_000_000;

    fn parse(input: &str) -> Result<Destination, SendRefusal> {
        parse_destination(input, Bitcoin, true)
    }

    fn onchain(address: &str, sats: Option<u64>) -> Result<Destination, SendRefusal> {
        Ok(Destination::Onchain {
            address: address.to_string(),
            sats,
        })
    }

    #[test]
    fn amounts_in_texts_are_easy_to_read() {
        let text = SendRefusal::TooMuch { max_sats: 41_000 }.to_string();
        assert!(text.contains("up to 41,000 sats"), "{text}");
        let text = SendRefusal::OtherAmount { sats: 1_234_567 }.to_string();
        assert!(text.contains("exactly 1,234,567 sats"), "{text}");
        assert!(SendRefusal::TooSmall { min_sats: 546 }
            .to_string()
            .contains("is 546 sats"));
    }

    #[test]
    fn the_formats_people_paste() {
        let text = invoice(Bitcoin, Some(250_000), 1, NOW, 600);
        let expected = Destination::Invoice {
            text: text.clone(),
            payment_id: "01".repeat(32),
            msat: Some(250_000),
            expires_at: NOW + 600,
        };
        for input in [
            text.clone(),
            format!("  lightning:{text}\n"),
            format!("LIGHTNING:{}", text.to_uppercase()),
            format!("lightning://{text}"),
            format!("Lightning://{}", text.to_uppercase()),
        ] {
            assert_eq!(parse(&input), Ok(expected.clone()), "{input}");
        }
        let text = offer(Bitcoin, None);
        assert_eq!(
            parse(&text),
            Ok(Destination::Offer {
                text,
                msat: None,
                expires_at: None
            })
        );
        let text = offer(Bitcoin, Some(5_000));
        assert_eq!(
            parse(&text),
            Ok(Destination::Offer {
                text,
                msat: Some(5_000),
                expires_at: None
            })
        );
        for address in [
            SEGWIT,
            "bc1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqzk5jj0",
            "1A1zP1eP5QGefi2DMPTfTL5SLmv7DivfNa",
            "3J98t1WpEZ73CNmQviecrnyiWrnqRhWNLy",
        ] {
            assert_eq!(parse(address), onchain(address, None));
        }
        assert_eq!(parse(&SEGWIT.to_uppercase()), onchain(SEGWIT, None));
        assert_eq!(parse(&format!("bitcoin:{SEGWIT}")), onchain(SEGWIT, None));
        let link = format!(
            "BITCOIN:{}?amount=0.00012345&label=Coffee%20shop&other=1",
            SEGWIT.to_uppercase()
        );
        assert_eq!(parse(&link), onchain(SEGWIT, Some(12_345)));
    }

    #[test]
    fn links_with_two_slashes_are_read_like_the_others() {
        for link in [
            format!("bitcoin://{SEGWIT}?amount=0.00012345"),
            format!("BITCOIN://{}?amount=0.00012345", SEGWIT.to_uppercase()),
        ] {
            assert_eq!(parse(&link), onchain(SEGWIT, Some(12_345)), "{link}");
        }
        let text = invoice(Bitcoin, None, 1, NOW, 600);
        let link = format!("bitcoin://{SEGWIT}?amount=0.0001&lightning={text}");
        assert!(matches!(
            parse(&link),
            Ok(Destination::Invoice {
                msat: Some(10_000_000),
                ..
            })
        ));
        assert_eq!(
            parse_destination(&link, Bitcoin, false),
            onchain(SEGWIT, Some(10_000))
        );
        for (link, reason) in [
            (
                format!("bitcoin://{SEGWIT}?req-escrow=1"),
                SendRefusal::Unreadable,
            ),
            (
                format!("bitcoin://{SEGWIT}?amount=1&amount=2"),
                SendRefusal::Unreadable,
            ),
            (format!("//{SEGWIT}"), SendRefusal::Unreadable),
            (format!("bitcoin:////{SEGWIT}"), SendRefusal::Unreadable),
            ("bitcoin://".to_string(), SendRefusal::Unreadable),
            (
                "bitcoin://tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".to_string(),
                SendRefusal::WrongNetwork,
            ),
            (
                "lightning://someone@example.com".to_string(),
                SendRefusal::NeedsInvoice,
            ),
        ] {
            assert_eq!(parse(&link), Err(reason), "{link}");
        }
    }

    #[test]
    fn a_link_with_both_pays_over_lightning_when_there_is_a_channel() {
        let text = invoice(Bitcoin, None, 1, NOW, 600);
        let link = format!("bitcoin:{SEGWIT}?amount=0.0001&lightning={text}");
        assert!(matches!(
            parse(&link),
            Ok(Destination::Invoice {
                msat: Some(10_000_000),
                ..
            })
        ));
        assert_eq!(
            parse_destination(&link, Bitcoin, false),
            onchain(SEGWIT, Some(10_000))
        );
        let text = offer(Bitcoin, None);
        let link = format!("bitcoin:{SEGWIT}?amount=0.0001&lno={text}");
        assert_eq!(
            parse(&link),
            Ok(Destination::Offer {
                text: text.clone(),
                msat: Some(10_000_000),
                expires_at: None
            })
        );
        assert!(matches!(
            parse(&format!("bitcoin:?lno={text}")),
            Ok(Destination::Offer { .. })
        ));
        let text = invoice(Bitcoin, Some(5_000_000), 1, NOW, 600);
        let link = format!("bitcoin:{SEGWIT}?amount=0.0001&lightning={text}");
        assert!(
            matches!(
                parse(&link),
                Ok(Destination::Invoice {
                    msat: Some(5_000_000),
                    ..
                })
            ),
            "the invoice's own amount counts"
        );
        // A Lightning part this wallet cannot read leaves the address.
        assert_eq!(
            parse(&format!("bitcoin:{SEGWIT}?lightning=lnbc1broken")),
            onchain(SEGWIT, None)
        );
        let signet = invoice(Signet, None, 1, NOW, 600);
        assert_eq!(
            parse(&format!("bitcoin:{SEGWIT}?lightning={signet}")),
            onchain(SEGWIT, None)
        );
    }

    #[test]
    fn another_network_is_never_paid() {
        let signet = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx";
        for input in [
            signet.to_string(),
            invoice(Signet, None, 1, NOW, 600),
            offer(Signet, None),
        ] {
            assert_eq!(parse(&input), Err(SendRefusal::WrongNetwork), "{input}");
            assert!(parse_destination(&input, Signet, true).is_ok(), "{input}");
        }
        assert_eq!(
            parse_destination(SEGWIT, Signet, true),
            Err(SendRefusal::WrongNetwork)
        );
    }

    #[test]
    fn text_that_cannot_be_paid_says_why() {
        for input in [
            "",
            "   ",
            "hello",
            "lnbc1broken",
            "lno1broken",
            "bitcoin:",
            "bitcoin:nonsense",
        ] {
            assert_eq!(parse(input), Err(SendRefusal::Unreadable), "{input}");
        }
        let mistyped = SEGWIT.replace("8f3t4", "8f3t5");
        assert_eq!(parse(&mistyped), Err(SendRefusal::Unreadable));
        for input in ["someone@example.com", "lnurl1dp68gurn8ghj7um9wfmxjcm99e3k7mf0v9cxj0m385ekvcenxc6r2c35xvukxefcv5mkvv34x5ekzd3ev56nyd3hxqurzepexejxxepnxscrvwfnv9nxzcn9xq6xyefhvgcxxcmyxymnserxfq5fns"] {
            assert_eq!(parse(input), Err(SendRefusal::NeedsInvoice), "{input}");
        }
        assert_eq!(
            parse(&format!("bitcoin:{SEGWIT}?req-escrow=1")),
            Err(SendRefusal::Unreadable)
        );
        assert_eq!(
            parse(&format!("bitcoin:{SEGWIT}?amount=1&amount=2")),
            Err(SendRefusal::Unreadable)
        );
    }

    #[test]
    fn one_sat_is_never_lost_in_parsing() {
        for (text, sats) in [
            ("0.00000001", 1),
            ("0.29", 29_000_000),
            ("0.57", 57_000_000),
            ("1.13", 113_000_000),
            ("4.35", 435_000_000),
            ("0.00000057", 57),
            ("2", 200_000_000),
            ("0010.5", 1_050_000_000),
            ("20999999.9769", 2_099_999_997_690_000),
            ("21000000", 2_100_000_000_000_000),
        ] {
            assert_eq!(parse_btc(text), Some(sats), "{text}");
        }
        for text in [
            "",
            "0",
            "0.0",
            ".",
            "1.",
            ".5",
            "-1",
            "+1",
            "1e3",
            "1,5",
            "0.000000001",
            "21000000.00000001",
            "99999999999999999999",
            "٣",
            " 1",
        ] {
            assert_eq!(parse_btc(text), None, "{text}");
        }
    }
}
