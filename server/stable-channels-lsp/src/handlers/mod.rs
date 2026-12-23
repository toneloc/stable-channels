//! REST handler infrastructure: error mapping, response encoding.

pub mod audit_log;
pub mod channel_exists;
pub mod channel_ledger;
pub mod channels;
pub mod funding_outpoints;
pub mod graph;
pub mod ldk_log;
pub mod lightning;
pub mod onchain;
pub mod payments;
pub mod peers;
pub mod price;
pub mod proxy;
pub mod queued_splices;
pub mod register_email;
pub mod register_push;
pub mod revenue;
pub mod stable_channels;
pub mod tools;

use std::collections::VecDeque;
use std::str::FromStr;

use axum::body::Bytes;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};

use ldk_node::bitcoin::secp256k1::PublicKey;
use ldk_server_client::error::{LdkServerError, LdkServerErrorCode};
use ldk_server_client::ldk_server_grpc::error::{ErrorCode, ErrorResponse};
use prost::Message;

/// Wrap a successful protobuf response into an HTTP 200 with application/octet-stream.
pub fn ok_response<M: Message>(msg: M) -> Response {
    let bytes = msg.encode_to_vec();
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/octet-stream")],
        bytes,
    )
        .into_response()
}

/// Encode an ErrorResponse with the given code and message as the appropriate HTTP status.
pub fn error_response(code: ErrorCode, message: impl Into<String>) -> Response {
    let body = ErrorResponse {
        message: message.into(),
        error_code: code as i32,
    };
    let bytes = body.encode_to_vec();
    let status = match code {
        ErrorCode::UnknownError => StatusCode::INTERNAL_SERVER_ERROR,
        ErrorCode::InvalidRequestError => StatusCode::BAD_REQUEST,
        ErrorCode::AuthError => StatusCode::UNAUTHORIZED,
        ErrorCode::LightningError => StatusCode::INTERNAL_SERVER_ERROR,
        ErrorCode::InternalServerError => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (
        status,
        [(header::CONTENT_TYPE, "application/octet-stream")],
        bytes,
    )
        .into_response()
}

/// Map an LdkServerError (from the gRPC client) into our REST ErrorResponse.
pub fn map_grpc_error(e: LdkServerError) -> Response {
    let code = match e.error_code {
        LdkServerErrorCode::InvalidRequestError => ErrorCode::InvalidRequestError,
        LdkServerErrorCode::AuthError => ErrorCode::AuthError,
        // The daemon's macaroon lacks this RPC's permission; the REST enum has no separate code.
        LdkServerErrorCode::AuthorizationError => ErrorCode::AuthError,
        LdkServerErrorCode::LightningError => ErrorCode::LightningError,
        LdkServerErrorCode::InternalServerError => ErrorCode::InternalServerError,
        LdkServerErrorCode::InternalError => ErrorCode::UnknownError,
    };
    error_response(code, e.message)
}

/// Decode a prost-encoded request body, returning a 400 ErrorResponse on failure.
pub fn decode_body<M: Message + Default>(body: &Bytes) -> Result<M, Response> {
    M::decode(&body[..]).map_err(|e| {
        error_response(
            ErrorCode::InvalidRequestError,
            format!("Failed to decode request body: {}", e),
        )
    })
}

/// A zbase32 node signature is 104 characters; a much longer one is refused before any work.
pub const MAX_SIGNATURE_CHARS: usize = 150;

/// Whether `signature` is worth verifying: present and no longer than MAX_SIGNATURE_CHARS.
pub fn is_plausible_signature(signature: &str) -> bool {
    !signature.is_empty() && signature.len() <= MAX_SIGNATURE_CHARS
}

/// Returns whether the node_id is a valid 33-byte compressed pubkey hex string.
pub fn is_valid_node_id(node_id: &str) -> bool {
    node_id.len() == 66
        && node_id.chars().all(|c| c.is_ascii_hexdigit())
        && (node_id.starts_with("02") || node_id.starts_with("03"))
}

/// The node's public key, or None when node_id is not a valid compressed pubkey hex string.
pub fn parse_node_key(node_id: &str) -> Option<PublicKey> {
    is_valid_node_id(node_id)
        .then(|| PublicKey::from_str(node_id).ok())
        .flatten()
}

/// The most lines a log route returns in one answer; a request for more is served this many (the GUI's Lines box carries the same figure).
pub const MAX_LOG_LINES: usize = 10_000;

/// The newest `keep` lines pushed, in a ring that grows only as lines arrive.
pub(crate) struct LineTail {
    keep: usize,
    lines: VecDeque<String>,
    pushed: usize,
}

impl LineTail {
    pub(crate) fn new(keep: usize) -> Self {
        // Nothing is reserved for `keep`: it can come straight from a request.
        Self { keep, lines: VecDeque::new(), pushed: 0 }
    }

    /// Hold `line`, letting go of the oldest held line once `keep` are held.
    pub(crate) fn push(&mut self, line: &str) {
        self.pushed += 1;
        if self.keep == 0 {
            return;
        }
        if self.lines.len() == self.keep {
            self.lines.pop_front();
        }
        self.lines.push_back(line.to_owned());
    }

    /// How many pushed lines are no longer held.
    pub(crate) fn dropped(&self) -> usize {
        self.pushed - self.lines.len()
    }

    /// The held lines, oldest first, one per line.
    pub(crate) fn join(self) -> String {
        Vec::from(self.lines).join("\n")
    }
}

/// Run a log read on a blocking thread, so a slow disk never holds a runtime worker; a read that panics or is cancelled answers `failed`.
pub(crate) async fn read_log_off_runtime(route: &'static str, failed: &'static str, read: impl FnOnce() -> String + Send + 'static) -> String {
    match tokio::task::spawn_blocking(read).await {
        Ok(content) => content,
        Err(e) => {
            tracing::error!("[{}] log read task failed: {}", route, e);
            failed.to_owned()
        },
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const NODE: &str = "024d4b6cd1361032ca9bd2aeb9d900aa4d45d9ead80ac9423374c451a7254d0766";

    #[test]
    fn a_node_key_parses_only_from_a_valid_node_id() {
        assert_eq!(
            parse_node_key(NODE).map(|k| k.to_string()).as_deref(),
            Some(NODE)
        );
        assert!(parse_node_key(&format!("04{}", &NODE[2..])).is_none());
        assert!(parse_node_key(&NODE[..64]).is_none());
        assert!(
            parse_node_key(&format!("02{}", "0".repeat(64))).is_none(),
            "not a point on the curve"
        );
    }

    #[tokio::test]
    async fn a_missing_macaroon_permission_reaches_the_client_as_a_401_with_ldks_message() {
        let error = LdkServerError::new(LdkServerErrorCode::AuthorizationError, "macaroon requires permission: channels:read");

        let response = map_grpc_error(error);

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = ErrorResponse::decode(&bytes[..]).unwrap();
        assert_eq!(body.error_code, ErrorCode::AuthError as i32);
        assert_eq!(body.message, "macaroon requires permission: channels:read");
    }

    #[test]
    fn a_signature_is_plausible_when_present_and_not_too_long() {
        assert!(!is_plausible_signature(""));
        assert!(is_plausible_signature(&"s".repeat(MAX_SIGNATURE_CHARS)));
        assert!(!is_plausible_signature(
            &"s".repeat(MAX_SIGNATURE_CHARS + 1)
        ));
    }

    #[test]
    fn the_log_line_cap_is_ten_thousand_lines() {
        assert_eq!(MAX_LOG_LINES, 10_000);
    }

    #[test]
    fn a_line_tail_holds_only_the_newest_lines_however_many_arrive() {
        let mut tail = LineTail::new(3);
        for n in 1..=1_000 {
            tail.push(&format!("line{n}"));
            assert!(tail.lines.len() <= 3, "{} lines held after {n} arrived", tail.lines.len());
        }
        assert_eq!(tail.dropped(), 997);
        assert_eq!(tail.join(), "line998\nline999\nline1000");
    }

    #[test]
    fn a_line_tail_reserves_nothing_for_the_lines_it_may_keep() {
        for keep in [MAX_LOG_LINES, u32::MAX as usize, usize::MAX] {
            let mut tail = LineTail::new(keep);
            assert_eq!(tail.lines.capacity(), 0, "room for {keep} lines was reserved before any arrived");
            for line in ["first", "second", "third"] {
                tail.push(line);
            }
            assert!(tail.lines.capacity() < 64, "{} slots hold 3 lines", tail.lines.capacity());
            assert_eq!(tail.dropped(), 0);
            assert_eq!(tail.join(), "first\nsecond\nthird");
        }
    }

    #[test]
    fn a_line_tail_keeping_no_lines_only_counts_them() {
        let mut tail = LineTail::new(0);
        tail.push("first");
        tail.push("second");
        assert_eq!(tail.lines.len(), 0);
        assert_eq!(tail.dropped(), 2);
        assert_eq!(tail.join(), "");
    }

    #[tokio::test]
    async fn a_log_read_runs_on_another_thread_than_the_runtimes_worker() {
        let worker = std::thread::current().id();
        let read_on_the_worker = read_log_off_runtime("test-log", "failed", move || (std::thread::current().id() == worker).to_string()).await;
        assert_eq!(read_on_the_worker, "false");
    }

    #[tokio::test]
    async fn a_log_read_that_panics_is_answered_with_the_routes_failure_text() {
        let answer = read_log_off_runtime("test-log", "the read did not finish", || panic!("the reader broke")).await;
        assert_eq!(answer, "the read did not finish");
    }

    /// Answers `request` while its log is a FIFO with no data yet, then writes `lines`; panics if the read held this runtime's only worker.
    #[cfg(unix)]
    pub(crate) async fn answer_reading_a_fifo(fifo: &std::path::Path, lines: &'static str, request: impl std::future::Future<Output = Response> + Send + 'static) -> Response {
        use std::io::Write;
        assert!(std::process::Command::new("mkfifo").arg(fifo).status().unwrap().success());
        // Open for both ends, so neither the reader nor this writer waits in `open`; the reader waits for data.
        let mut pipe = std::fs::OpenOptions::new().read(true).write(true).open(fifo).unwrap();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let writer = std::thread::spawn(move || {
            // Without the release the runtime is stuck in the read; write anyway after 5 s so the test fails instead of hanging.
            let released_in_time = released.recv_timeout(std::time::Duration::from_secs(5)).is_ok();
            pipe.write_all(lines.as_bytes()).unwrap();
            released_in_time
        });
        let request = tokio::spawn(request);
        // The handler runs during this sleep and reaches its read; the release below needs the worker back.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let _ = release.send(());
        let response = request.await.unwrap();
        assert!(writer.join().unwrap(), "the read held the runtime's only worker until the writer stopped waiting");
        response
    }
}
