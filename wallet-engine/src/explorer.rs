//! What the block explorers know about transactions. Several are asked, and only what all of them miss counts as missing.

use crate::node::Outpoint;
use ldk_node::bitcoin::Network;
use serde_json::Value;
use stable_channels::audit::audit_event;
use std::collections::{BTreeSet, HashMap};
use std::thread;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);

/// What the wallet wants to know from the chain, and what it wants sent there.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Questions {
    pub txs: BTreeSet<String>,
    pub spends: BTreeSet<Outpoint>,
    /// Transactions whose outputs are wanted.
    pub outputs: BTreeSet<String>,
    /// Signed transactions in hex.
    pub send: Vec<String>,
    /// A signed request to the LSP for the channels it had with this wallet.
    pub provider: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sight {
    Confirmed {
        height: u32,
    },
    Unconfirmed,
    /// Every explorer answered, and none knows it.
    Missing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Spend {
    Unspent,
    /// The height is there once the spending transaction is confirmed.
    Spent {
        by: String,
        height: Option<u32>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    /// In hex.
    pub script: String,
    pub sats: u64,
}

/// Where a channel with the LSP was funded. Older records lack the output's number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelHint {
    pub txid: String,
    pub vout: Option<u32>,
}

/// A question without an entry here was not answered.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Answers {
    /// In sat/vB, for a transaction that should confirm within two hours.
    pub fee_rate: Option<f64>,
    pub txs: HashMap<String, Sight>,
    pub spends: HashMap<Outpoint, Spend>,
    pub outputs: HashMap<String, Vec<Output>>,
    /// Those of `send` that at least one explorer took.
    pub accepted: BTreeSet<String>,
    pub channels: Option<Vec<ChannelHint>>,
}

pub trait Explorer: Send + Sync {
    /// Blocks until every explorer answered or gave up.
    fn ask(&self, questions: &Questions) -> Answers;
}

/// Esplora servers, such as blockstream.info and mempool.space.
pub struct WebExplorer {
    urls: Vec<String>,
    lsp_url: Option<String>,
    network: Network,
}

impl WebExplorer {
    pub fn new(urls: Vec<String>, lsp_url: Option<String>, network: Network) -> Self {
        Self {
            urls,
            lsp_url,
            network,
        }
    }

    /// None when the provider did not answer, which is not the same as no channels.
    fn channels(&self, request: &str) -> Option<Vec<ChannelHint>> {
        let url = format!("{}/api/funding-outpoints", self.lsp_url.as_ref()?);
        let agent = ureq::AgentBuilder::new().timeout(TIMEOUT).build();
        let answer = agent
            .post(&url)
            .set("Content-Type", "application/json")
            .send_string(request);
        let page: Value = match answer {
            Ok(response) => response.into_json().ok()?,
            Err(error) => {
                audit_event(
                    "PROVIDER_NOT_ASKED",
                    serde_json::json!({"error": error.to_string()}),
                );
                return None;
            }
        };
        let read = |channel: &Value| {
            Some(ChannelHint {
                txid: channel["funding_txid"].as_str()?.to_string(),
                vout: channel["funding_vout"].as_u64().map(|vout| vout as u32),
            })
        };
        page["funding_outpoints"]
            .as_array()?
            .iter()
            .map(read)
            .collect()
    }
}

impl Explorer for WebExplorer {
    fn ask(&self, questions: &Questions) -> Answers {
        // One thread for each, so a slow explorer does not hold up the other.
        let (all, channels) = thread::scope(|scope| {
            let request = questions.provider.as_ref();
            let provider = request.map(|request| scope.spawn(|| self.channels(request)));
            let asked: Vec<_> = self
                .urls
                .iter()
                .map(|url| scope.spawn(|| Site::new(url).ask(questions)))
                .collect();
            let all: Vec<Answers> = asked
                .into_iter()
                .map(|site| site.join().unwrap_or_default())
                .collect();
            (all, provider.and_then(|asked| asked.join().ok().flatten()))
        });
        let mut answers = merge(all);
        answers.channels = channels;
        // Nobody estimates fees for a private test chain.
        if self.network == Network::Regtest {
            answers.fee_rate = answers.fee_rate.or(Some(1.0));
        }
        answers
    }
}

fn merge(all: Vec<Answers>) -> Answers {
    let mut merged = Answers {
        fee_rate: all.iter().find_map(|site| site.fee_rate),
        ..Default::default()
    };
    let known = |sight: &Sight| match sight {
        Sight::Confirmed { .. } => 2,
        Sight::Unconfirmed => 1,
        Sight::Missing => 0,
    };
    let certain = |spend: &Spend| match spend {
        Spend::Spent {
            height: Some(_), ..
        } => 2,
        Spend::Spent { .. } => 1,
        Spend::Unspent => 0,
    };
    let sites = all.len();
    let mut missing: HashMap<String, usize> = HashMap::new();
    for site in all {
        for (txid, sight) in site.txs {
            if sight == Sight::Missing {
                *missing.entry(txid.clone()).or_default() += 1;
            }
            let best = merged.txs.entry(txid).or_insert(sight);
            if known(&sight) > known(best) {
                *best = sight;
            }
        }
        for (outpoint, spend) in site.spends {
            let best = merged
                .spends
                .entry(outpoint)
                .or_insert_with(|| spend.clone());
            if certain(&spend) > certain(best) {
                *best = spend;
            }
        }
        for (txid, outputs) in site.outputs {
            merged.outputs.entry(txid).or_insert(outputs);
        }
        merged.accepted.extend(site.accepted);
    }
    merged
        .txs
        .retain(|txid, sight| *sight != Sight::Missing || missing.get(txid) == Some(&sites));
    merged
}

enum Reply {
    Page(Value),
    NotFound,
}

struct Site<'a> {
    url: &'a str,
    agent: ureq::Agent,
}

impl<'a> Site<'a> {
    fn new(url: &'a str) -> Self {
        Self {
            url: url.trim_end_matches('/'),
            agent: ureq::AgentBuilder::new().timeout(TIMEOUT).build(),
        }
    }

    fn ask(&self, questions: &Questions) -> Answers {
        let mut answers = Answers {
            fee_rate: self.fee_rate(),
            ..Default::default()
        };
        // Sent first, so what comes next already sees it.
        for hex in &questions.send {
            if self.send(hex) {
                answers.accepted.insert(hex.clone());
            }
        }
        for txid in questions.txs.union(&questions.outputs) {
            let sight = match self.get(&format!("/tx/{txid}")) {
                Some(Reply::Page(page)) => {
                    if questions.outputs.contains(txid) {
                        if let Some(outputs) = outputs(&page) {
                            answers.outputs.insert(txid.clone(), outputs);
                        }
                    }
                    match (page["status"]["confirmed"].as_bool(), height(&page)) {
                        (Some(true), Some(height)) => Sight::Confirmed { height },
                        (Some(false), _) => Sight::Unconfirmed,
                        _ => continue,
                    }
                }
                Some(Reply::NotFound) => Sight::Missing,
                None => continue,
            };
            if questions.txs.contains(txid) {
                answers.txs.insert(txid.clone(), sight);
            }
        }
        for outpoint in &questions.spends {
            if let Some(spend) = self.spend(outpoint) {
                answers.spends.insert(outpoint.clone(), spend);
            }
        }
        answers
    }

    fn spend(&self, outpoint: &Outpoint) -> Option<Spend> {
        let path = format!("/tx/{}/outspend/{}", outpoint.txid, outpoint.vout);
        let Reply::Page(page) = self.get(&path)? else {
            return None;
        };
        if page["spent"].as_bool()? {
            return Some(Spend::Spent {
                by: page["txid"].as_str()?.to_string(),
                height: height(&page),
            });
        }
        // Explorers also say this about a transaction that they have never seen.
        match self.get(&format!("/tx/{}", outpoint.txid))? {
            Reply::Page(_) => Some(Spend::Unspent),
            Reply::NotFound => None,
        }
    }

    fn fee_rate(&self) -> Option<f64> {
        let Reply::Page(page) = self.get("/fee-estimates")? else {
            return None;
        };
        let rates = page.as_object()?.iter().filter_map(|(blocks, rate)| {
            Some((blocks.parse::<u32>().ok()?, rate.as_f64()?))
                .filter(|(blocks, rate)| (1..=12).contains(blocks) && *rate > 0.0)
        });
        let (_, rate) = rates.max_by_key(|(blocks, _)| *blocks)?;
        Some(rate.max(1.0))
    }

    fn get(&self, path: &str) -> Option<Reply> {
        match self.agent.get(&format!("{}{path}", self.url)).call() {
            Ok(response) => response.into_json().ok().map(Reply::Page),
            Err(ureq::Error::Status(404, _)) => Some(Reply::NotFound),
            Err(_) => None,
        }
    }

    fn send(&self, hex: &str) -> bool {
        let answer = self
            .agent
            .post(&format!("{}/tx", self.url))
            .send_string(hex);
        let result = match answer {
            Ok(_) => return true,
            Err(ureq::Error::Status(code, response)) => {
                let text = response.into_string().unwrap_or_default();
                format!("{code} {}", text.chars().take(200).collect::<String>())
            }
            Err(error) => error.to_string(),
        };
        audit_event(
            "TRANSACTION_NOT_TAKEN",
            serde_json::json!({"explorer": self.url, "error": result}),
        );
        false
    }
}

fn height(page: &Value) -> Option<u32> {
    let status = &page["status"];
    status["confirmed"]
        .as_bool()
        .filter(|confirmed| *confirmed)?;
    status["block_height"].as_u64()?.try_into().ok()
}

fn outputs(page: &Value) -> Option<Vec<Output>> {
    let read = |output: &Value| {
        Some(Output {
            script: output["scriptpubkey"].as_str()?.to_string(),
            sats: output["value"].as_u64()?,
        })
    };
    page["vout"].as_array()?.iter().map(read).collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    /// An explorer that knows only the given paths, and keeps what is posted to it.
    pub(crate) struct Server {
        pub url: String,
        pub posted: Arc<Mutex<Vec<String>>>,
    }

    impl Server {
        pub fn new(pages: &[(&str, &str)]) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let pages: HashMap<String, String> = pages
                .iter()
                .map(|(path, body)| (path.to_string(), body.to_string()))
                .collect();
            let posted = Arc::new(Mutex::new(Vec::new()));
            let kept = posted.clone();
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut first = String::new();
                    reader.read_line(&mut first).unwrap();
                    let mut length = 0;
                    loop {
                        let mut line = String::new();
                        reader.read_line(&mut line).unwrap();
                        let line = line.trim().to_lowercase();
                        if let Some(value) = line.strip_prefix("content-length:") {
                            length = value.trim().parse().unwrap();
                        }
                        if line.is_empty() {
                            break;
                        }
                    }
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    let mut words = first.split_whitespace();
                    let (method, path) = (words.next().unwrap(), words.next().unwrap());
                    if method == "POST" {
                        kept.lock().unwrap().push(String::from_utf8(body).unwrap());
                    }
                    let (status, answer) = match pages.get(path) {
                        Some(answer) => ("200 OK", answer.as_str()),
                        None => ("404 Not Found", "not found"),
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                        answer.len()
                    );
                }
            });
            Self { url, posted }
        }
    }

    const CONFIRMED: &str = r#"{"status":{"confirmed":true,"block_height":812},"vout":[{"scriptpubkey":"0020ab","value":5000},{"scriptpubkey":"0014cd","value":70}]}"#;
    const WAITING: &str = r#"{"status":{"confirmed":false},"vout":[]}"#;

    fn ask(sites: &[&Server], questions: Questions) -> Answers {
        let urls = sites.iter().map(|site| site.url.clone()).collect();
        WebExplorer::new(urls, None, Network::Bitcoin).ask(&questions)
    }

    fn tx(txid: &str) -> Questions {
        Questions {
            txs: [txid.to_string()].into(),
            ..Default::default()
        }
    }

    fn spend(txid: &str, vout: u32) -> (Outpoint, Questions) {
        let outpoint = Outpoint {
            txid: txid.to_string(),
            vout,
        };
        let questions = Questions {
            spends: [outpoint.clone()].into(),
            ..Default::default()
        };
        (outpoint, questions)
    }

    #[test]
    fn a_transaction_one_explorer_knows_is_not_missing() {
        let (behind, ahead) = (Server::new(&[]), Server::new(&[("/tx/a1", CONFIRMED)]));
        let waiting = Server::new(&[("/tx/a1", WAITING)]);
        let answers = ask(&[&behind, &waiting], tx("a1"));
        assert_eq!(answers.txs["a1"], Sight::Unconfirmed);
        let answers = ask(&[&waiting, &ahead, &behind], tx("a1"));
        assert_eq!(answers.txs["a1"], Sight::Confirmed { height: 812 });
    }

    #[test]
    fn missing_needs_every_explorer() {
        let (one, two) = (Server::new(&[]), Server::new(&[]));
        assert_eq!(ask(&[&one, &two], tx("a1")).txs["a1"], Sight::Missing);
        let down = "http://127.0.0.1:1".to_string();
        let answers =
            WebExplorer::new(vec![one.url.clone(), down], None, Network::Bitcoin).ask(&tx("a1"));
        assert!(answers.txs.is_empty(), "{answers:?}");
    }

    #[test]
    fn the_provider_names_its_channels_with_the_wallet() {
        let reply = r#"{"funding_outpoints":[{"channel":0,"funding_txid":"f1","funding_vout":2,"state":"open"},{"channel":0,"funding_txid":"f0","funding_vout":null,"state":"closed"}]}"#;
        let lsp = Server::new(&[("/api/funding-outpoints", reply)]);
        let hints = |url: &str, request: Option<&str>| {
            let questions = Questions {
                provider: request.map(str::to_string),
                ..Default::default()
            };
            let explorer = WebExplorer::new(vec![], Some(url.to_string()), Network::Bitcoin);
            explorer.ask(&questions).channels
        };
        let hint = |txid: &str, vout| ChannelHint {
            txid: txid.to_string(),
            vout,
        };
        let expected = vec![hint("f1", Some(2)), hint("f0", None)];
        assert_eq!(hints(&lsp.url, Some("signed")), Some(expected));
        assert_eq!(*lsp.posted.lock().unwrap(), ["signed"]);
        assert_eq!(hints(&lsp.url, None), None);
        let none = Server::new(&[("/api/funding-outpoints", r#"{"funding_outpoints":[]}"#)]);
        assert_eq!(hints(&none.url, Some("signed")), Some(vec![]));
        let odd = Server::new(&[("/api/funding-outpoints", r#"{"error":"busy"}"#)]);
        assert_eq!(hints(&odd.url, Some("signed")), None);
        assert_eq!(hints(&Server::new(&[]).url, Some("signed")), None);
    }

    #[test]
    fn an_explorer_that_is_down_is_no_answer() {
        let explorer = WebExplorer::new(
            vec!["http://127.0.0.1:1".to_string()],
            None,
            Network::Bitcoin,
        );
        let (_, mut questions) = spend("a1", 0);
        questions.txs.insert("a1".to_string());
        questions.outputs.insert("a1".to_string());
        questions.send.push("00".to_string());
        assert_eq!(explorer.ask(&questions), Answers::default());
        // A page that is not what it should be is none either.
        let broken = Server::new(&[("/tx/a1", "<html>"), ("/fee-estimates", "[]")]);
        assert_eq!(ask(&[&broken], tx("a1")), Answers::default());
    }

    #[test]
    fn a_spend_beats_an_older_unspent() {
        let (outpoint, questions) = spend("a1", 1);
        let path = "/tx/a1/outspend/1";
        let old = Server::new(&[(path, r#"{"spent":false}"#), ("/tx/a1", CONFIRMED)]);
        assert_eq!(
            ask(&[&old], questions.clone()).spends[&outpoint],
            Spend::Unspent
        );
        let seen = Server::new(&[(
            path,
            r#"{"spent":true,"txid":"b2","status":{"confirmed":false}}"#,
        )]);
        let spent = |height| Spend::Spent {
            by: "b2".to_string(),
            height,
        };
        let answers = ask(&[&old, &seen], questions.clone());
        assert_eq!(answers.spends[&outpoint], spent(None));
        let done = Server::new(&[(
            path,
            r#"{"spent":true,"txid":"b2","status":{"confirmed":true,"block_height":9}}"#,
        )]);
        let answers = ask(&[&seen, &done, &old], questions.clone());
        assert_eq!(answers.spends[&outpoint], spent(Some(9)));
        // An explorer that does not know the transaction cannot say that its output is unspent.
        let blind = Server::new(&[(path, r#"{"spent":false}"#)]);
        assert!(ask(&[&blind], questions).spends.is_empty());
    }

    #[test]
    fn the_fee_rate_is_the_slowest_within_twelve_blocks() {
        let rate = |estimates| {
            let site = Server::new(&[("/fee-estimates", estimates)]);
            ask(&[&site], Questions::default()).fee_rate
        };
        assert_eq!(rate(r#"{"1":20,"6":9,"12":4.5,"144":1}"#), Some(4.5));
        assert_eq!(rate(r#"{"12":0.2}"#), Some(1.0));
        assert_eq!(rate(r#"{"144":3}"#), None);
        let (empty, good) = (
            Server::new(&[]),
            Server::new(&[("/fee-estimates", r#"{"6":7}"#)]),
        );
        assert_eq!(
            ask(&[&empty, &good], Questions::default()).fee_rate,
            Some(7.0)
        );
    }

    #[test]
    fn a_transaction_goes_to_every_explorer() {
        let (refuses, takes) = (Server::new(&[]), Server::new(&[("/tx", "a1")]));
        let questions = Questions {
            send: vec!["0200".to_string()],
            ..Default::default()
        };
        let answers = ask(&[&refuses, &takes], questions.clone());
        assert_eq!(answers.accepted, ["0200".to_string()].into());
        assert_eq!(*refuses.posted.lock().unwrap(), vec!["0200"]);
        assert_eq!(*takes.posted.lock().unwrap(), vec!["0200"]);
        assert!(ask(&[&refuses], questions).accepted.is_empty());
    }

    #[test]
    fn outputs_are_read_as_script_and_sats() {
        let site = Server::new(&[("/tx/a1", CONFIRMED)]);
        let questions = Questions {
            outputs: ["a1".to_string(), "ff".to_string()].into(),
            ..Default::default()
        };
        let answers = ask(&[&site], questions);
        let output = |script: &str, sats| Output {
            script: script.to_string(),
            sats,
        };
        assert_eq!(
            answers.outputs["a1"],
            vec![output("0020ab", 5000), output("0014cd", 70)]
        );
        assert_eq!(answers.outputs.len(), 1);
    }
}
