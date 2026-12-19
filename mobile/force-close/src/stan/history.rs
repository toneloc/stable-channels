use super::actions::{contact, Conversation};
use super::{ledger, NaiveDate, Payment, Reply, Request};
use chrono::{Datelike, Days, Months};

pub(super) const TOPICS: &[&str] = &[
    "spent",
    "received",
    "fees",
    "largest",
    "tradeHistory",
    "holding",
    "change",
    "history",
    "stability",
    "tax",
];

struct Period {
    from: NaiveDate,
    until: NaiveDate,
    label: String,
}

fn month_number(word: &str) -> Option<u32> {
    [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ]
    .iter()
    .position(|name| word == *name || word == &name[..3])
    .map(|i| i as u32 + 1)
}

impl Period {
    fn parse(text: &str, today: NaiveDate, topic: &str) -> Option<Self> {
        let start = today.with_day(1)?;
        let year = today.with_ordinal(1)?;
        let week =
            today.checked_sub_days(Days::new(today.weekday().num_days_from_monday() as u64))?;
        let mut dates: Vec<_> = text
            .split_whitespace()
            .filter_map(|w| {
                w.trim_end_matches(['.', '?', ','])
                    .parse::<NaiveDate>()
                    .ok()
            })
            .collect();
        let years: Vec<_> = text
            .split_whitespace()
            .filter_map(|w| w.parse::<i32>().ok())
            .filter(|&y| (2009..=9999).contains(&y))
            .collect();
        let has = |s: &str| text.contains(s);
        // Resolve explicit days before broad qualifiers like “this year”.
        // An incomplete range needs clarification, never a silently wider report.
        let words: Vec<_> = text
            .split_whitespace()
            .map(|w| w.trim_end_matches([',', '.']))
            .collect();
        for pair in words.windows(2) {
            if let (Some(month), Ok(day)) = (month_number(pair[0]), pair[1].parse::<u32>()) {
                if day >= 2009 {
                    continue;
                }
                if years.len() > 1 {
                    return None;
                }
                let year = years.first().copied().unwrap_or_else(|| {
                    today.year()
                        - i32::from(
                            has("last year") || (!has("this year") && month > today.month()),
                        )
                });
                dates.push(NaiveDate::from_ymd_opt(year, month, day)?);
            }
        }
        if dates.len() > 2 || (has("between ") && dates.len() != 2) {
            return None;
        }
        let mut end = today;
        let from = if let Some(&first) = dates.first() {
            end = dates
                .get(1)
                .copied()
                .unwrap_or(if has("since") { today } else { first });
            first
        } else if has("yesterday") {
            end = today.pred_opt()?;
            end
        } else if has("today") {
            today
        } else if has("last month") || has("previous month") {
            end = start.pred_opt()?;
            start.checked_sub_months(Months::new(1))?
        } else if has("last week") || has("previous week") {
            end = week.pred_opt()?;
            week.checked_sub_days(Days::new(7))?
        } else if has("this week")
            || has("weekly")
            || has("start of the week")
            || has("since monday")
        {
            week
        } else if has("last year") || has("previous year") {
            end = year.pred_opt()?;
            end.with_ordinal(1)?
        } else if has("this year")
            || has("ytd")
            || has("year to date")
            || has("start of the year")
            || has("beginning of the year")
        {
            year
        } else if has("all time") || has("in total") || has("ever") || has("lifetime") {
            NaiveDate::from_ymd_opt(2009, 1, 1)?
        } else if has(" days") {
            let days = text
                .split_whitespace()
                .find_map(|w| w.parse::<u64>().ok())?;
            today.checked_sub_days(Days::new(days.checked_sub(1)?))?
        } else {
            let selected_year = years.first().copied().unwrap_or(today.year());
            let month = text.split_whitespace().find_map(month_number);
            if let Some(month) = month {
                let y = if years.is_empty() && month > today.month() {
                    selected_year - 1
                } else {
                    selected_year
                };
                let first = NaiveDate::from_ymd_opt(y, month, 1)?;
                end = first
                    .checked_add_months(Months::new(1))?
                    .pred_opt()?
                    .min(today);
                first
            } else if !years.is_empty() || topic == "tax" {
                if years.len() > 1 {
                    return None;
                }
                if !has("since") {
                    end = NaiveDate::from_ymd_opt(selected_year, 12, 31)?.min(today);
                }
                NaiveDate::from_ymd_opt(selected_year, 1, 1)?
            } else if has("this month")
                || has("monthly")
                || matches!(topic, "spent" | "fees" | "received" | "stability")
            {
                start
            } else {
                NaiveDate::from_ymd_opt(2009, 1, 1)?
            }
        };
        if has("since") {
            end = today;
        }
        if from > end || end > today {
            return None;
        }
        let label = if from == end {
            format!("{from}")
        } else if from.year() == 2009 && end == today {
            "All available history".into()
        } else {
            format!("{from} – {end}")
        };
        Some(Self {
            from,
            until: end,
            label,
        })
    }
    fn contains(&self, date: NaiveDate) -> bool {
        (self.from..=self.until).contains(&date)
    }
}

fn total(rows: &[&Payment], fee: bool) -> String {
    let mut usd = 0.0;
    let mut msat = 0u128;
    let mut missing = 0;
    for p in rows {
        let (amount, value) = if fee {
            (p.fee_msat, p.fee_usd)
        } else {
            (p.amount_msat, p.amount_usd)
        };
        msat += amount as u128;
        if let Some(value) = value {
            usd += value;
        } else {
            missing += 1;
        }
    }
    let sats = format!("{}.{:03}", msat / 1000, msat % 1000);
    let sats = sats.trim_end_matches('0').trim_end_matches('.');
    let unit = if msat == 1000 { "sat" } else { "sats" };
    if missing > 0 {
        format!("{sats} {unit} · USD incomplete ({missing} missing values)")
    } else {
        format!("${usd:.2} · {sats} {unit}")
    }
}

fn trade_summary(req: &Request, period: &Period) -> String {
    let mut buys = 0.0;
    let mut sales = 0.0;
    let mut quantity = 0.0;
    let mut valued = 0.0;
    for row in req.trades.iter().flatten().filter(|t| {
        period.contains(t.date) && matches!(t.status.as_str(), "accepted" | "completed")
    }) {
        if row.action == "buy" {
            buys += row.amount_usd;
            if row.btc_price > 0.0 {
                quantity += row.amount_usd / row.btc_price;
                valued += row.amount_usd;
            }
        } else if row.action == "sell" {
            sales += row.amount_usd;
        }
    }
    let mut answer = format!("Converted to BTC ${buys:.2}\nConverted to USD ${sales:.2}");
    if quantity > 0.0 {
        answer.push_str(&format!(
            "\nAverage BTC price on priced buys ${:.2} before fees.",
            valued / quantity
        ));
    }
    answer
}

fn recipient_name<'a>(query: &'a str, topic: &str) -> Option<&'a str> {
    let prefixes: &[&str] = if topic == "received" {
        &[" from "]
    } else {
        &[" to ", " sent ", " pay ", " paid ", " send "]
    };
    let tail = prefixes
        .iter()
        .find_map(|prefix| query.split_once(prefix).map(|(_, rest)| rest))?;
    let end = [
        " this ",
        " last ",
        " in ",
        " since ",
        " today",
        " yesterday",
        " during ",
        " between ",
        " for ",
        " on ",
    ]
    .iter()
    .filter_map(|sep| tail.find(sep))
    .min()
    .unwrap_or(tail.len());
    let name = tail[..end].trim();
    let first = name.split_whitespace().next()?;
    let qualifiers = [
        "in",
        "out",
        "on",
        "last",
        "this",
        "today",
        "yesterday",
        "all",
        "since",
        "date",
        "bitcoin",
        "usd",
        "btc",
        "for",
        "during",
        "between",
        "money",
        "so",
        "over",
        "to",
        "via",
        "each",
        "every",
        "year",
        "monthly",
        "lightning",
        "onchain",
        "on-chain",
        "ever",
        "sats",
        "from",
        "by",
        "using",
        "within",
        "across",
    ];
    let date = month_number(first).is_some()
        && name
            .split_whitespace()
            .nth(1)
            .is_some_and(|day| day.parse::<u32>().is_ok());
    (first.starts_with(char::is_alphabetic) && !date && !qualifiers.contains(&first))
        .then_some(name)
}

fn history_filter(q: &str, enabled: bool) -> Option<&'static str> {
    if q.contains("onchain") || q.contains("on-chain") || q.contains("on chain") {
        Some("On-chain")
    } else if q.contains("lightning") {
        Some("Lightning")
    } else if enabled && (q.contains("trade fee") || q.contains("trading fee")) {
        Some("Trades")
    } else if enabled && q.contains("stability fee") {
        Some("Stability")
    } else {
        None
    }
}

fn matches_filter(p: &Payment, filter: Option<&str>) -> bool {
    let onchain = matches!(
        p.payment_type.as_str(),
        "onchain" | "channel_close" | "channel_open" | "splice_in" | "splice_out"
    );
    match filter {
        Some("On-chain") => onchain,
        Some("Lightning") => !onchain && p.payment_type != "trade",
        Some("Trades") => p.payment_type == "trade",
        Some("Stability") => p.payment_type == "stability",
        _ => true,
    }
}

pub(super) fn answer(req: &Request, topic: &str, previous: Option<&Conversation>) -> Reply {
    if !req.stability_enabled && matches!(topic, "stability" | "tradeHistory" | "holding") {
        return Reply::new("none", "That feature is unavailable in this build.");
    }
    let q = req
        .question
        .trim()
        .trim_end_matches(['?', '!', '.'])
        .to_lowercase();
    let period_text = if q == "stability only"
        || q == "fees only"
        || q == "what about fees"
        || q == "what about stability"
    {
        previous.map_or(&q, |p| &p.period)
    } else {
        &q
    };
    let Some(period) = Period::parse(period_text, req.today, topic) else {
        return Reply::new("none","Which dates should I use? Try this month, last year, or two dates like 2025-01-01 to 2025-06-30.");
    };
    let mut next = Conversation {
        topic: topic.into(),
        period: period_text.clone(),
        ..Default::default()
    };
    let mut destination = None;
    if matches!(topic, "spent" | "received" | "history" | "largest") {
        let name = recipient_name(&q, topic).or_else(|| {
            previous
                .filter(|p| p.topic == topic && !p.contact.is_empty())
                .map(|p| p.contact.as_str())
        });
        if let Some(name) = name {
            let Some(person) = contact(req, name) else {
                return Reply::new(
                    "contacts",
                    "I couldn’t match that name to one saved recipient. Check your contacts.",
                );
            };
            next.contact = person.name.clone();
            destination = Some(&person.destination);
        }
    }
    if req.payments.is_none() || req.trades.is_none() {
        return Reply::new("ledger", "");
    }
    if topic == "tax" {
        let mut report = ledger::tax(req, period.from.year());
        next.save(&mut report);
        return report;
    }
    let filter = if matches!(topic, "spent" | "received" | "history" | "largest" | "fees") {
        history_filter(&q, req.stability_enabled)
    } else {
        None
    };
    let amount = if topic == "history" && q.contains('$') {
        let prices: Vec<_> = q
            .split_whitespace()
            .filter(|s| s.starts_with('$'))
            .collect();
        let Ok(Some(value)) = super::actions::dollars(&prices.join(" ")) else {
            return Reply::new(
                "none",
                "Try searching for one amount, like “Find my $20 payment”.",
            );
        };
        Some(value.parse::<f64>().expect("validated decimal amount"))
    } else {
        None
    };
    let payments = ledger::settled(req);
    let rows: Vec<_> = payments
        .iter()
        .filter(|p| {
            period.contains(p.date)
                && matches_filter(p, filter)
                && amount.is_none_or(|target| {
                    p.amount_usd.is_some_and(|usd| {
                        if q.contains("over ") || q.contains("more than ") {
                            usd > target
                        } else if q.contains("under ") || q.contains("less than ") {
                            usd < target
                        } else {
                            (usd * 100.0).round() == (target * 100.0).round()
                        }
                    })
                })
                && destination.is_none_or(|d| {
                    p.address.as_ref() == Some(d) || p.counterparty.as_ref() == Some(d)
                })
        })
        .collect();
    let external: Vec<_> = rows
        .iter()
        .copied()
        .filter(|p| !p.self_send && p.amount_msat > 0)
        .collect();
    let sent: Vec<_> = external
        .iter()
        .copied()
        .filter(|p| p.direction == "sent")
        .collect();
    let received: Vec<_> = external
        .iter()
        .copied()
        .filter(|p| p.direction == "received")
        .collect();
    let stability = |rows: &[&Payment]| {
        total(
            &rows
                .iter()
                .copied()
                .filter(|p| p.payment_type == "stability")
                .collect::<Vec<_>>(),
            false,
        )
    };
    let this_month = topic == "spent"
        && period.from.day() == 1
        && period.from.month() == req.today.month()
        && period.from.year() == req.today.year()
        && period.until == req.today
        && next.contact.is_empty()
        && filter.is_none();
    let summary = match topic {
        "change" => {
            let incoming = received.iter().map(|p| p.amount_msat as i128).sum::<i128>();
            let outgoing = sent.iter().map(|p| p.amount_msat as i128).sum::<i128>();
            let fees = rows.iter().map(|p| p.fee_msat as i128).sum::<i128>();
            format!(
                "Net recorded change · {:+.3} sats after fees\nReceived · {}\nSent · {}\nFees · {}",
                (incoming - outgoing - fees) as f64 / 1000.0,
                total(&received, false),
                total(&sent, false),
                total(&rows, true)
            )
        }
        "holding" => {
            let mut impact = 0i128;
            for p in &rows {
                if p.payment_type == "stability" {
                    impact += if p.direction == "received" {
                        p.amount_msat as i128
                    } else {
                        -(p.amount_msat as i128)
                    };
                }
                if matches!(p.payment_type.as_str(), "stability" | "trade") {
                    impact -= p.fee_msat as i128;
                }
            }
            let mut result = format!(
                "Compared with holding BTC · {:+.3} sats",
                impact as f64 / 1000.0
            );
            if req.price > 0.0 {
                result.push_str(&format!(
                    " (${:+.2} at today’s rate)",
                    impact as f64 * req.price / 100_000_000_000.0
                ));
            }
            result.push_str("\nEstimate from recorded stability receipts minus sends and related fees, with all other activity kept the same.");
            result
        }
        "tradeHistory" => trade_summary(req, &period),
        "fees" => format!("Fees paid · {}", total(&rows, true)),
        "spent" => {
            let when = if this_month { " so far this month" } else { "" };
            let mut text = if sent.is_empty() {
                format!("You’ve sent $0.00{when}.")
            } else {
                let count = sent.len();
                let noun = if count == 1 { "payment" } else { "payments" };
                format!("{count} outgoing {noun}{when} · {}", total(&sent, false))
            };
            if rows
                .iter()
                .any(|p| p.fee_msat > 0 || p.fee_usd.is_some_and(|usd| usd > 0.0))
            {
                text.push_str(&format!("\nFees · {}", total(&rows, true)));
            }
            if req.stability_enabled && sent.iter().any(|p| p.payment_type == "stability") {
                text.push_str(&format!(
                    "\nIncludes stability payments · {}",
                    stability(&sent)
                ));
            }
            text
        }
        "received" => format!("{} receipts · {}", received.len(), total(&received, false)),
        "stability" => {
            let net: i128 = external
                .iter()
                .filter(|p| p.payment_type == "stability")
                .map(|p| {
                    if p.direction == "received" {
                        p.amount_msat as i128
                    } else {
                        -(p.amount_msat as i128)
                    }
                })
                .sum();
            format!(
                "Stability received · {}\nSent · {}\nNet · {:+.3} sats before fees",
                stability(&received),
                stability(&sent),
                net as f64 / 1000.0
            )
        }
        "largest" => {
            let pool = if q.contains("receiv") {
                &received
            } else {
                &sent
            };
            if let Some(p) = pool.iter().max_by_key(|p| p.amount_msat) {
                format!(
                    "Largest in sats · {} on {}\n{}",
                    p.direction,
                    p.date,
                    total(&[p], false)
                )
            } else {
                "No matching payments.".into()
            }
        }
        _ => {
            let pool =
                if q.contains("last pay") || q.contains("last send") || q.contains("last sent") {
                    &sent
                } else {
                    &external
                };
            let count = if [
                "last payment",
                "last transaction",
                "last pay ",
                "last send ",
                "last sent ",
            ]
            .iter()
            .any(|term| q.contains(term))
            {
                1
            } else {
                5
            };
            let lines: Vec<_> = pool
                .iter()
                .rev()
                .take(count)
                .map(|p| format!("{} · {} · {}", p.date, p.direction, total(&[p], false)))
                .collect();
            if lines.is_empty() {
                "No matching completed payments.".into()
            } else {
                lines.join("\n")
            }
        }
    };
    let mut scope = if next.contact.is_empty() {
        String::new()
    } else {
        format!("\n{} · exact destination matches only", next.contact)
    };
    if let Some(label) = filter {
        scope.push_str(&format!(" · {label}"));
    }
    if amount.is_some() {
        scope.push_str(" · Recorded USD values only");
    }
    let text = if this_month {
        summary
    } else {
        format!("{}{scope}\n{summary}", period.label)
    };
    let mut reply = Reply::new("history", text);
    next.save(&mut reply);
    reply
}
