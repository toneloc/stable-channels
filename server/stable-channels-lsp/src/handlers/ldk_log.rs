//! LdkLog handler: returns the last N lines of LDK Server's log file, read from the end of the file.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use axum::body::Bytes;
use axum::extract::State;
use axum::response::Response;
use tracing::warn;

use sc_protos::stable::{LogRequest, LogResponse};

use crate::handlers::{decode_body, ok_response, read_log_off_runtime, LineTail, MAX_LOG_LINES};
use crate::state::AppState;

pub async fn ldk_log(State(state): State<AppState>, body: Bytes) -> Response {
    let req: LogRequest = match decode_body(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    let Some(path) = state.ldk_log_file.clone() else {
        return ok_response(LogResponse { content: String::new() });
    };

    let max_lines = effective_max_lines(req.max_lines as usize);
    // A read that does not finish answers as a file that cannot be opened does: an empty log.
    let content = read_log_off_runtime("ldk-log", "", move || read_tail_lines(&path, max_lines)).await;
    ok_response(LogResponse { content })
}

/// Default tail length when a client passes `max_lines == 0`.
const DEFAULT_LDK_LOG_LINES: usize = 200;

/// Only this much of the end of the file is read; lines that start before it are not returned.
const TAIL_WINDOW_BYTES: u64 = 8 * 1024 * 1024;

/// Resolve the effective tail length: a request of 0 means "use the default", and one above MAX_LOG_LINES gets MAX_LOG_LINES.
fn effective_max_lines(requested: usize) -> usize {
    if requested == 0 {
        DEFAULT_LDK_LOG_LINES
    } else {
        requested.min(MAX_LOG_LINES)
    }
}

/// Read the last `max_lines` lines from the last TAIL_WINDOW_BYTES of `path`. Returns empty string when it cannot be opened.
fn read_tail_lines(path: &Path, max_lines: usize) -> String {
    read_tail_window(path, max_lines, TAIL_WINDOW_BYTES)
}

/// Read the last `max_lines` of the lines that start inside the last `window` bytes of `path`.
fn read_tail_window(path: &Path, max_lines: usize, window: u64) -> String {
    if max_lines == 0 {
        return String::new();
    }
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) => {
            warn!("[ldk-log] cannot open {}: {}", path.display(), e);
            return String::new();
        }
    };
    let mut tail = LineTail::new(max_lines);
    // A read error ends the answer at the lines already read; it is logged, not returned.
    if let Err(e) = push_window_lines(file, window, &mut tail) {
        warn!("[ldk-log] stopped reading {}: {}", path.display(), e);
    }
    tail.join()
}

/// Push every line that starts inside the last `window` bytes of `file` into `tail`.
fn push_window_lines(file: File, window: u64, tail: &mut LineTail) -> io::Result<()> {
    let len = file.metadata()?.len();
    push_lines_up_to(file, len, window, tail)
}

/// Push the lines of `file` that start inside the last `window` of its first `len` bytes into `tail`.
fn push_lines_up_to(mut file: File, len: u64, window: u64, tail: &mut LineTail) -> io::Result<()> {
    let start = len.saturating_sub(window);
    let mut reader = if start > 0 {
        // Read from one byte before the window: when that byte ends a line, the line at the window's first byte is whole.
        file.seek(SeekFrom::Start(start - 1))?;
        let mut reader = BufReader::new(file.take(window + 1));
        // Skipped as bytes, not text: the seek can land inside a character.
        reader.skip_until(b'\n')?;
        reader
    } else {
        // Read to the measured length, so a log growing past the window meanwhile is not cut mid-line; a FIFO or device measures 0.
        BufReader::new(file.take(if len == 0 { window } else { len }))
    };
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? != 0 {
        if line.last() == Some(&b'\n') {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
        }
        // Bytes that are not UTF-8 are replaced, so such a line neither ends the answer nor hides the lines after it.
        tail.push(&String::from_utf8_lossy(&line));
        line.clear();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::testing::{offline_state_before_logins, FakeLdk};
    use prost::Message;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn max_lines_zero_defaults_to_200() {
        // A client request of 0 means use the default.
        assert_eq!(effective_max_lines(0), 200);
        assert_eq!(effective_max_lines(7), 7);
    }

    #[test]
    fn read_tail_lines_zero_is_pure_empty() {
        // The low-level reader treats 0 literally. The 0 -> default coercion is at the request boundary.
        let mut tmp = NamedTempFile::new().unwrap();
        writeln!(tmp, "line1").unwrap();
        assert_eq!(read_tail_lines(tmp.path(), 0), "");
    }

    #[test]
    fn fewer_lines_than_requested_returns_all() {
        let mut tmp = NamedTempFile::new().unwrap();
        writeln!(tmp, "line1").unwrap();
        writeln!(tmp, "line2").unwrap();
        let out = read_tail_lines(tmp.path(), 10);
        assert_eq!(out, "line1\nline2");
    }

    #[test]
    fn more_lines_than_requested_returns_tail() {
        let mut tmp = NamedTempFile::new().unwrap();
        for i in 1..=20 {
            writeln!(tmp, "line{}", i).unwrap();
        }
        let out = read_tail_lines(tmp.path(), 3);
        assert_eq!(out, "line18\nline19\nline20");
    }

    #[test]
    fn missing_file_returns_empty() {
        assert_eq!(read_tail_lines(Path::new("/nope/does/not/exist.log"), 5), "");
    }

    /// A daemon state whose `/LdkLog` reads `log`.
    fn state_reading(dir: &Path, log: &Path) -> AppState {
        let mut state = offline_state_before_logins(dir, &FakeLdk::new());
        state.ldk_log_file = Some(log.to_path_buf());
        state
    }

    fn request(max_lines: u32) -> Bytes {
        Bytes::from(LogRequest { max_lines, filter: String::new(), full: false }.encode_to_vec())
    }

    async fn content(response: Response) -> String {
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        LogResponse::decode(&bytes[..]).unwrap().content
    }

    /// One line as LDK Server writes them.
    fn ldk_line(n: usize) -> String {
        format!("2026-12-23 10:{:02}:{:02} INFO  [ldk_node::event:1247] forwarded payment {n}", n / 60 % 60, n % 60)
    }

    fn log_of(lines: &[String]) -> NamedTempFile {
        let mut tmp = NamedTempFile::new().unwrap();
        tmp.write_all((lines.join("\n") + "\n").as_bytes()).unwrap();
        tmp
    }

    #[test]
    fn a_request_above_the_cap_is_served_the_cap() {
        assert_eq!(effective_max_lines(MAX_LOG_LINES), MAX_LOG_LINES);
        assert_eq!(effective_max_lines(MAX_LOG_LINES + 1), MAX_LOG_LINES);
        assert_eq!(effective_max_lines(u32::MAX as usize), MAX_LOG_LINES);
        assert_eq!(effective_max_lines(usize::MAX), MAX_LOG_LINES);
    }

    #[tokio::test]
    async fn the_largest_request_is_answered_with_the_last_lines_up_to_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let lines: Vec<String> = (1..=MAX_LOG_LINES + 50).map(ldk_line).collect();
        let log = log_of(&lines);
        let state = state_reading(dir.path(), log.path());
        for max_lines in [u32::MAX, MAX_LOG_LINES as u32 + 1, MAX_LOG_LINES as u32] {
            let answer = content(ldk_log(State(state.clone()), request(max_lines)).await).await;
            assert_eq!(answer.lines().count(), MAX_LOG_LINES, "max_lines {max_lines}");
            assert!(answer == lines[50..].join("\n"), "max_lines {max_lines} did not return the last {MAX_LOG_LINES} lines");
        }
    }

    #[tokio::test]
    async fn a_request_for_no_lines_or_a_few_is_answered_as_before() {
        let dir = tempfile::tempdir().unwrap();
        let lines: Vec<String> = (1..=300).map(ldk_line).collect();
        let log = log_of(&lines);
        let state = state_reading(dir.path(), log.path());
        for (max_lines, returned) in [(0, 200), (200, 200), (7, 7), (300, 300), (5_000, 300)] {
            let answer = content(ldk_log(State(state.clone()), request(max_lines)).await).await;
            assert_eq!(answer, lines[300 - returned..].join("\n"), "max_lines {max_lines}");
        }
    }

    #[test]
    fn a_line_count_far_above_the_file_reserves_nothing_for_it() {
        // Room reserved for this many lines could not be allocated at all.
        let log = log_of(&[ldk_line(1), ldk_line(2), ldk_line(3)]);
        assert_eq!(read_tail_lines(log.path(), usize::MAX), [ldk_line(1), ldk_line(2), ldk_line(3)].join("\n"));
    }

    /// The lines of `content` that start inside its last `window` bytes, joined as the route joins them.
    fn whole_lines_inside(content: &[u8], window: usize) -> String {
        let start = content.len().saturating_sub(window);
        let (mut offset, mut kept) = (0, Vec::new());
        for line in content.split_inclusive(|byte| *byte == b'\n') {
            if offset >= start {
                kept.push(String::from_utf8(line.strip_suffix(b"\n").unwrap_or(line).to_vec()).unwrap());
            }
            offset += line.len();
        }
        kept.join("\n")
    }

    #[test]
    fn a_window_starting_anywhere_returns_only_the_whole_lines_inside_it() {
        // Every start is tried: on a line's first byte, mid-line, and inside the 2-, 3- and 4-byte characters.
        let content = "channel é opened\nfee of 21 € paid ⚡ to peer 🙂\n\npeer ñandú connected\nlast line, no newline".as_bytes();
        let mut tmp = NamedTempFile::new().unwrap();
        tmp.write_all(content).unwrap();
        for window in 0..=content.len() + 2 {
            let out = read_tail_window(tmp.path(), 100, window as u64);
            assert_eq!(out, whole_lines_inside(content, window), "a window of {window} bytes");
            assert!(!out.contains('\u{FFFD}'), "a window of {window} bytes returned part of a character");
        }
        assert_eq!(read_tail_window(tmp.path(), 2, 60), "peer ñandú connected\nlast line, no newline");
    }

    #[test]
    fn a_log_that_grows_past_the_window_during_a_read_is_not_cut_mid_line() {
        // Fifty 10-byte lines were measured; the file now holds a hundred, and the window ends inside line 51.
        let mut tmp = NamedTempFile::new().unwrap();
        for n in 0..100 {
            writeln!(tmp, "line-{n:04}").unwrap();
        }
        let mut tail = LineTail::new(1000);
        push_lines_up_to(File::open(tmp.path()).unwrap(), 500, 505, &mut tail).unwrap();
        let out = tail.join();
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines.iter().all(|line| line.len() == 9), "a line was cut short: {:?}", lines.last());
        assert_eq!((lines.len(), lines[49]), (50, "line-0049"));
    }

    #[test]
    fn lines_older_than_the_tail_window_are_not_returned() {
        // Lines of 1,024 bytes in a file one mebibyte longer than the window: its first 1,024 lines lie outside.
        let in_window = (TAIL_WINDOW_BYTES / 1024) as usize;
        let mut tmp = NamedTempFile::new().unwrap();
        let padding = "x".repeat(1014);
        for n in 0..in_window + 1024 {
            writeln!(tmp, "{n:08} {padding}").unwrap();
        }
        let out = read_tail_lines(tmp.path(), MAX_LOG_LINES);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), in_window);
        assert!(lines[0].starts_with("00001024 "), "the first line returned is {:?}", &lines[0][..9]);
        assert!(lines[in_window - 1].starts_with(&format!("{:08} ", in_window + 1023)));
        assert!(out.len() as u64 <= TAIL_WINDOW_BYTES);
    }

    #[test]
    fn a_line_that_is_not_utf8_keeps_its_place_and_the_lines_after_it_are_returned() {
        let mut tmp = NamedTempFile::new().unwrap();
        tmp.write_all(b"before\npeer alias \xff\xfe said hello\nafter\n").unwrap();
        assert_eq!(read_tail_lines(tmp.path(), 10), "before\npeer alias \u{FFFD}\u{FFFD} said hello\nafter");
        assert_eq!(read_tail_lines(tmp.path(), 1), "after");
    }

    #[test]
    fn an_empty_file_is_an_empty_log() {
        let tmp = NamedTempFile::new().unwrap();
        assert_eq!(read_tail_lines(tmp.path(), 10), "");
    }

    #[test]
    fn a_last_line_without_a_newline_is_returned_and_line_endings_are_dropped() {
        let mut tmp = NamedTempFile::new().unwrap();
        tmp.write_all(b"line1\r\nline2\nline3").unwrap();
        assert_eq!(read_tail_lines(tmp.path(), 10), "line1\nline2\nline3");
        assert_eq!(read_tail_lines(tmp.path(), 1), "line3");
    }

    #[tokio::test]
    async fn a_log_that_is_unset_missing_or_empty_is_answered_as_an_empty_log() {
        let dir = tempfile::tempdir().unwrap();
        let empty = NamedTempFile::new().unwrap();
        let mut unset = state_reading(dir.path(), empty.path());
        unset.ldk_log_file = None;
        let missing = dir.path().join("no-such.log");
        for state in [unset.clone(), state_reading(dir.path(), &missing), state_reading(dir.path(), empty.path())] {
            assert_eq!(content(ldk_log(State(state), request(u32::MAX)).await).await, "");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_log_is_read_off_the_runtimes_worker() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("ldk-server.log");
        let state = state_reading(dir.path(), &fifo);
        let response = crate::handlers::tests::answer_reading_a_fifo(&fifo, "line1\nline2\n", ldk_log(State(state), request(200))).await;
        assert_eq!(content(response).await, "line1\nline2");
    }
}
