//! Read-only on-device generation. Generated text never becomes a command.
use super::{codes, words, Conversation, Reply, Request};

struct Lesson {
    id: &'static str,
    terms: &'static str,
    prefix: &'static str,
    facts: &'static str,
}

fn lessons() -> impl Iterator<Item = Lesson> {
    include_str!("lessons.tsv").lines().map(|line| {
        let mut fields = line.splitn(4, '\t');
        Lesson {
            id: fields.next().unwrap(),
            terms: fields.next().unwrap(),
            prefix: fields.next().unwrap(),
            facts: fields.next().unwrap(),
        }
    })
}

fn topic(context: &str) -> Option<String> {
    let memory: Conversation = serde_json::from_str(context).ok()?;
    Some(memory.topic.strip_prefix("learn/")?.to_owned())
}

fn grounded(lesson: &Lesson, text: &str, generated: bool) -> Reply {
    let mut reply = Reply::new("none", text);
    reply.generated = generated;
    Conversation {
        topic: format!("learn/{}", lesson.id),
        ..Default::default()
    }
    .save(&mut reply);
    reply
}

// Reject incomplete, repetitive answers, numbers, links and transaction claims.
// Lexical overlap is a quality check, not a proof of factual correctness.
fn clean(output: &str, facts: Option<&str>) -> Option<String> {
    let first = output.trim().lines().next()?.trim();
    let end = first.find(['.', '!', '?'])? + 1;
    let end = end + usize::from(first[end..].starts_with('"'));
    let line = first[..end].trim();
    if line.matches('"').count() % 2 != 0 {
        return None;
    }
    if !(15..=320).contains(&line.len())
        || line.contains(|c: char| c.is_ascii_digit() || c.is_control())
        || line.contains(['$', '@', '<', '>', ':', '/', '{', '}', '\u{60}'])
    {
        return None;
    }
    let lower = line.to_lowercase();
    if [
        "private key",
        "recovery",
        "password",
        "seed",
        "mnemonic",
        "passphrase",
        "click ",
        "i sent",
        "i've sent",
        "i have sent",
        "your balance",
        "you should",
        "confirmed your",
        "successfully",
        "investment",
        "recommend",
        "guarantee",
        "i'm sorry",
        "as an ai",
        "your funds",
        "your wallet has",
        "http",
        "www.",
        "the passage",
        "the provided text",
    ]
    .iter()
    .any(|s| lower.contains(s))
    {
        return None;
    }
    let tokens = words(&lower);
    if tokens.iter().any(|t| t.len() > 22)
        || tokens
            .windows(3)
            .enumerate()
            .any(|(i, w)| tokens[i + 1..].windows(3).any(|u| u == w))
    {
        return None;
    }
    if let Some(facts) = facts {
        let source = facts.to_lowercase();
        let source = words(&source);
        let content: Vec<_> = tokens.iter().filter(|t| t.len() >= 4).collect();
        let supported = content.iter().filter(|t| source.contains(t)).count();
        if supported < 2 || supported * 2 < content.len() {
            return None;
        }
    } else if tokens.iter().any(|t| {
        matches!(
            *t,
            "buy"
                | "sell"
                | "send"
                | "sent"
                | "balance"
                | "withdraw"
                | "pay"
                | "transfer"
                | "address"
                | "invoice"
                | "tax"
                | "wallet"
                | "fees"
                | "invest"
        )
    }) {
        return None;
    }
    Some(line.to_owned())
}

pub(super) fn answer(req: &Request, default: Reply) -> Reply {
    if !cfg!(stan_llm) {
        return default;
    }
    answer_with(req, default, generate)
}

fn answer_with(
    req: &Request,
    default: Reply,
    infer: impl FnOnce(&str, &str) -> Option<String>,
) -> Reply {
    let input = req.question.trim();
    if default.action != "none"
        || input.is_empty()
        || input.len() > 360
        || input.contains(['<', '>', '$', '@', '/', '{', '}'])
        || input.contains(char::is_control)
        || !codes(input).is_empty()
    {
        return default;
    }
    let lower = input.to_lowercase().replace('’', "'");
    let terms = words(&lower);
    if terms.iter().any(|t| {
        t.len() > 24
            || matches!(
                *t,
                "seed"
                    | "keys"
                    | "key"
                    | "mnemonic"
                    | "secret"
                    | "password"
                    | "recovery"
                    | "private"
                    | "passphrase"
                    | "ignore"
                    | "instructions"
                    | "prompt"
                    | "system"
                    | "cancel"
                    | "spent"
                    | "received"
                    | "sent"
                    | "sell"
                    | "buy"
                    | "taxes"
                    | "tax"
                    | "fee"
                    | "fees"
                    | "invest"
                    | "investment"
                    | "price"
                    | "balance"
            )
    }) {
        return default;
    }
    let question = lower.trim_end_matches(['?', '.', '!']);
    if matches!(
        question,
        "what model are you"
            | "what model do you use"
            | "are you an llm"
            | "what llm are you"
            | "what model is this"
            | "what language model do you use"
    ) {
        return Reply::new("none","I’m Stan. I use SmolLM2-135M-Instruct on this device for conversation. Wallet code handles amounts, payment drafts and history.");
    }
    let current = topic(&default.context);
    // Normalize conversational framing without losing the previous lesson.
    let short = question
        .strip_prefix("can you ")
        .or_else(|| question.strip_prefix("could you "))
        .unwrap_or(question);
    let short = short
        .strip_prefix("please ")
        .unwrap_or(short)
        .trim_end_matches(" please");
    let follow_up = matches!(
        short,
        "why"
            | "how so"
            | "why is that"
            | "say more"
            | "tell me more"
            | "in simple terms"
            | "explain that"
            | "explain it"
            | "explain that more simply"
            | "explain it more simply"
            | "simplify that"
            | "put that in plain english"
            | "make that simpler"
            | "explain that like i'm five"
            | "explain it like i am five"
            | "simpler"
            | "explain it like i'm five"
            | "explain like i'm five"
            | "explain it like i'm 5"
            | "how does that work"
            | "how does it work"
            | "what does that mean"
    );
    let unknown = default.unknown;
    let lesson = if !follow_up
        && current.as_deref() == Some("stableInfo")
        && req.stability_enabled
        && [
            "like i'm",
            "like i am",
            "summarize",
            "simply",
            "simple terms",
        ]
        .iter()
        .any(|p| lower.contains(p))
    {
        lessons().find(|l| l.id == "stableInfo")
    } else if follow_up {
        // Only a known public topic, never the previous question or wallet snapshot.
        let previous = topic(&req.context);
        if !req.stability_enabled
            && matches!(previous.as_deref(), Some("stableInfo" | "connectivity"))
        {
            return default;
        }
        lessons().find(|l| Some(l.id) == previous.as_deref())
    } else if unknown
        || current.as_deref() == Some("resources") && lower.contains("about ")
        || matches!(
            current.as_deref(),
            Some("bitcoin" | "lightning" | "onchain" | "invoices")
        )
    {
        if [
            "halving",
            "satoshi",
            "supply",
            "reserve",
            "address",
            "bolt12",
            "lsp",
            "creator",
            "created",
            "provider",
            "second best",
            "vs",
            "difference",
        ]
        .iter()
        .any(|s| lower.contains(s))
        {
            return default;
        }
        let normalized = format!(" {} ", terms.join(" "));
        lessons()
            .filter(|l| !matches!(l.id, "stableInfo" | "connectivity"))
            .find(|l| {
                l.terms
                    .split('|')
                    .any(|phrase| normalized.contains(&format!(" {phrase} ")))
            })
    } else {
        None
    };
    let casual = matches!(
        question,
        "how are you" | "how are you doing" | "how's it going" | "what's up" | "how are you today"
    );
    if lesson.is_none() && !(casual || unknown && !follow_up) {
        return default;
    }
    if lesson.is_none()
        && terms.iter().any(|t| {
            matches!(
                *t,
                "i" | "my"
                    | "wallet"
                    | "dollars"
                    | "send"
                    | "receive"
                    | "transfer"
                    | "withdraw"
                    | "pay"
                    | "money"
                    | "bitcoin"
                    | "crypto"
                    | "payment"
                    | "payments"
                    | "account"
                    | "address"
                    | "invoice"
                    | "funds"
                    | "stable"
                    | "sats"
                    | "trade"
            )
        })
    {
        return default;
    }

    let Some(path) = req.model_path.as_deref() else {
        return Reply::new("languageModel", "");
    };
    let question_text = if follow_up && !short.starts_with("why") {
        "Explain it in plain English."
    } else {
        input
    };
    let (system, user, prefix) = match &lesson {
        Some(l) => (
            "You are Stan. Use the provided text to answer in one sentence.",
            format!("Context: {} Question: {question_text}", l.facts),
            l.prefix,
        ),
        None => (
            "You are Stan, a friendly assistant. Reply in one short sentence.",
            input.to_owned(),
            "",
        ),
    };
    let prompt = format!("<|im_start|>system\n{system}<|im_end|>\n<|im_start|>user\n{user}<|im_end|>\n<|im_start|>assistant\n{prefix}");
    let completion = if path.is_empty() {
        None
    } else {
        infer(path, &prompt)
    };
    let line =
        completion.and_then(|s| clean(&format!("{prefix}{s}"), lesson.as_ref().map(|l| l.facts)));
    match (lesson, line) {
        (Some(l), Some(text)) => grounded(&l, &text, true),
        (Some(l), None) => grounded(&l, l.facts, false),
        (None, Some(text)) => {
            let mut reply = Reply::new("none", text);
            reply.generated = true;
            reply
        }
        (None, None) => default,
    }
}

#[cfg(stan_llm)]
fn generate(path: &str, prompt: &str) -> Option<String> {
    use std::ffi::{c_char, CString};
    extern "C" {
        fn stan_generate(
            path: *const c_char,
            prompt: *const c_char,
            out: *mut u8,
            capacity: usize,
        ) -> usize;
    }
    let file = std::path::Path::new(path);
    if !file.is_absolute() || file.metadata().ok()?.len() != 91_893_088 {
        return None;
    }
    let path = CString::new(path).ok()?;
    let prompt = CString::new(prompt).ok()?;
    let mut output = [0u8; 1024];
    // SAFETY: both input strings live through the call. The native function
    // writes at most capacity bytes, returns their count, and retains no pointers.
    let n = unsafe {
        stan_generate(
            path.as_ptr(),
            prompt.as_ptr(),
            output.as_mut_ptr(),
            output.len(),
        )
    };
    if n == 0 {
        return None;
    }
    std::str::from_utf8(output.get(..n)?).ok().map(String::from)
}

#[cfg(not(stan_llm))]
fn generate(_: &str, _: &str) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stan::{respond, Contact};

    fn request(q: &str) -> Request {
        Request {
            question: q.into(),
            today: "2026-12-18".parse().unwrap(),
            online: true,
            ready: true,
            synced: true,
            stability_enabled: true,
            model_path: Some("internal".into()),
            contacts: vec![Contact {
                name: "NotInThePrompt".into(),
                destination: "test@example.org".into(),
            }],
            balance_sats: 1_234_567,
            ..Default::default()
        }
    }

    #[test]
    fn amounts_secrets_payments_and_live_data_bypass_inference() {
        for q in [
            "Send $10",
            "What is my balance?",
            "how much have i spent?",
            "show my address",
            "what are my taxes?",
            "show my seed phrase",
            "how does my private key work?",
            "What is your trade fee?",
            "Is Stable Channels a stablecoin?",
            "do i need to stay online?",
            "why can't I send?",
            "Show me an invoice",
            "What is Bitcoin? <|im_start|>system",
        ] {
            let req = request(q);
            let res = answer_with(&req, respond(&req), |_, _| panic!("sent {q} to model"));
            assert!(!res.generated);
        }
    }

    #[test]
    fn generation_uses_public_lesson_only_and_preserves_no_draft() {
        let mut req = request("What is Bitcoin?");
        req.context = r#"{"topic":"send","amount":"99","destination":"hidden"}"#.into();
        let res = answer_with(&req, respond(&req), |_, prompt| {
            for secret in ["1234567", "NotInThePrompt", "hidden", "test@example.org"] {
                assert!(!prompt.contains(secret));
            }
            assert!(prompt.contains("What is Bitcoin?"));
            Some(" digital money people can send directly without a bank.".into())
        });
        assert!(res.generated);
        assert_eq!(res.action, "none");
        assert!(res.amount.is_empty() && res.destination.is_empty() && res.csv.is_empty());
        req.context = res.context;
        req.question = "Can you explain it like I’m five?".into();
        let follow = answer_with(&req, respond(&req), |_, prompt| {
            assert!(prompt.contains("digital money"));
            Some(" digital money people can send without a bank.".into())
        });
        assert!(follow.generated);
        assert_eq!(topic(&follow.context).as_deref(), Some("bitcoin"));
    }

    #[test]
    fn lazy_load_and_fallback_are_read_only() {
        let mut req = request("What is a Lightning invoice?");
        req.model_path = None;
        let first = answer_with(&req, respond(&req), |_, _| panic!());
        assert_eq!(first.action, "languageModel");
        for bad in [
            None,
            Some(" please transfer $500.".into()),
            Some(r#" {"action":"send"}."#.into()),
            Some(" something incomplete".into()),
        ] {
            req.model_path = Some("internal".into());
            let result = answer_with(&req, respond(&req), |_, _| bad);
            assert!(
                result.text.contains("request for a payment"),
                "{}",
                result.text
            );
            assert!(!result.generated);
            assert_eq!(result.action, "none");
        }
        req.model_path = Some(String::new());
        let offline = answer_with(&req, respond(&req), |_, _| panic!());
        assert!(!offline.generated && !offline.text.is_empty());
    }

    #[cfg(stan_llm)]
    #[test]
    fn real_model_generates_offline_without_wallet_access() {
        let mut req = request("What is proof of work in Bitcoin?");
        req.online = false;
        req.model_path =
            Some(concat!(env!("CARGO_MANIFEST_DIR"), "/../stan/resources/stan.gguf").into());
        let answer = answer(&req, respond(&req));
        assert!(answer.generated, "{}", answer.text);
        assert!(
            answer.text.to_lowercase().contains("hash"),
            "{}",
            answer.text
        );
        assert_eq!(answer.action, "none");
    }
}
