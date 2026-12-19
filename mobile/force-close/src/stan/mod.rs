//! On-device wallet assistant. No signing, network access or wallet mutation.
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    question: String,
    model_path: Option<String>,
    today: NaiveDate,
    #[serde(default)]
    context: String,
    stability_enabled: bool,
    online: bool,
    ready: bool,
    synced: bool,
    price: f64,
    balance_sats: u64,
    spendable_sats: u64,
    onchain_sats: u64,
    stable_usd: f64,
    #[serde(default)]
    contacts: Vec<Contact>,
    #[serde(default)]
    basis: Vec<Basis>,
    payments: Option<Vec<Payment>>,
    trades: Option<Vec<Trade>>,
}

#[derive(Deserialize)]
struct Contact {
    name: String,
    destination: String,
}

#[derive(Deserialize)]
struct Basis {
    id: i64,
    date: NaiveDate,
    usd: f64,
}

#[derive(Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Payment {
    id: i64,
    date: NaiveDate,
    created_at: i64,
    payment_type: String,
    direction: String,
    amount_msat: u64,
    #[serde(rename = "amountUSD")]
    amount_usd: Option<f64>,
    btc_price: Option<f64>,
    fee_msat: u64,
    #[serde(rename = "feeUSD")]
    fee_usd: Option<f64>,
    status: String,
    payment_id: Option<String>,
    address: Option<String>,
    counterparty: Option<String>,
    #[serde(default)]
    self_send: bool,
}

#[derive(Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Trade {
    id: i64,
    date: NaiveDate,
    created_at: i64,
    #[serde(rename = "amountUSD")]
    amount_usd: f64,
    btc_price: f64,
    #[serde(rename = "feeUSD")]
    fee_usd: f64,
    #[serde(default)]
    fee_msat: u64,
    status: String,
    payment_id: Option<String>,
    action: String,
}

#[derive(Serialize)]
struct Review {
    id: i64,
    date: NaiveDate,
    received: NaiveDate,
    label: String,
    usd: Option<f64>,
}

#[derive(Serialize)]
struct Reply {
    #[serde(skip)]
    unknown: bool,
    generated: bool,
    text: String,
    context: String,
    action: &'static str,
    amount: String,
    destination: String,
    csv: String,
    review: Vec<Review>,
}

impl Reply {
    fn new(action: &'static str, text: impl Into<String>) -> Self {
        Self {
            unknown: false,
            generated: false,
            text: text.into(),
            context: String::new(),
            action,
            amount: String::new(),
            destination: String::new(),
            csv: String::new(),
            review: Vec::new(),
        }
    }
}

mod actions;
mod features;
mod help;
mod history;
mod language;
mod ledger;
mod model;
mod wallet;

use actions::{codes, draft, words, Conversation};

fn follow_up(
    req: &Request,
    prev: &Conversation,
    tokens: &[&str],
    only_code: bool,
) -> Option<Reply> {
    let text = req.question.trim();
    let any = |options: &[&str]| tokens.iter().any(|w| options.contains(w));
    if matches!(
        tokens,
        ["how", "does", "this" | "that" | "it", "work"]
            | ["how", "do", "i", "use", "it" | "this" | "that"]
    ) {
        if let Some(explanation) = help::explain_action(&prev.topic) {
            return Some(Reply::new("none", explanation));
        }
    }
    let is_period = any(&[
        "yesterday",
        "today",
        "month",
        "week",
        "year",
        "days",
        "lifetime",
        "ever",
        "ytd",
        "monthly",
        "weekly",
    ]) || tokens
        .windows(2)
        .any(|pair| matches!(pair, ["all", "time"] | ["in", "total"]))
        || tokens.iter().any(|t| t.len() == 4 && t.starts_with("20"));
    let new_query = any(&[
        "sent",
        "spent",
        "spending",
        "outgoing",
        "received",
        "incoming",
        "fees",
        "stability",
        "tax",
        "taxes",
        "payment",
        "payments",
        "trade",
        "balance",
        "largest",
        "biggest",
        "history",
        "send",
        "pay",
        "buy",
        "sell",
        "request",
        "invoice",
        "receive",
        "failed",
        "why",
        "price",
    ]);
    if history::TOPICS.contains(&prev.topic.as_str()) && is_period && !new_query {
        return Some(history::answer(req, &prev.topic, Some(prev)));
    }
    let update = tokens.iter().all(|s| {
        s.chars().all(|c| c.is_ascii_digit())
            || matches!(
                *s,
                "actually"
                    | "make"
                    | "that"
                    | "it"
                    | "usd"
                    | "dollars"
                    | "dollar"
                    | "instead"
                    | "change"
                    | "to"
                    | "please"
            )
    });
    let named = actions::contact(req, text).is_some();
    if matches!(prev.topic.as_str(), "send" | "receive" | "buy" | "sell")
        && ((update && text.chars().any(|c| c.is_ascii_digit()))
            || (prev.topic == "send" && (only_code || named) && prev.destination.is_empty()))
    {
        return Some(draft(req, &prev.topic, Some(prev)));
    }

    None
}

// Resolve explicit wallet terms and past-tense reports before considering a draft.
// Let the learned model handle paraphrases and decline uncertain matches.
fn intent(lower: &str, tokens: &[&str], has_code: bool, prediction: &'static str) -> &'static str {
    let any = |options: &[&str]| tokens.iter().any(|w| options.contains(w));
    // A description of how a feature works is distinct from a personal report.
    if matches!(
        prediction,
        "settlementTiming"
            | "productCost"
            | "pricing"
            | "counterparty"
            | "risk"
            | "stablecoin"
            | "custody"
    ) && !any(&[
        "spent",
        "paid",
        "received",
        "tax",
        "taxes",
        "yesterday",
        "month",
        "year",
        "failed",
        "error",
    ]) && !(lower.starts_with("what if") && lower.contains(['%', '$']))
    {
        return prediction;
    }
    if any(&[
        "can't",
        "cannot",
        "failed",
        "stuck",
        "unable",
        "troubleshoot",
        "troubleshooting",
        "offline",
        "error",
        "expired",
    ]) || lower.contains("not working")
    {
        "trouble"
    } else if lower.contains('$')
        && any(&["find", "search", "show", "list"])
        && any(&["transaction", "payment", "transactions", "payments"])
    {
        "history"
    } else if any(&["tax", "taxes", "fifo"])
        || lower.contains("cost basis")
        || lower.contains("capital gain")
    {
        "tax"
    } else if any(&["invoice", "invoices"])
        && (lower.starts_with("what is ")
            || lower.starts_with("what's a ")
            || lower.starts_with("explain "))
        && !any(&["my", "receive"])
    {
        "invoices"
    } else if !has_code
        && tokens
            .windows(2)
            .any(|pair| matches!(pair, ["pay" | "send", "me"]))
        && any(&["address", "invoice", "request", "qr"])
    {
        if any(&["address", "onchain"]) {
            "address"
        } else {
            "receive"
        }
    } else if any(&["held", "holding", "hodl"]) || lower.contains("never stabilized") {
        "holding"
    } else if lower.starts_with("what if")
        && any(&["bitcoin", "btc", "price"])
        && (lower.contains(|c: char| c.is_ascii_digit()) || lower.contains("double"))
    {
        "projection"
    } else if (any(&["fees"]) && any(&["stability", "trading", "trade", "lightning", "onchain"]))
        || (any(&["fee", "fees", "charges"])
            && any(&["paid", "spent", "pay", "total", "month", "year", "only"]))
    {
        "fees"
    } else if any(&["stability", "settlements"])
        && any(&[
            "paid", "received", "sent", "net", "only", "history", "cost", "save", "saved",
        ])
    {
        "stability"
    } else if any(&["last"]) && any(&["pay", "paid", "send", "sent"]) && any(&["when"]) {
        "history"
    } else if any(&["largest", "biggest", "highest"]) {
        "largest"
    } else if any(&["sent", "spent", "outgoing", "spending"]) {
        "spent"
    } else if any(&["received", "incoming"]) {
        "received"
    } else if lower.contains("can i pay") && any(&["invoice", "invoices"]) {
        "send"
    } else if lower.contains("how much can") && any(&["send", "pay", "spend", "withdraw"]) {
        "capacity"
    } else if any(&["send", "pay"])
        && (has_code || lower.starts_with("can you ") || lower.starts_with("would you "))
    {
        "send"
    } else if any(&["average"]) && any(&["purchase", "buy", "paid"]) {
        "tradeHistory"
    } else if any(&["address"])
        && any(&["receive", "receiving", "show", "deposit", "onchain"])
        && !any(&["send", "pay"])
    {
        "address"
    } else {
        prediction
    }
}

fn respond(req: &Request) -> Reply {
    let text = req.question.trim();
    if text.is_empty() || text.len() > 8192 {
        return Reply::new(
            "none",
            "Try one short wallet question or paste a payment request in Send.",
        );
    }
    let lower = text.to_lowercase().replace('’', "'");
    let tokens = words(&lower);
    let any = |options: &[&str]| tokens.iter().any(|w| options.contains(w));
    if (lower.contains("second best")
        || lower.contains("second-best")
        || lower.contains("2nd best"))
        && any(&["crypto", "cryptocurrency", "asset", "coin", "bitcoin"])
    {
        return Reply::new("none", "There is no second best. 😉");
    }
    if any(&["seed", "mnemonic"])
        || lower.contains("private key")
        || lower.contains("recovery phrase")
    {
        return Reply::new("none", "Your wallet keys stay on this device. Keep recovery words and private keys out of chat. Use the wallet’s backup controls in Settings.");
    }
    // Connectivity questions may mention a payment or a duration. Answer them
    // before trying to extend a draft or a previous history range.
    let prediction = model::classify(&lower).unwrap_or("");
    if prediction == "exit" && !any(&["cancel", "sent", "spent", "tax", "taxes"]) {
        return help::explain(req, prediction);
    }
    if prediction == "connectivity"
        && !any(&[
            "failed", "stuck", "error", "expired", "cancel", "tax", "taxes",
        ])
        && any(&[
            "online",
            "offline",
            "internet",
            "wifi",
            "connection",
            "connected",
            "disconnected",
            "service",
            "airplane",
            "plane",
            "signal",
            "reception",
            "data",
            "screen",
            "battery",
            "device",
            "notifications",
            "notification",
            "push",
            "app",
            "phone",
            "background",
            "open",
            "close",
            "closed",
            "running",
            "reconnect",
            "logged",
            "active",
        ])
    {
        return help::explain(req, prediction);
    }
    if any(&["cancel", "stop", "don't", "dont", "ignore", "forget"]) {
        return Reply::new(
            "none",
            "I’ve dropped the draft. You can check existing payments in History.",
        );
    }
    let prior: Option<Conversation> = serde_json::from_str(&req.context).ok();
    let code_list = codes(text);
    let only_code = code_list.len() == 1 && code_list[0] == text;
    if let Some(answer) = prior
        .as_ref()
        .and_then(|prev| follow_up(req, prev, &tokens, only_code))
    {
        return answer;
    }
    if only_code {
        return draft(req, "send", None);
    }
    let topic = intent(&lower, &tokens, !code_list.is_empty(), prediction);
    if topic == "projection"
        && !lower.contains(|c: char| c.is_ascii_digit())
        && !lower.contains("double")
    {
        return help::explain(req, "stableInfo");
    }
    if history::TOPICS.contains(&topic) {
        return history::answer(
            req,
            topic,
            prior
                .as_ref()
                .filter(|_| lower.starts_with("what about") || lower.contains(" only")),
        );
    }
    // A third party paying an invoice and a question about an automatic
    // payment are not instructions for this wallet to send money.
    let question_about_others = matches!(
        tokens.as_slice(),
        ["who" | "what" | "why" | "does" | "will", ..]
            | ["can" | "could" | "would" | "should", _, ..]
    ) && !matches!(tokens.as_slice(), [_, "i" | "you" | "we", ..]);
    let permitted = match topic {
        "send" => {
            !question_about_others
                && (any(&["send", "pay", "transfer", "withdraw", "scan"])
                    || (any(&["payment"])
                        && any(&["make", "prepare", "start", "initiate", "set", "ready"])))
        }
        "receive" => {
            any(&["receive", "request", "invoice", "qr", "bill", "paid"]) || lower == "any amount"
        }
        "address" => any(&["receive", "address", "deposit", "qr"]),
        "buy" => {
            any(&[
                "buy",
                "unstabilize",
                "destabilize",
                "convert",
                "move",
                "trade",
                "switch",
                "reduce",
            ]) || lower.contains("usd to btc")
        }
        "sell" => {
            any(&[
                "sell",
                "stabilize",
                "stabilise",
                "convert",
                "move",
                "trade",
                "put",
                "stable",
            ]) || lower.contains("btc to usd")
        }
        _ => false,
    };
    if permitted {
        // In “request $20 so they can pay me”, the payer is someone else.
        let request_to_be_paid = topic == "receive"
            && tokens
                .windows(2)
                .any(|pair| matches!(pair, ["pay" | "send", "me"]))
            && tokens
                .iter()
                .filter(|word| matches!(**word, "send" | "pay"))
                .count()
                == 1
            && !any(&["sell", "buy", "stabilize"]);
        if any(&[
            "not",
            "never",
            "later",
            "tomorrow",
            "every",
            "remind",
            "automatically",
            "if",
            "when",
            "schedule",
            "recurring",
            "unless",
        ]) || (!request_to_be_paid
            && any(&["send", "pay"])
            && any(&["sell", "buy", "receive", "request", "stabilize"]))
            || (any(&["buy"]) && any(&["sell"]))
        {
            return Reply::new("none", "I can prepare one immediate request at a time. You always confirm it in the wallet.");
        }
        return draft(req, topic, None);
    }
    match topic {
        "settings" => Reply::new("settings", "Open Settings to manage your wallet and Stan."),
        "contacts" => Reply::new("contacts", "Manage your saved recipients on this device."),
        "balance"|"capacity"|"price"|"projection" => wallet::snapshot(req,topic),
        "help"|"trouble"|"bitcoin"|"sats"|"lightning"|"onchain"|"invoices"|"stableInfo"
        |"stablecoin"|"custody"|"funding"|"productCost"|"counterparty"|"settlementTiming"
        |"pricing"|"risk"|"exit"|"resources" => help::explain(req,topic),
        _ => Reply { unknown: true, ..Reply::new("none", "I’m not sure what you mean. Try “Send $20”, “Show my receive address”, “How much did I spend this month?” or “Why can’t I send?”") },
    }
}

pub(super) fn reply(request: &str) -> String {
    let response = match serde_json::from_str::<Request>(request) {
        Ok(req) => language::answer(&req, respond(&req)),
        Err(_) => Reply::new(
            "none",
            "I couldn’t read this wallet snapshot. Refresh your wallet and try again.",
        ),
    };
    serde_json::to_string(&response).expect("reply has JSON-compatible fields")
}

#[cfg(test)]
mod tests;
