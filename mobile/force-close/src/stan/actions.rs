use super::{Contact, Reply, Request};
use serde::{Deserialize, Serialize};

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Conversation {
    pub topic: String,
    #[serde(default)]
    pub period: String,
    #[serde(default)]
    pub contact: String,
    #[serde(default)]
    pub destination: String,
    #[serde(default)]
    pub amount: String,
}

impl Conversation {
    pub fn save(&self, reply: &mut Reply) {
        reply.context = serde_json::to_string(self).unwrap_or_default();
    }
}

pub(super) fn words(text: &str) -> Vec<&str> {
    text.split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|s| !s.is_empty())
        .collect()
}

pub(super) fn payment_code(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    lower.starts_with("bitcoin:")
        || lower.starts_with("lightning:")
        || (lower.len() >= 14
            && [
                "bc1", "tb1", "bcrt1", "lnbc", "lntb", "lnbcrt", "lno1", "lnurl1",
            ]
            .iter()
            .any(|s| lower.starts_with(s)))
        || (token.contains('@') && !token.starts_with('@'))
        || ((26..=35).contains(&token.len())
            && token.starts_with(['1', '3', 'm', 'n', '2'])
            && token.chars().all(|c| c.is_ascii_alphanumeric()))
}

pub(super) fn codes(question: &str) -> Vec<&str> {
    question
        .split_whitespace()
        .filter(|t| payment_code(t))
        .collect()
}

fn spoken_dollars(text: &str) -> Result<Option<String>, ()> {
    let units = [
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
    ];
    let tens = [
        "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    let tokens = words(text);
    let Some(end) = tokens
        .iter()
        .position(|s| matches!(*s, "dollar" | "dollars" | "bucks"))
    else {
        return Ok(None);
    };
    let mut amounts = Vec::new();
    for (index, word) in tokens.iter().enumerate() {
        if let Some(n) = units.iter().position(|w| w == word) {
            amounts.push((index, n));
        } else if let Some(n) = tens.iter().position(|w| w == word) {
            amounts.push((index, 10 * (n + 2)));
        }
    }
    let value = match amounts.as_slice() {
        [] => return Ok(None),
        [(i, amount)] if *i + 1 == end && *amount > 0 => *amount,
        [(i, t), (j, u)] if *i + 1 == *j && *j + 1 == end && *t >= 20 && (1..10).contains(u) => {
            t + u
        }
        _ => return Err(()),
    };
    Ok(Some(format!("{value}.00")))
}

// A money slot must be unambiguous and exactly expressible in cents.
// Units other than USD belong in the wallet's own amount editor.
pub(super) fn dollars(text: &str) -> Result<Option<String>, ()> {
    let lower = text.to_lowercase();
    if text.contains(['%', '€', '£', '¥', '₿', '−'])
        || words(&lower).iter().any(|s| {
            matches!(
                *s,
                "sats"
                    | "sat"
                    | "msat"
                    | "msats"
                    | "millisatoshis"
                    | "millisatoshi"
                    | "yen"
                    | "pounds"
                    | "pesos"
                    | "satoshis"
                    | "satoshi"
                    | "usdt"
                    | "usdc"
                    | "eth"
                    | "eur"
                    | "gbp"
                    | "cad"
                    | "aud"
                    | "percent"
                    | "euros"
                    | "cents"
                    | "thousand"
                    | "million"
                    | "hundred"
                    | "half"
            )
        })
    {
        return Err(());
    }
    let mut result = spoken_dollars(&lower)?;
    for token in text.split_whitespace().filter(|s| !payment_code(s)) {
        if !token.chars().any(|c| c.is_numeric()) {
            continue;
        }
        if result.is_some() {
            return Err(());
        }
        let raw = token
            .trim_end_matches(['?', '!', ','])
            .trim_end_matches('.');
        let raw = raw.strip_prefix('$').unwrap_or(raw);
        let (whole, fraction) = raw.split_once('.').unwrap_or((raw, ""));
        if whole.contains(',')
            && whole.split(',').enumerate().any(|(i, part)| {
                if i == 0 {
                    part.is_empty() || part.len() > 3
                } else {
                    part.len() != 3
                }
            })
        {
            return Err(());
        }
        let whole = whole.replace(',', "");
        if !whole
            .chars()
            .chain(fraction.chars())
            .all(|c| c.is_ascii_digit())
            || fraction.len() > 2
        {
            return Err(());
        }
        let units = if whole.is_empty() {
            0
        } else {
            whole.parse::<u64>().map_err(|_| ())?
        };
        if units > 999_999_999 || (units == 0 && fraction.trim_matches('0').is_empty()) {
            return Err(());
        }
        result = Some(format!("{units}.{fraction:0<2}"));
    }
    // For a bare number, accept only a simple amount command or an amount-only
    // reply. Extra words can denote a currency, date, or part of a person's name.
    let tokens = words(&lower);
    let explicit = text.contains('$')
        || tokens
            .iter()
            .any(|w| matches!(*w, "usd" | "dollar" | "dollars" | "bucks"));
    if result.is_some()
        && !explicit
        && tokens.iter().any(|w| {
            !w.chars().all(|c| c.is_ascii_digit())
                && !matches!(
                    *w,
                    "send"
                        | "request"
                        | "receive"
                        | "pay"
                        | "invoice"
                        | "buy"
                        | "sell"
                        | "stabilize"
                        | "unstabilize"
                        | "make"
                        | "that"
                        | "it"
                        | "actually"
                        | "instead"
                        | "please"
                        | "for"
                )
        })
    {
        return Err(());
    }
    Ok(result)
}

pub(super) fn contact<'a>(req: &'a Request, name: &str) -> Option<&'a Contact> {
    let name = name
        .trim()
        .trim_end_matches(['.', ',', '?', '!'])
        .to_lowercase();
    let mut matches = req
        .contacts
        .iter()
        .filter(|c| c.name.to_lowercase() == name);
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn recipient<'a>(req: &'a Request, text: &str) -> Option<&'a Contact> {
    let lower = text.to_lowercase();
    if let Some((_, tail)) = lower.split_once(" to ") {
        let tail = tail.trim_end_matches(['.', ',', '?', '!']);
        if let Some(exact) = contact(req, tail) {
            return Some(exact);
        }
        let tail = tail.strip_suffix(" please").unwrap_or(tail);
        let name = tail.split_once(" $").map_or(tail, |(name, _)| name);
        return contact(req, name);
    }
    let recipient = lower;
    let name = recipient
        .split_whitespace()
        .filter(|s| {
            !s.starts_with('$')
                && !s.chars().next().is_some_and(|c| c.is_ascii_digit())
                && !matches!(
                    *s,
                    "stan"
                        | "please"
                        | "pay"
                        | "send"
                        | "usd"
                        | "dollars"
                        | "dollar"
                        | "to"
                        | "can"
                        | "you"
                )
        })
        .collect::<Vec<_>>()
        .join(" ");
    contact(req, &name)
}

pub(super) fn draft(req: &Request, topic: &str, previous: Option<&Conversation>) -> Reply {
    let q = req.question.trim();
    let lower = q.to_lowercase();
    let codes = codes(q);
    if matches!(topic, "buy" | "sell") && !req.stability_enabled {
        return Reply::new("none", "Trading is unavailable in this build.");
    }
    if !req.online {
        return Reply::new("none","Your wallet is offline. Reconnect to prepare this request. I can still explain Bitcoin or summarize your saved history.");
    }
    if codes.len() > 1 || (!codes.is_empty() && topic != "send") {
        return Reply::new("none", "Please give me one payment request at a time.");
    }
    let parsed = match dollars(q) {
        Ok(amount) => amount,
        Err(_) => return Reply::new("none","Please give one positive USD amount, like $20.50. For other units, use the wallet’s amount screen."),
    };
    let amount = parsed
        .clone()
        .or_else(|| previous.map(|p| p.amount.clone()))
        .unwrap_or_default();
    let display = if amount.is_empty() {
        String::new()
    } else {
        format!(" ${amount}")
    };
    let mut reply = match topic {
        "send" => Reply::new("send",format!("Send{display} to whom? Paste a payment request in Send, scan a QR code, or choose a QR photo.")),
        "address" => Reply::new("address","Open your on-chain Bitcoin address and QR code."),
        "receive" if amount.is_empty() && req.ready => Reply::new("anyInvoice","Open an any-amount Lightning invoice, or tell me how much to request."),
        "receive" => Reply::new("receive",format!("Request{display} over Lightning. Check the amount in Receive.")),
        "buy" => Reply::new("buy",format!("Convert{display} from your stable balance to bitcoin. Review the quote and fee before confirming.")),
        "sell" => Reply::new("sell",format!("Convert{display} of bitcoin to your stable balance. Review the quote and fee before confirming.")),
        _ => return Reply::new("none","Please choose one wallet action."),
    };
    if topic != "address" {
        reply.amount = amount;
    }
    let mut next = Conversation {
        topic: topic.into(),
        amount: reply.amount.clone(),
        ..Default::default()
    };
    if topic == "send" {
        // Never silently resolve a partial name. A changed recipient gets a fresh draft.
        let saved = recipient(req, q);
        if let Some(code) = codes.first() {
            reply.destination = code.to_string();
        } else if let Some(person) = saved {
            reply.destination = person.destination.clone();
            next.contact = person.name.clone();
        } else if let Some(prev) = previous {
            if parsed.is_some() && !lower.contains(" to ") {
                reply.destination = prev.destination.clone();
                next.contact = prev.contact.clone();
                if !next.contact.is_empty()
                    && contact(req, &next.contact).map(|c| &c.destination)
                        != Some(&reply.destination)
                {
                    return Reply::new(
                        "contacts",
                        "That saved recipient changed. Please choose the destination again.",
                    );
                }
            }
        }
        if !reply.destination.is_empty() {
            let who = if next.contact.is_empty() {
                "this destination"
            } else {
                &next.contact
            };
            reply.text = format!("Send{display} to {who}? Verify the destination, amount and fees in Send before confirming.");
            next.destination = reply.destination.clone();
        }
    }
    next.save(&mut reply);
    reply
}
