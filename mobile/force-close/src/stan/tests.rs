use super::*;
fn wallet(question: &str) -> Request {
    Request {
        question: question.to_string(),
        today: "2026-12-18".parse().unwrap(),
        online: true,
        synced: true,
        ready: true,
        price: 100000.0,
        balance_sats: 1_000_000,
        spendable_sats: 600_000,
        stable_usd: 200.0,
        stability_enabled: true,
        ..Default::default()
    }
}

#[test]
fn english_commands_use_the_native_review_routes() {
    for (query, expected) in [
        ("send $20 to a Bitcoin address", "send"),
        ("send $20 to this invoice", "send"),
        ("pay this invoice", "send"),
        ("please send John $99", "send"),
        ("I want to transfer $12 to my friend", "send"),
        ("show me an invoice", "anyInvoice"),
        ("create a $20 invoice", "receive"),
        ("Request $50", "receive"),
        ("show me a receive address", "address"),
        ("show my Bitcoin address", "address"),
        ("receive bitcoin on chain", "address"),
        ("stabilize $50", "sell"),
        ("sell $50 of BTC", "sell"),
        ("buy $20 of bitcoin", "buy"),
        ("convert $55 from USD to BTC", "buy"),
        ("convert $155 from BTC to USD", "sell"),
        ("show my contacts", "contacts"),
        ("open settings", "settings"),
        ("what did I spend this month", "ledger"),
        ("how much have I received", "ledger"),
        ("calculate my taxes for 2025", "ledger"),
        ("why can’t I send $900", "history"),
    ] {
        let res = respond(&wallet(query));
        assert_eq!(
            res.action,
            expected,
            "{query}: {:?} / {}",
            model::classify(query),
            res.text
        );
    }
}

#[test]
fn no_guessing_on_ambiguous_money_or_unsupported_requests() {
    for q in [
        "send -20",
        "pay $4.333",
        "pay $30 or $100",
        "buy 1 bitcoin",
        "send 500 sats",
        "send 0",
        "send me $2 tomorrow",
        "don’t send $25",
        "sell $5 and buy $3",
        "send $10 if BTC goes up",
        "tell me the weather",
    ] {
        assert_eq!(respond(&wallet(q)).action, "none", "{q}");
    }
    let mut req = wallet("stabilize $40");
    req.stability_enabled = false;
    assert_eq!(respond(&req).action, "none");
    req.question = "send $10".into();
    req.online = false;
    assert_eq!(respond(&req).action, "none");
}

#[test]
fn followup_retains_only_exact_destination_and_editable_usd() {
    let mut req = wallet("Send $1,234.50 to John");
    req.contacts.push(Contact {
        name: "John".into(),
        destination: "john@example.org".into(),
    });
    let res = respond(&req);
    assert_eq!(res.amount, "1234.50");
    assert_eq!(res.destination, "john@example.org");
    req.context = res.context;
    req.question = "actually make that $21".into();
    let res = respond(&req);
    assert_eq!(res.amount, "21.00");
    assert_eq!(res.destination, "john@example.org");
    req.contacts.clear();
    assert!(respond(&req).destination.is_empty());
    req.question = "send $54".into();
    req.context = respond(&req).context;
    req.question = "lnbc1sampleinvoiceforrouting123456".into();
    let res = respond(&req);
    assert_eq!(res.destination, req.question);
    assert_eq!(res.amount, "54.00");
}

#[test]
fn basic_bitcoin_answers_and_live_projections() {
    for (query, part) in [
        ("what's the second best crypto asset?", "no second best"),
        ("what is Bitcoin?", "bitcoin"),
        ("what is Lightning?", "channel"),
        ("what is a satoshi?", "100,000,000"),
        ("What if bitcoin fell 30%?", "$760.00"),
        ("What if Bitcoin hits $150k?", "$1400.00"),
        ("what is my balance?", "$1000.00"),
        ("How much can I send?", "600000"),
        ("what is a lightning invoice?", "invoice"),
    ] {
        let res = respond(&wallet(query));
        assert!(
            res.text.to_lowercase().contains(part),
            "{query}: {:?} / {}",
            model::classify(query),
            res.text
        );
    }
}

#[test]
fn local_calendar_and_complete_ledger_are_used_for_followups() {
    let mut req = wallet("how much have I sent this month?");
    req.trades = Some(vec![]);
    req.payments = Some(
        (1..=62)
            .map(|id| Payment {
                id,
                payment_type: "stability".into(),
                date: if id == 1 { "2026-11-30" } else { "2026-12-01" }
                    .parse()
                    .unwrap(),
                amount_msat: 100_000,
                amount_usd: Some(1.0),
                status: "completed".into(),
                direction: "sent".into(),
                ..Payment::default()
            })
            .collect(),
    );
    let res = respond(&req);
    assert!(res.text.contains("$61.00"), "{}", res.text);
    req.context = res.context;
    req.question = "and last month?".into();
    let res = respond(&req);
    assert!(res.text.contains("$1.00"), "{}", res.text);
    assert!(res.text.contains("2026-11-01"));
    req.question = "calculate my taxes for 2026".into();
    let res = respond(&req);
    assert_eq!(res.action, "tax");
    assert!(res.csv.contains("Stability"));
}

#[test]
fn bridge_rejects_broken_snapshots_instead_of_inventing_a_balance() {
    let res: serde_json::Value = serde_json::from_str(&reply("{}")).unwrap();
    assert_eq!(res["action"], "none");
    assert!(res["text"].as_str().unwrap().contains("snapshot"));
}

#[test]
fn payee_and_currency_safeguards() {
    let mut req = wallet("send twenty dollars to John");
    req.contacts.push(Contact {
        name: "John".into(),
        destination: "john@example.org".into(),
    });
    let res = respond(&req);
    assert_eq!(res.destination, "john@example.org");
    assert_eq!(res.amount, "20.00");
    for q in [
        "send to John 2",
        "send 2000 msats",
        "send 1000 yen to John",
        "send 3 pesos",
        "send $30 USDT",
    ] {
        req.question = q.into();
        let res = respond(&req);
        assert_eq!(res.action, "none", "{q} / {}", res.text);
    }
}

#[test]
fn search_respects_amount_network_and_relevant_dates() {
    let mut req = wallet("how much did I pay in Lightning fees this year?");
    req.trades = Some(vec![]);
    req.payments = Some(
        ["lightning", "onchain"]
            .into_iter()
            .enumerate()
            .map(|(index, kind)| Payment {
                id: index as i64 + 1,
                payment_type: kind.into(),
                date: "2026-01-05".parse().unwrap(),
                amount_msat: 100_000_000,
                fee_msat: 1_000_000,
                btc_price: Some(100_000.0),
                status: "completed".into(),
                direction: "sent".into(),
                ..Payment::default()
            })
            .collect(),
    );
    let answer = respond(&req);
    assert!(
        answer.text.contains("$1.00") && !answer.text.contains("$2.00"),
        "{}",
        answer.text
    );
    req.question = "find my $100 payment".into();
    assert!(respond(&req).text.contains("$100.00"));
    req.question = "show payments over $250".into();
    assert!(respond(&req).text.contains("No matching"));
    req.question = "how much have I sent since 2025?".into();
    assert!(respond(&req).text.contains("$200.00"));
}

#[test]
fn connectivity_questions_are_learned_and_read_only_even_after_a_report() {
    let mut req = wallet("how much have i spent");
    req.payments = Some(vec![]);
    req.trades = Some(vec![]);
    let spending = respond(&req);
    assert_eq!(spending.action, "history");
    assert_eq!(spending.text, "You’ve sent $0.00 so far this month.");
    req.context = spending.context;
    for question in [
        "do i have to stay online?",
        "do i need to stay online all the time?",
        "do i have to be connected to the internet at all times?",
        "What happens if my phone dies?",
        "do i have to leave the app on?",
        "What if I go offline for a few days?",
        "what if the price of bitcoin drops while i'm offline?",
        "what if I don't have internet?",
        "will stability payments work with my phone locked?",
    ] {
        assert_eq!(
            model::classify(question),
            Some("connectivity"),
            "{question}"
        );
        req.question = question.into();
        for online in [true, false] {
            req.online = online;
            let answer = respond(&req);
            assert_eq!(answer.action, "none", "{question}: {}", answer.text);
            assert!(
                answer.text.contains("offline") && answer.text.contains("stability payments"),
                "{question}: {}",
                answer.text
            );
            assert!(answer.amount.is_empty() && answer.destination.is_empty());
        }
    }
    req.question = "do I have to be online?".into();
    req.stability_enabled = false;
    let reply = respond(&req);
    assert!(reply.text.contains("offline") && !reply.text.contains("stability"));
    req.question = "and all time?".into();
    assert!(respond(&req).text.contains("All available history"));
}

#[test]
fn distinguish_connectivity_from_live_status_and_payment_commands() {
    for (q, part) in [
        ("am i online?", "online and synced"),
        ("is my wallet connected?", "online and synced"),
        ("am i offline?", "online and synced"),
        ("can i pay a lightning invoice offline?", "internet to send"),
        (
            "do I need to be online in order to send money?",
            "internet to send",
        ),
        (
            "do i need to be online to receive a payment?",
            "on-chain address",
        ),
        ("can i get paid if the app isn't open?", "Lightning invoice"),
        (
            "do i have to enable push notifications?",
            "Push notifications",
        ),
        ("does Stan work without internet?", "saved history"),
        ("how much do I have?", "$1000.00"),
        ("how does this work?", "dollar target"),
    ] {
        let answer = respond(&wallet(q));
        assert_eq!(answer.action, "none", "{q}: {}", answer.text);
        assert!(answer.text.contains(part), "{q}: {}", answer.text);
    }
    let mut req = wallet("why am i offline?");
    req.online = false;
    assert!(respond(&req).text.contains("wallet is offline"));
    req.question = "do I need to pay taxes?".into();
    assert_eq!(respond(&req).action, "ledger");
}

#[test]
fn explain_a_previous_invoice_without_reopening_it() {
    let mut req = wallet("Create a $20 invoice");
    req.context = respond(&req).context;
    req.question = "how does this work?".into();
    let answer = respond(&req);
    assert_eq!(answer.action, "none");
    assert!(answer.text.contains("Lightning invoice"));
    assert!(answer.text.contains("QR code"));
    assert!(answer.amount.is_empty());
    req.question = "how does stabilization work?".into();
    assert!(respond(&req).text.contains("dollar target"));
}

#[test]
fn spending_keeps_nonzero_fees_and_subsat_precision() {
    let mut req = wallet("how much have i spent");
    req.trades = Some(vec![]);
    req.payments = Some(vec![Payment {
        date: req.today,
        payment_type: "lightning".into(),
        amount_msat: 21_000,
        fee_msat: 125,
        amount_usd: Some(0.02),
        fee_usd: Some(0.0),
        direction: "sent".into(),
        status: "completed".into(),
        ..Default::default()
    }]);
    let answer = respond(&req);
    assert!(
        answer.text.contains("1 outgoing payment so far this month"),
        "{}",
        answer.text
    );
    assert!(answer.text.contains("21 sats"));
    assert!(answer.text.contains("0.125 sats"));
    assert!(!answer.text.contains("stability"));
    req.payments.as_mut().unwrap()[0].self_send = true;
    let answer = respond(&req);
    assert!(answer.text.contains("sent $0.00") && answer.text.contains("0.125 sats"));
    req.question = "how much have i spent on-chain last month?".into();
    let answer = respond(&req);
    assert!(answer.text.contains("2026-11-01") && answer.text.contains("On-chain"));
}

#[test]
fn product_questions_are_read_only_and_separate_from_wallet_reports() {
    for (q, expected) in [
        ("Do you use stablecoins?", "hold bitcoin"),
        ("Does the provider have my keys?", "keys on this device"),
        ("how should I fund my account?", "Lightning invoice"),
        ("what does it cost?", "1%"),
        ("what are the trading fees?", "1%"),
        ("who is on the other side?", "Stable Channels node"),
        ("how often does the system settle?", "two minutes"),
        ("where do you get the BTC/USD price?", "median"),
        (
            "does the price of bitcoin going down affect my stable balance?",
            "provider",
        ),
        ("what happens in a sharp price move?", "isn’t guaranteed"),
        ("is it possible to close my channel?", "confirmation"),
        ("how do i stop stabilizing?", "convert"),
        (
            "where do i find the documentation?",
            "https://stablechannels.com/",
        ),
    ] {
        let mut req = wallet(q);
        req.ready = false;
        req.online = false;
        let answer = respond(&req);
        assert_eq!(answer.action, "none", "{q}: {}", answer.text);
        assert!(
            answer.text.contains(expected),
            "{q}: {:?} / {}",
            model::classify(q),
            answer.text
        );
    }
    for q in [
        "show my fees",
        "what did I pay in trading fees this year?",
        "how much have I spent on fees?",
    ] {
        assert_eq!(respond(&wallet(q)).action, "ledger", "{q}");
    }
    let mut req = wallet("What does it cost?");
    req.stability_enabled = false;
    assert!(!respond(&req).text.contains("1%"));
}

#[test]
fn requests_to_be_paid_never_prepare_an_outbound_payment() {
    for (q, expected) in [
        (
            "Show the Bitcoin address I can give someone to pay me.",
            "address",
        ),
        (
            "Make a Lightning request for $32 so my friend can pay me.",
            "receive",
        ),
        ("Make me an invoice for someone to pay me", "anyInvoice"),
    ] {
        let answer = respond(&wallet(q));
        assert_eq!(answer.action, expected, "{q}: {}", answer.text);
    }
}

#[test]
fn explicit_spending_dates_take_precedence_over_a_year_qualifier() {
    let mut req = wallet("What did I spend between March 1 and March 31 this year?");
    req.payments = Some(vec![]);
    req.trades = Some(vec![]);
    let result = respond(&req);
    assert!(
        result.text.contains("2026-03-01 – 2026-03-31"),
        "{}",
        result.text
    );
    for question in [
        "what have i spent between Feb 30 and March 1?",
        "what did I spend between March and May?",
    ] {
        req.question = question.into();
        assert!(respond(&req).text.contains("Which dates"), "{question}");
    }
    req.question = "add up my fees since the start of the year".into();
    assert!(respond(&req).text.contains("2026-01-01"));
}

// Curated after error analysis. These are regression cases, not a blind test
// or training input. For accuracy estimates, collect new prompts before tuning.
#[test]
fn english_intent_regressions_and_read_only_product_questions() {
    let mut failures = Vec::new();
    for row in include_str!("regression.tsv").lines() {
        let (expected, q) = row.split_once('\t').unwrap();
        let predicted = model::classify(q);
        if predicted != Some(expected) {
            failures.push(format!("{q}: expected {expected}, got {predicted:?}"));
        }
        let answer = respond(&wallet(q));
        let valid = match expected {
            "send" => answer.action == "send",
            "receive" => matches!(answer.action, "receive" | "anyInvoice"),
            "address" => answer.action == "address",
            "spent" | "fees" => answer.action == "ledger",
            "trouble" => matches!(answer.action, "none" | "history"),
            _ => answer.action == "none" && !answer.text.contains("not sure what you mean"),
        };
        if !valid {
            failures.push(format!("{q}: {} / {}", answer.action, answer.text));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn automatic_payments_and_other_payers_are_not_send_commands() {
    for q in [
        "Can a friend pay my first invoice to get me set up?",
        "Would being a penny below my target be enough to trigger a payment?",
        "Can somebody send a payment to my friend?",
        "Would a payment for $1 work?",
    ] {
        let answer = respond(&wallet(q));
        assert_ne!(answer.action, "send", "{q}: {}", answer.text);
        assert!(answer.amount.is_empty() && answer.destination.is_empty());
    }
}
