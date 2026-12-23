//! AuditLog handler. Returns the tail of the SC daemon's audit_log.txt.

use axum::body::Bytes;
use axum::extract::State;
use axum::response::Response;
use std::fs::File;
use std::io::{self, BufRead, BufReader, ErrorKind};
use std::path::Path;
use tracing::warn;

use sc_protos::stable::{LogRequest, LogResponse};

use crate::handlers::{decode_body, ok_response, read_log_off_runtime, LineTail, MAX_LOG_LINES};
use crate::state::AppState;

const DEFAULT_MAX_LINES: usize = 200;
const FULL_HISTORY_CAP: usize = 5000;

/// What a read that panicked or was cancelled answers, in the words the route uses for a file it cannot read.
const READ_DID_NOT_FINISH: &str = "Error reading the audit log: the read did not finish";

/// Keep lines matching `filter` (substring; all when empty); `full` returns the whole matching history oldest-first capped at FULL_HISTORY_CAP, else the last `max_lines`.
#[cfg(test)]
pub(crate) fn filter_tail(content: &str, filter: &str, max_lines: usize, full: bool) -> String {
    filter_tail_lines(content.as_bytes(), filter, max_lines, full).expect("reading a str cannot fail")
}

/// `filter_tail` over a reader, a line at a time: every line is searched, and only the lines the answer returns are held.
fn filter_tail_lines<R: BufRead>(mut reader: R, filter: &str, max_lines: usize, full: bool) -> io::Result<String> {
    let mut tail = LineTail::new(if full { FULL_HISTORY_CAP } else { max_lines });
    let mut line = String::new();
    while reader.read_line(&mut line)? != 0 {
        if line.ends_with('\n') {
            line.pop();
            if line.ends_with('\r') {
                line.pop();
            }
        }
        if filter.is_empty() || line.contains(filter) {
            tail.push(&line);
        }
        line.clear();
    }
    let older = tail.dropped();
    let body = tail.join();
    Ok(if full && older > 0 {
        format!("[… {} older matching line(s) truncated — narrow the filter to see them …]\n{}", older, body)
    } else {
        body
    })
}

/// Resolve the tail length: a request of 0 means the default, and one above MAX_LOG_LINES gets MAX_LOG_LINES.
fn effective_max_lines(requested: usize) -> usize {
    if requested == 0 {
        DEFAULT_MAX_LINES
    } else {
        requested.min(MAX_LOG_LINES)
    }
}

fn read_audit_log(path: &Path, filter: &str, max_lines: usize, full: bool) -> String {
    match File::open(path).and_then(|file| filter_tail_lines(BufReader::new(file), filter, max_lines, full)) {
        Ok(content) => content,
        // A fresh node has no audit file until its first auditable event. Treat
        // that as an empty log instead of presenting a filesystem error.
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => {
            // The file's path stays in the daemon's own log; the caller gets the reason alone.
            warn!("[audit-log] cannot read {}: {}", path.display(), e);
            format!("Error reading the audit log: {}", e)
        }
    }
}

pub async fn audit_log(State(state): State<AppState>, body: Bytes) -> Response {
    let req: LogRequest = match decode_body(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let max_lines = effective_max_lines(req.max_lines as usize);

    let path = state.data_dir.join("audit_log.txt");
    let content = read_log_off_runtime("audit-log", READ_DID_NOT_FINISH, move || read_audit_log(&path, &req.filter, max_lines, req.full)).await;

    ok_response(LogResponse { content })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::testing::{offline_state_before_logins, FakeLdk};
    use prost::Message;
    use std::io::Read;

    #[test]
    fn empty_filter_returns_tail() {
        let c = "a\nb\nc\nd";
        assert_eq!(filter_tail(c, "", 2, false), "c\nd");
        assert_eq!(filter_tail(c, "", 10, false), "a\nb\nc\nd");
    }

    #[test]
    fn filter_matches_whole_content_then_tails() {
        let c = "x1\ny\nx2\nz\nx3";
        assert_eq!(filter_tail(c, "x", 2, false), "x2\nx3"); // last 2 of the 3 matches, from across the file
        assert_eq!(filter_tail(c, "x", 10, false), "x1\nx2\nx3");
    }

    #[test]
    fn filter_no_match_is_empty() {
        assert_eq!(filter_tail("a\nb", "zzz", 5, false), "");
    }

    #[test]
    fn missing_audit_file_is_an_empty_fresh_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit_log.txt");
        assert_eq!(read_audit_log(&path, "", 200, false), "");
    }

    #[test]
    fn full_returns_all_matches_oldest_first_ignoring_max_lines() {
        let c = "x1\ny\nx2\nz\nx3";
        // full mode returns every match oldest-first regardless of the (tail) max_lines.
        assert_eq!(filter_tail(c, "x", 2, true), "x1\nx2\nx3");
        assert_eq!(filter_tail(c, "", 1, true), c);
    }

    #[test]
    fn full_caps_and_prepends_truncation_notice() {
        let content = (0..FULL_HISTORY_CAP + 3).map(|i| format!("m{i}")).collect::<Vec<_>>().join("\n");
        let out = filter_tail(&content, "m", 200, true);
        assert!(out.starts_with("[… 3 older matching line(s) truncated"));
        // keeps the most-recent CAP matches, newest line last.
        assert!(out.ends_with(&format!("m{}", FULL_HISTORY_CAP + 2)));
        assert!(!out.contains("\nm2\n")); // the 3 oldest are dropped
    }

    /// The route's reader before it streamed the file, word for word: what every answer is compared with.
    fn whole_file_filter_tail(content: &str, filter: &str, max_lines: usize, full: bool) -> String {
        let lines: Vec<&str> = if filter.is_empty() {
            content.lines().collect()
        } else {
            content.lines().filter(|l| l.contains(filter)).collect()
        };
        if full {
            let start = lines.len().saturating_sub(FULL_HISTORY_CAP);
            let body = lines[start..].join("\n");
            return if start > 0 {
                format!("[… {} older matching line(s) truncated — narrow the filter to see them …]\n{}", start, body)
            } else {
                body
            };
        }
        let start = lines.len().saturating_sub(max_lines);
        lines[start..].join("\n")
    }

    /// The route's file read before it streamed the file, word for word.
    fn whole_file_read_audit_log(path: &Path, filter: &str, max_lines: usize, full: bool) -> String {
        match std::fs::read_to_string(path) {
            Ok(content) => whole_file_filter_tail(&content, filter, max_lines, full),
            Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
            Err(e) => format!("Error reading {}: {}", path.display(), e),
        }
    }

    /// One audit line as the daemon writes them.
    fn audit_line(n: usize) -> String {
        let event = ["TRADE_APPLIED", "STABILITY_PAYMENT_SENT", "CHANNEL_EXISTS_CHECK", "PRICE_FEED_STALE"][n % 4];
        let (day, hour, minute, second) = (1 + n / 86_400 % 28, n / 3_600 % 24, n / 60 % 60, n % 60);
        format!(
            r#"{{"ts":"2026-12-{day:02}T{hour:02}:{minute:02}:{second:02}Z","event":"{event}","data":{{"seq":{n},"user_channel_id":"{}","note":"café — ⚠"}}}}"#,
            201_866_329_415_087_326_954_011_873_260_549_137_612_u128 + n as u128
        )
    }

    fn audit_lines(count: usize) -> String {
        (1..=count).map(audit_line).collect::<Vec<_>>().join("\n") + "\n"
    }

    fn request(max_lines: u32, filter: &str, full: bool) -> Bytes {
        Bytes::from(LogRequest { max_lines, filter: filter.to_owned(), full }.encode_to_vec())
    }

    async fn content(response: Response) -> String {
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        LogResponse::decode(&bytes[..]).unwrap().content
    }

    #[test]
    fn the_cap_is_above_the_default_and_the_full_history() {
        assert!(DEFAULT_MAX_LINES <= MAX_LOG_LINES && FULL_HISTORY_CAP <= MAX_LOG_LINES);
        assert_eq!(effective_max_lines(0), DEFAULT_MAX_LINES);
        assert_eq!(effective_max_lines(7), 7);
        assert_eq!(effective_max_lines(MAX_LOG_LINES), MAX_LOG_LINES);
        assert_eq!(effective_max_lines(MAX_LOG_LINES + 1), MAX_LOG_LINES);
        assert_eq!(effective_max_lines(u32::MAX as usize), MAX_LOG_LINES);
        assert_eq!(effective_max_lines(usize::MAX), MAX_LOG_LINES);
    }

    #[test]
    fn every_request_shape_is_answered_as_the_whole_file_reader_answered_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit_log.txt");
        let short = audit_lines(12);
        // Awkward files: none, blank lines, CRLF, a lone CR, no final newline, text that is not JSON.
        let awkward = [
            String::new(),
            "\n".to_owned(),
            "\n\n\n".to_owned(),
            short.clone(),
            short.trim_end().to_owned(),
            short.replace('\n', "\r\n"),
            format!("{short}\n\n"),
            format!("not json\n\n{short}a lone\rreturn\rhere"),
            "TRADE_APPLIED ends in a return\r".to_owned(),
        ];
        for content in &awkward {
            std::fs::write(&path, content).unwrap();
            for filter in ["", "TRADE_APPLIED", "\"seq\":7,", "⚠", "no such text", "\r", "\n"] {
                for max_lines in [0, 1, 2, 3, 50, DEFAULT_MAX_LINES, FULL_HISTORY_CAP, MAX_LOG_LINES] {
                    for full in [false, true] {
                        let case = format!("{content:?} filter {filter:?} max_lines {max_lines} full {full}");
                        assert_eq!(read_audit_log(&path, filter, max_lines, full), whole_file_read_audit_log(&path, filter, max_lines, full), "{case}");
                        assert_eq!(filter_tail(content, filter, max_lines, full), whole_file_filter_tail(content, filter, max_lines, full), "{case}");
                    }
                }
            }
        }
        // Long files: more lines than `full` returns, and more than the cap.
        for count in [FULL_HISTORY_CAP + 3, MAX_LOG_LINES + 50] {
            let content = audit_lines(count);
            std::fs::write(&path, &content).unwrap();
            for filter in ["", "STABILITY_PAYMENT_SENT"] {
                for max_lines in [1, DEFAULT_MAX_LINES, FULL_HISTORY_CAP, MAX_LOG_LINES] {
                    for full in [false, true] {
                        let case = format!("{count} lines filter {filter:?} max_lines {max_lines} full {full}");
                        assert!(read_audit_log(&path, filter, max_lines, full) == whole_file_read_audit_log(&path, filter, max_lines, full), "{case}");
                        assert!(filter_tail(&content, filter, max_lines, full) == whole_file_filter_tail(&content, filter, max_lines, full), "{case}");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn the_route_answers_the_requests_clients_send_today_as_it_did() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit_log.txt");
        std::fs::write(&path, audit_lines(FULL_HISTORY_CAP + 300)).unwrap();
        let state = offline_state_before_logins(dir.path(), &FakeLdk::new());
        // The GUI sends its Lines box (200 unless edited) with no filter and `full` off; the rest are other clients'.
        let requests = [
            (0, "", false),
            (200, "", false),
            (25, "", false),
            (1_000, "", false),
            (MAX_LOG_LINES as u32, "", false),
            (200, "PRICE_FEED_STALE", false),
            (0, "", true),
            (3, "TRADE_APPLIED", true),
        ];
        for (max_lines, filter, full) in requests {
            let answer = content(audit_log(State(state.clone()), request(max_lines, filter, full)).await).await;
            let asked = if max_lines == 0 { 200 } else { max_lines as usize };
            assert!(answer == whole_file_read_audit_log(&path, filter, asked, full), "max_lines {max_lines} filter {filter:?} full {full}");
            assert!(!answer.is_empty());
        }
    }

    #[tokio::test]
    async fn a_request_for_more_lines_than_the_cap_is_answered_with_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit_log.txt");
        let lines: Vec<String> = (1..=MAX_LOG_LINES + 50).map(audit_line).collect();
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        let state = offline_state_before_logins(dir.path(), &FakeLdk::new());
        for (max_lines, filter) in [(u32::MAX, ""), (MAX_LOG_LINES as u32 + 1, ""), (u32::MAX, "\"event\"")] {
            let answer = content(audit_log(State(state.clone()), request(max_lines, filter, false)).await).await;
            assert_eq!(answer.lines().count(), MAX_LOG_LINES, "max_lines {max_lines} filter {filter:?}");
            assert!(answer == lines[50..].join("\n"), "max_lines {max_lines} filter {filter:?} did not return the last {MAX_LOG_LINES} lines");
        }
    }

    #[test]
    fn a_filter_finds_a_match_far_above_the_lines_returned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit_log.txt");
        let closed = r#"{"ts":"2026-11-30T23:59:59Z","event":"CHANNEL_CLOSED","data":{"reason_kind":"COUNTERPARTY_FORCE_CLOSED"}}"#;
        std::fs::write(&path, format!("{closed}\n{}", audit_lines(3 * MAX_LOG_LINES))).unwrap();
        assert_eq!(read_audit_log(&path, "CHANNEL_CLOSED", DEFAULT_MAX_LINES, false), closed);
        assert_eq!(read_audit_log(&path, "CHANNEL_CLOSED", 1, true), closed);
    }

    /// Hands out `lines` audit lines one at a time, never holding more than one, and refuses to be read whole.
    struct OneLineAtATime {
        next: usize,
        lines: usize,
        line: Vec<u8>,
        taken: usize,
    }

    impl Read for OneLineAtATime {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let ready = self.fill_buf()?;
            let n = ready.len().min(out.len());
            out[..n].copy_from_slice(&ready[..n]);
            self.consume(n);
            Ok(n)
        }

        fn read_to_end(&mut self, _: &mut Vec<u8>) -> std::io::Result<usize> {
            panic!("the whole log was asked for at once")
        }

        fn read_to_string(&mut self, _: &mut String) -> std::io::Result<usize> {
            panic!("the whole log was asked for at once")
        }
    }

    impl BufRead for OneLineAtATime {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            if self.taken == self.line.len() && self.next <= self.lines {
                self.line = (audit_line(self.next) + "\n").into_bytes();
                self.taken = 0;
                self.next += 1;
            }
            Ok(&self.line[self.taken..])
        }

        fn consume(&mut self, n: usize) {
            self.taken += n;
        }
    }

    #[test]
    fn the_log_is_taken_a_line_at_a_time_and_never_whole() {
        // About 65 MB of lines that exist one at a time; the answer is built from what the ring kept.
        let lines = 400_000;
        let reader = OneLineAtATime { next: 1, lines, line: Vec::new(), taken: 0 };
        let newest = filter_tail_lines(reader, "", 3, false).unwrap();
        assert_eq!(newest, [audit_line(lines - 2), audit_line(lines - 1), audit_line(lines)].join("\n"));

        let reader = OneLineAtATime { next: 1, lines: FULL_HISTORY_CAP + 7, line: Vec::new(), taken: 0 };
        let full = filter_tail_lines(reader, "", 1, true).unwrap();
        assert!(full.starts_with("[… 7 older matching line(s) truncated — narrow the filter to see them …]\n"));
        assert_eq!(full.lines().count(), FULL_HISTORY_CAP + 1);
    }

    #[tokio::test]
    async fn a_log_that_cannot_be_read_is_reported_without_the_servers_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit_log.txt");
        let shown = path.display().to_string();
        let names_no_path = |answer: &str| !answer.contains(&shown) && !answer.contains(dir.path().to_str().unwrap()) && !answer.contains('/');

        // A log that is not UTF-8 was answered with this error before too, then with the path in it.
        std::fs::write(&path, [audit_line(1).as_bytes(), b"\ntorn \xe2\x82 line\n", audit_line(2).as_bytes(), b"\n"].concat()).unwrap();
        for (filter, full) in [("", false), ("TRADE_APPLIED", false), ("", true)] {
            let answer = read_audit_log(&path, filter, DEFAULT_MAX_LINES, full);
            assert_eq!(answer, "Error reading the audit log: stream did not contain valid UTF-8");
            assert_eq!(answer, whole_file_read_audit_log(&path, filter, DEFAULT_MAX_LINES, full).replace(&shown, "the audit log"));
        }

        // A directory opens and then refuses to be read.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let state = offline_state_before_logins(dir.path(), &FakeLdk::new());
        let from_the_route = content(audit_log(State(state), request(0, "", false)).await).await;
        // Captured only from here: the reads above already reached this log line, and tracing can drop a line that another thread reaches first during a capture.
        let (logs, _logging) = crate::tests::capture_logs();
        let answer = read_audit_log(&path, "", DEFAULT_MAX_LINES, false);
        assert_eq!(answer, from_the_route);
        assert!(answer.starts_with("Error reading the audit log: ") && names_no_path(&answer), "{answer}");
        assert_eq!(answer, whole_file_read_audit_log(&path, "", DEFAULT_MAX_LINES, false).replace(&shown, "the audit log"));
        let logged = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
        assert!(logged.contains(&shown), "the path stays in the daemon's log: {logged}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_log_is_read_off_the_runtimes_worker() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("audit_log.txt");
        let state = offline_state_before_logins(dir.path(), &FakeLdk::new());
        let lines: &'static str = "{\"event\":\"TRADE_APPLIED\"}\n{\"event\":\"PRICE_FEED_STALE\"}\n";
        let response = crate::handlers::tests::answer_reading_a_fifo(&fifo, lines, audit_log(State(state), request(200, "", false))).await;
        assert_eq!(content(response).await, lines.trim_end());
    }
}
