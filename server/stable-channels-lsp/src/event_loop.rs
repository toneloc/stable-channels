//! Long-running SubscribeEvents loop: connects to LDK Server's event stream, reconnects with exponential backoff, and dispatches each EventEnvelope to its handler.

use std::sync::{Arc, atomic::{AtomicBool, AtomicUsize, Ordering}};
use std::time::Duration;

use tracing::{info, warn};

use ldk_server_client::ldk_server_grpc::events::event_envelope::Event as EventVariant;
use ldk_server_client::ldk_server_grpc::events::{ChannelState, EventEnvelope};

use crate::event_inbox::{payload_size, Entry, Inbox, Row};
use crate::stable_manager::{LdkServerCalls, StableChannelManager};
use crate::state::AppState;

pub(crate) type EventItem = Result<EventEnvelope, ldk_server_client::error::LdkServerError>;

#[async_trait::async_trait]
pub(crate) trait EventSource: Send + 'static {
    async fn next_event(&mut self) -> Option<EventItem>;
}

#[async_trait::async_trait]
impl EventSource for ldk_server_client::client::EventStream {
    async fn next_event(&mut self) -> Option<EventItem> {
        self.next_message().await
    }
}

/// The reader with the production limits over an in-memory inbox, for tests; dropping the JoinSet stops it.
#[cfg(test)]
pub(crate) fn buffer_events(source: impl EventSource) -> (tokio::task::JoinSet<()>, EventBuffer) {
    let (reader, events, _) = buffer_events_with_health(source, Arc::new(Inbox::in_memory()), LIMITS);
    (reader, events)
}

/// A reader counting what its inbox already holds, for tests.
#[cfg(test)]
fn buffer_events_with_health(
    source: impl EventSource,
    inbox: Arc<Inbox>,
    limits: Limits,
) -> (tokio::task::JoinSet<()>, EventBuffer, Arc<AtomicBool>) {
    let saved = count_saved(&inbox);
    start_reader(source, inbox, saved, limits)
}

/// The events and payload bytes already saved; a failed read counts nothing, so the inbox limit counts only new ones.
fn count_saved(inbox: &Inbox) -> (usize, usize) {
    inbox.held().unwrap_or_else(|error| {
        warn!("[event_loop] couldn't count the saved events, so the inbox limit counts only new ones: {}", error);
        (0, 0)
    })
}

/// Most events, and encoded bytes, kept for handling, saved or not; the reader can't wait instead, since LDK Server drops events for a reader that falls behind.
const INBOX_LIMIT: BufferLimit = BufferLimit { events: 1_000_000, bytes: 1024 * 1024 * 1024 };
/// Most events, and encoded bytes, waiting in memory to be saved, so a failing disk can't fill memory instead.
const HANDOFF_LIMIT: BufferLimit = BufferLimit { events: 100_000, bytes: 64 * 1024 * 1024 };
/// Most entries saved in one transaction.
const SAVE_BATCH: usize = 1_000;

#[derive(Debug, Clone, Copy)]
struct Limits {
    inbox: BufferLimit,
    handoff: BufferLimit,
}

const LIMITS: Limits = Limits { inbox: INBOX_LIMIT, handoff: HANDOFF_LIMIT };

impl Limits {
    fn half(self) -> Self {
        Self { inbox: self.inbox.half(), handoff: self.handoff.half() }
    }
}

#[derive(Debug, Clone, Copy)]
struct BufferLimit {
    events: usize,
    bytes: usize,
}

impl BufferLimit {
    fn half(self) -> Self {
        Self { events: self.events / 2, bytes: self.bytes / 2 }
    }
}

/// Events and their encoded bytes held against a limit.
#[derive(Default)]
struct Count {
    events: AtomicUsize,
    bytes: AtomicUsize,
}

impl Count {
    fn add(&self, events: usize, bytes: usize) {
        self.events.fetch_add(events, Ordering::SeqCst);
        self.bytes.fetch_add(bytes, Ordering::SeqCst);
    }

    fn sub(&self, events: usize, bytes: usize) {
        let _ = self.events.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |held| Some(held.saturating_sub(events)));
        let _ = self.bytes.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |held| Some(held.saturating_sub(bytes)));
    }

    /// An empty count takes any one event, so an oversized event can't stop the stream for good.
    fn has_room(&self, bytes: usize, limit: BufferLimit) -> bool {
        let events = self.events.load(Ordering::SeqCst);
        events == 0 || (events < limit.events && self.bytes.load(Ordering::SeqCst).saturating_add(bytes) <= limit.bytes)
    }
}

/// What the reader and dispatch share.
#[derive(Default)]
struct Shared {
    /// Events saved or waiting to be saved, against the inbox limit.
    held: Count,
    /// Events waiting in memory to be saved, against the hand-off limit.
    handoff: Count,
    /// Entries read and not saved yet, plus a hole being dropped; the checkpoint can't pass them.
    unsaved: AtomicUsize,
    /// Wakes a reader holding a hole when dispatch frees room, so the hole is saved even if no event follows it.
    freed: tokio::sync::Notify,
    /// Wakes dispatch when rows are saved or the reader ends.
    saved: tokio::sync::Notify,
    /// The reader has ended, after saving everything it read.
    finished: AtomicBool,
    /// The subscription delivered at least one event.
    read_an_event: AtomicBool,
}

impl Shared {
    fn has_room(&self, bytes: usize, limits: Limits) -> bool {
        self.held.has_room(bytes, limits.inbox) && self.handoff.has_room(bytes, limits.handoff)
    }
}

/// Saved events waiting to be handled, read oldest first.
pub(crate) struct EventBuffer {
    inbox: Arc<Inbox>,
    shared: Arc<Shared>,
    /// After a failed read, the next wait and when the next read may run; kept here because `serve` drops a waiting `recv` at each heartbeat.
    read_retry: Duration,
    read_again_at: Option<tokio::time::Instant>,
    /// A read waiting for the inbox, kept here so a `recv` dropped at a heartbeat picks it up instead of starting another.
    reading: Option<tokio::task::JoinHandle<rusqlite::Result<Option<Row>>>>,
}

/// Run an inbox call on the blocking pool, so a save holding the inbox doesn't hold up a runtime worker and the subscription reader with it.
async fn off_worker<T: Send + 'static>(inbox: &Arc<Inbox>, call: impl FnOnce(&Inbox) -> T + Send + 'static) -> T {
    let inbox = Arc::clone(inbox);
    joined(tokio::task::spawn_blocking(move || call(&inbox))).await
}

/// An inbox call's result from the blocking pool; a panic in it is raised here, as if it had run inline, and one dropped by a runtime shutting down never returns.
async fn joined<T>(task: impl std::future::Future<Output = Result<T, tokio::task::JoinError>>) -> T {
    match task.await {
        Ok(value) => value,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(_) => std::future::pending().await,
    }
}

impl EventBuffer {
    /// The oldest saved row, left in place until `finish`; None once the reader has ended, even with rows left, so a reconnect doesn't wait for them.
    pub(crate) async fn recv(&mut self) -> Option<Row> {
        loop {
            if self.shared.finished.load(Ordering::SeqCst) {
                return None;
            }
            if let Some(at) = self.read_again_at {
                tokio::time::sleep_until(at).await;
            }
            let inbox = &self.inbox;
            let reading = self.reading.get_or_insert_with(|| {
                let inbox = Arc::clone(inbox);
                tokio::task::spawn_blocking(move || inbox.oldest())
            });
            let read = joined(reading).await;
            self.reading = None;
            match read {
                Ok(row) => {
                    self.read_retry = Duration::from_secs(1);
                    self.read_again_at = None;
                    match row {
                        Some(row) => return Some(row),
                        None => self.shared.saved.notified().await,
                    }
                },
                Err(error) => {
                    let wait = self.read_retry;
                    self.read_retry = std::cmp::min(wait * 2, MAX_RETRY_WAIT);
                    self.read_again_at = Some(tokio::time::Instant::now() + wait);
                    inbox_unavailable("read", &error, wait);
                },
            }
        }
    }

    /// Delete a handled row, trying until it is gone, since a row left behind would be handled again.
    pub(crate) async fn finish(&self, id: i64) {
        let mut backoff = Duration::from_secs(1);
        loop {
            match off_worker(&self.inbox, move |inbox| inbox.finish(id)).await {
                Ok((events, bytes)) => {
                    self.shared.held.sub(events, bytes);
                    self.shared.freed.notify_one();
                    return;
                },
                Err(error) => inbox_write_failed("finish_event", Some(id), &error),
            }
            tokio::time::sleep(backoff).await;
            backoff = std::cmp::min(backoff * 2, MAX_RETRY_WAIT);
        }
    }

    /// No row saved or waiting to be saved, and no hole being dropped; a failed read counts as not empty.
    pub(crate) async fn is_empty(&self) -> bool {
        // Rows are counted as saved only once committed, so reading the count first can't miss one.
        self.shared.unsaved.load(Ordering::SeqCst) == 0 && off_worker(&self.inbox, |inbox| inbox.is_empty()).await.unwrap_or(false)
    }

    pub(crate) fn inbox(&self) -> &Arc<Inbox> {
        &self.inbox
    }

    fn read_an_event(&self) -> bool {
        self.shared.read_an_event.load(Ordering::SeqCst)
    }

    /// Events held, saved or waiting to be saved.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.shared.held.events.load(Ordering::SeqCst)
    }

    /// A second handle on the same rows, for a test to watch while serve holds this one.
    #[cfg(test)]
    pub(crate) fn watcher(&self) -> EventBuffer {
        EventBuffer { inbox: Arc::clone(&self.inbox), shared: Arc::clone(&self.shared), read_retry: Duration::from_secs(1), read_again_at: None, reading: None }
    }

    #[cfg(test)]
    pub(crate) async fn take(&mut self) -> Option<Entry> {
        let row = self.recv().await?;
        self.finish(row.id).await;
        Some(row.entry)
    }
}

/// Logged at each try; recorded once a day per kind, since the writes are retried as long as they fail.
fn inbox_write_failed(op: &str, row_id: Option<i64>, error: &rusqlite::Error) {
    warn!("[event_loop] {} failed: {}", op, error);
    stable_channels::audit::audit_event(
        "DB_WRITE_FAILED",
        serde_json::json!({ "op": op, "row_id": row_id, "error": error.to_string(), "scope": "event_inbox", "dedup_key": format!("lsp:event-inbox-write-failed:{op}:{}", utc_day()) }),
    );
}

/// Drop events rather than hold more; the hole's reconcile settles payment outcomes and channels, but trades and forward deductions among them are not replayed.
fn buffer_full(shared: &Shared, limits: Limits) {
    warn!("[event_loop] event inbox full; dropping events until fewer than half are held");
    stable_channels::audit::audit_event(
        "EVENT_BUFFER_FULL",
        serde_json::json!({
            "events": shared.held.events.load(Ordering::SeqCst),
            "bytes": shared.held.bytes.load(Ordering::SeqCst),
            "max_events": limits.inbox.events,
            "max_bytes": limits.inbox.bytes,
            "unsaved_events": shared.handoff.events.load(Ordering::SeqCst),
            "unsaved_bytes": shared.handoff.bytes.load(Ordering::SeqCst),
            "max_unsaved_events": limits.handoff.events,
            "max_unsaved_bytes": limits.handoff.bytes,
        }),
    );
}

type SaveResult = Result<(Vec<(Entry, i64)>, rusqlite::Result<()>), tokio::task::JoinError>;

/// Saves what the reader hands it in batches, off the runtime, keeping a batch that fails.
struct Saver {
    inbox: Arc<Inbox>,
    shared: Arc<Shared>,
    waiting: std::collections::VecDeque<(Entry, i64)>,
    saving: Option<tokio::task::JoinHandle<(Vec<(Entry, i64)>, rusqlite::Result<()>)>>,
    retry_at: Option<tokio::time::Instant>,
    backoff: Duration,
}

impl Saver {
    /// Queue an entry whose place in `unsaved` is already taken.
    fn queue(&mut self, entry: Entry) {
        if matches!(entry, Entry::Event(_)) {
            let bytes = payload_size(&entry);
            self.shared.held.add(1, bytes);
            self.shared.handoff.add(1, bytes);
        }
        self.waiting.push_back((entry, now_millis() as i64));
    }

    fn pending(&self) -> bool {
        self.saving.is_some() || !self.waiting.is_empty()
    }

    /// Checked on every turn, since the retry timer's branch isn't reached while reads keep coming.
    fn retry_if_due(&mut self) {
        if self.retry_at.is_some_and(|at| at <= tokio::time::Instant::now()) {
            self.retry_at = None;
        }
    }

    fn start(&mut self) {
        if self.saving.is_some() || self.retry_at.is_some() || self.waiting.is_empty() {
            return;
        }
        let batch: Vec<_> = self.waiting.drain(..self.waiting.len().min(SAVE_BATCH)).collect();
        let (inbox, shared) = (Arc::clone(&self.inbox), Arc::clone(&self.shared));
        self.saving = Some(tokio::task::spawn_blocking(move || {
            let result = inbox.save_and_then(&batch, || {
                let events: Vec<usize> = batch.iter().filter(|(entry, _)| matches!(entry, Entry::Event(_))).map(|(entry, _)| payload_size(entry)).collect();
                shared.handoff.sub(events.len(), events.iter().sum());
                shared.unsaved.fetch_sub(batch.len(), Ordering::SeqCst);
            });
            (batch, result)
        }));
    }

    fn done(&mut self, joined: SaveResult) {
        self.saving = None;
        match joined {
            Ok((_, Ok(()))) => {
                self.backoff = Duration::from_secs(1);
                self.shared.saved.notify_one();
            },
            Ok((batch, Err(error))) => {
                inbox_write_failed("save_events", None, &error);
                for entry in batch.into_iter().rev() {
                    self.waiting.push_front(entry);
                }
                self.retry_at = Some(tokio::time::Instant::now() + self.backoff);
                self.backoff = std::cmp::min(self.backoff * 2, MAX_RETRY_WAIT);
            },
            // Only a panic gets here; its entries stay counted as unsaved, so no checkpoint passes them.
            Err(error) => warn!("[event_loop] saving events stopped: {}", error),
        }
    }
}

async fn save_finished(saving: &mut Option<tokio::task::JoinHandle<(Vec<(Entry, i64)>, rusqlite::Result<()>)>>) -> SaveResult {
    match saving {
        Some(handle) => handle.await,
        None => std::future::pending().await,
    }
}

async fn retry_due(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Save a hole's marker in the place it has held since its first drop.
fn queue_hole(saver: &mut Saver, dropped: &mut u64) {
    stable_channels::audit::audit_event("EVENT_BUFFER_RESUMED", serde_json::json!({ "dropped": *dropped }));
    saver.queue(Entry::Dropped(*dropped));
    *dropped = 0;
}

struct ReaderActivity(Arc<AtomicBool>);

impl Drop for ReaderActivity {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Marks the reader ended however its task stops, so dispatch stops waiting for it.
struct ReaderFinished(Arc<Shared>);

impl Drop for ReaderFinished {
    fn drop(&mut self) {
        self.0.finished.store(true, Ordering::SeqCst);
        self.0.saved.notify_one();
    }
}

/// Start reading a subscription into the inbox; `saved` is what the inbox already holds, counted before subscribing so reading starts at once.
fn start_reader(
    mut source: impl EventSource,
    inbox: Arc<Inbox>,
    saved: (usize, usize),
    limits: Limits,
) -> (tokio::task::JoinSet<()>, EventBuffer, Arc<AtomicBool>) {
    let shared = Arc::new(Shared::default());
    shared.held.add(saved.0, saved.1);
    let active = Arc::new(AtomicBool::new(false));
    let activity = ReaderActivity(Arc::clone(&active));
    let finished = ReaderFinished(Arc::clone(&shared));
    let mut saver = Saver {
        inbox: Arc::clone(&inbox),
        shared: Arc::clone(&shared),
        waiting: Default::default(),
        saving: None,
        retry_at: None,
        backoff: Duration::from_secs(1),
    };
    // The subscription's start goes ahead of its first event, so its reconcile runs there.
    shared.unsaved.fetch_add(1, Ordering::SeqCst);
    saver.queue(Entry::Connected);
    let mut reader = tokio::task::JoinSet::new();
    reader.spawn(async move {
        let _finished = finished;
        let activity = activity;
        activity.0.store(true, Ordering::Release);
        let shared = Arc::clone(&saver.shared);
        let mut dropped: u64 = 0;
        loop {
            // The same read stays pending across wake-ups, so nothing is cancelled.
            let mut next = source.next_event();
            let item = loop {
                saver.retry_if_due();
                saver.start();
                tokio::select! {
                    biased;
                    joined = save_finished(&mut saver.saving) => {
                        saver.done(joined);
                        if dropped > 0 && shared.has_room(0, limits.half()) {
                            queue_hole(&mut saver, &mut dropped);
                        }
                    },
                    item = &mut next => break item,
                    () = retry_due(saver.retry_at) => saver.retry_at = None,
                    _ = shared.freed.notified(), if dropped > 0 => {
                        if shared.has_room(0, limits.half()) {
                            queue_hole(&mut saver, &mut dropped);
                        }
                    },
                }
            };
            let envelope = match item {
                Some(Ok(envelope)) => {
                    shared.read_an_event.store(true, Ordering::SeqCst);
                    envelope
                },
                Some(Err(error)) => {
                    warn!("[event_loop] event stream failed: {}", error);
                    break;
                },
                None => break,
            };
            // Take the event's place before deciding, so no checkpoint passes it while it is decided or dropped.
            shared.unsaved.fetch_add(1, Ordering::SeqCst);
            let bytes = prost::Message::encoded_len(&envelope);
            // Once full, take events again only when fewer than half are held, so each hole costs one reconcile per half an inbox handled.
            let room = if dropped == 0 { limits } else { limits.half() };
            if shared.has_room(bytes, room) {
                if dropped > 0 {
                    queue_hole(&mut saver, &mut dropped);
                }
                saver.queue(Entry::Event(envelope));
                continue;
            }
            if dropped == 0 {
                // The first dropped event's place is kept for the hole's marker.
                buffer_full(&shared, limits);
            } else {
                shared.unsaved.fetch_sub(1, Ordering::SeqCst);
            }
            dropped += 1;
        }
        // A hole still being dropped keeps its place and is left to the reconnect's gap reconcile.
        activity.0.store(false, Ordering::Release);
        while saver.pending() {
            saver.retry_if_due();
            saver.start();
            tokio::select! {
                joined = save_finished(&mut saver.saving) => saver.done(joined),
                () = retry_due(saver.retry_at) => saver.retry_at = None,
            }
        }
    });
    (reader, EventBuffer { inbox, shared, read_retry: Duration::from_secs(1), read_again_at: None, reading: None }, active)
}

fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

/// No per-event heartbeat writes. A delayed handler skips missed ticks rather than generating a
/// burst of checkpoint writes, and the timer shares a fair select with live event dispatch.
const STREAM_HEALTH_INTERVAL: Duration = Duration::from_secs(30);

struct StreamHealth {
    gap: Option<(i64, String)>,
    reconciled: Option<serde_json::Value>,
}

impl StreamHealth {
    fn new(gap: (i64, String)) -> Self {
        Self { gap: Some(gap), reconciled: None }
    }

    fn reconciliation_finished(
        &mut self,
        counts: &crate::backfill::ReconstructedCounts,
        result: serde_json::Value,
        result_recorded: bool,
    ) {
        self.reconciled = (reconciliation_allows_health(counts) && result_recorded).then_some(result);
    }

    fn checkpoint(
        &mut self,
        db: &stable_channels::db::Database,
        sampled_at_ms: i64,
        reader_active: bool,
        queue_empty: bool,
    ) -> rusqlite::Result<bool> {
        let Some(reconciliation) = &self.reconciled else { return Ok(false) };
        // A successful subscribe is not recovery. Buffered/failed terminal events must be handled
        // before the checkpoint can pass them; a reader that ended during backfill is not healthy.
        if !reader_active || !queue_empty {
            return Ok(false);
        }
        if let Some((_, id)) = &self.gap {
            if !db.close_event_stream_gap(id, sampled_at_ms, reconciliation)? {
                return Err(rusqlite::Error::InvalidParameterName("stream gap changed before closure".into()));
            }
            self.gap = None;
            Ok(true)
        } else {
            if !db.checkpoint_event_stream_health(sampled_at_ms)? {
                return Err(rusqlite::Error::InvalidParameterName("stream health blocked by unresolved gap".into()));
            }
            Ok(true)
        }
    }
}

fn reconciliation_allows_health(counts: &crate::backfill::ReconstructedCounts) -> bool {
    counts.failed_scopes == 0 && counts.incomplete_scopes == 0 && counts.settlement_outcomes_safe
}

fn health_interval(period: Duration) -> tokio::time::Interval {
    let mut timer = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    timer
}

fn checkpoint_failed(op: &str, error: &rusqlite::Error) {
    warn!("[event_loop] {} failed; retaining conservative stream coverage: {}", op, error);
    stable_channels::audit::audit_event(
        "DB_WRITE_FAILED",
        serde_json::json!({"op": op, "error": error.to_string(), "scope": "event_stream_checkpoint"}),
    );
}

async fn begin_gap_with_retry(db: &stable_channels::db::Database) -> (i64, String) {
    let mut backoff = Duration::from_secs(1);
    loop {
        match db.begin_event_stream_gap(now_millis() as i64) {
            Ok(gap) => return gap,
            Err(error) => checkpoint_failed("begin_event_stream_gap", &error),
        }
        tokio::time::sleep(backoff).await;
        backoff = std::cmp::min(backoff * 2, Duration::from_secs(60));
    }
}

async fn checkpoint_if_ready(
    health: &mut StreamHealth,
    db: &stable_channels::db::Database,
    active: &AtomicBool,
    events: &EventBuffer,
) {
    // Sample BEFORE checking liveness/drainage, so racing new arrivals are after this boundary.
    let now_ms = now_millis() as i64;
    let reader_active = active.load(Ordering::Acquire);
    let queue_empty = events.is_empty().await;
    if let Err(error) = health.checkpoint(db, now_ms, reader_active, queue_empty) {
        checkpoint_failed("checkpoint_event_stream_health", &error);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DispatchOutcome {
    Continue,
    /// The inbox couldn't record that the handler is starting: run nothing and try again after a pause.
    NotMarked,
    /// A write for this event failed: reconcile from LDK Server's records before the next event, keeping the stream.
    Reconcile,
    /// LDK Server didn't answer a read this event needs: handle it again after a pause, keeping the stream.
    Retry,
    /// A booking this event makes couldn't be read or written, and nothing of it was kept: handle it again after a pause before any later event, never giving up, so the books take every movement in order.
    Hold,
}

/// Build the audit `data` for a claimable (unclaimed inbound) payment; no user_channel_id exists yet.
fn claimable_audit_data(
    payment_id: Option<&str>,
    amount_msat: Option<u64>,
    has_custom_records: bool,
) -> serde_json::Value {
    let mut data = serde_json::json!({ "has_custom_records": has_custom_records });
    if let Some(pid) = payment_id {
        data["payment_id"] = serde_json::json!(pid);
    }
    if let Some(amt) = amount_msat {
        data["amount_msat"] = serde_json::json!(amt);
    }
    data
}

/// Decode LDK's PaymentFailureReason for the audit row; unknown values keep their raw number.
fn payment_failure_reason_name(reason: Option<i32>) -> Option<String> {
    use ldk_server_client::ldk_server_grpc::events::PaymentFailureReason;
    reason.map(|value| {
        PaymentFailureReason::from_i32(value)
            .map(|r| crate::channel_close::short(r.as_str_name(), "PAYMENT_FAILURE_REASON_"))
            .unwrap_or_else(|| format!("UNKNOWN({})", value))
    })
}

/// LDK Server rev this daemon's ldk-server-client is pinned to; a test keeps it equal to Cargo.toml.
const PINNED_LDK_SERVER_REV: &str = "d7e7a2e7";

/// Whether LDK Server's reported build (`<version> (<git commit>)`) is the pinned rev; None when it reports no build.
fn ldk_server_matches_pin(ldk_server_version: Option<&str>) -> Option<bool> {
    ldk_server_version
        .filter(|version| !version.is_empty())
        .map(|version| version.contains(PINNED_LDK_SERVER_REV))
}

/// Audit data for a (re)connected event stream, naming the LDK Server build and whether it matches the pin.
fn connected_audit_data(correlation_id: Option<&str>, ldk_server_version: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "correlation_id": correlation_id,
        "ldk_server_version": ldk_server_version.filter(|version| !version.is_empty()),
        "expected_ldk_server_rev": PINNED_LDK_SERVER_REV,
        "ldk_server_matches_pin": ldk_server_matches_pin(ldk_server_version),
    })
}

pub fn spawn(state: AppState) {
    tokio::spawn(async move { run(state).await });
}

/// Open the inbox and report the rows a stop interrupted, before anything is handled.
async fn start_inbox(dir: &std::path::Path) -> Arc<Inbox> {
    let inbox = open_inbox_with_retry(dir).await;
    report_interrupted(&inbox).await;
    Arc::new(inbox)
}

/// Opens in a row that find the file damaged before it is set aside: one bad read is tried again, a file that stays bad is not waited on.
const SET_ASIDE_AFTER: u32 = 3;

/// Open the inbox, retrying a failure that may pass; a file that stays damaged is set aside and a new one started, since nothing would ever be handled otherwise.
async fn open_inbox_with_retry(dir: &std::path::Path) -> Inbox {
    let mut backoff = Duration::from_secs(1);
    let mut damaged = 0;
    loop {
        match Inbox::open(dir) {
            Ok(inbox) => return inbox,
            Err(error) => {
                inbox_unavailable("open", &error, backoff);
                damaged = if crate::event_inbox::is_unreadable(&error) { damaged + 1 } else { 0 };
                if damaged >= SET_ASIDE_AFTER {
                    set_inbox_aside(dir, &error);
                    damaged = 0;
                }
            },
        }
        tokio::time::sleep(backoff).await;
        backoff = std::cmp::min(backoff * 2, MAX_RETRY_WAIT);
    }
}

/// Its rows are not handled; the reconcile after the next subscription covers payments and forwards from the last checkpoint, which never passes a row still saved.
fn set_inbox_aside(dir: &std::path::Path, error: &rusqlite::Error) {
    match crate::event_inbox::set_aside(dir, now_millis()) {
        Ok(moved) => {
            warn!("[event_loop] the event inbox can't be read ({}); moved it to {} and starting a new one", error, moved.display());
            stable_channels::audit::audit_event(
                "EVENT_INBOX_SET_ASIDE",
                serde_json::json!({ "error": error.to_string(), "moved_to": moved.display().to_string() }),
            );
        },
        Err(move_error) => {
            warn!("[event_loop] couldn't move the unreadable event inbox aside: {}", move_error);
            stable_channels::audit::audit_event(
                "EVENT_INBOX_UNAVAILABLE",
                serde_json::json!({ "op": "set_aside", "error": move_error.to_string(), "dedup_key": format!("lsp:event-inbox-unavailable:set_aside:{}", utc_day()) }),
            );
        },
    }
}

/// Event handling waits on the inbox, so a failure is recorded, not just logged: once a day per kind, while the log keeps each try.
fn inbox_unavailable(op: &str, error: &rusqlite::Error, retry: Duration) {
    warn!("[event_loop] couldn't {} the event inbox: {}; trying again in {:?}", op, error, retry);
    stable_channels::audit::audit_event(
        "EVENT_INBOX_UNAVAILABLE",
        serde_json::json!({ "op": op, "error": error.to_string(), "retry_ms": retry.as_millis(), "dedup_key": format!("lsp:event-inbox-unavailable:{op}:{}", utc_day()) }),
    );
}

/// Days since the epoch, so an alarm that repeats while a failure lasts is recorded once a day.
fn utc_day() -> u128 {
    now_millis() / 86_400_000
}

/// A row still marked started was being handled when the daemon stopped. Each is recorded before it changes, so a stop in between records it again instead of losing it. A correlated trade request is then handled again; anything else may be partly applied, so it is dropped.
async fn report_interrupted(inbox: &Inbox) {
    let mut backoff = Duration::from_secs(1);
    let rows = loop {
        match inbox.interrupted() {
            Ok(rows) => break rows,
            Err(error) => inbox_unavailable("read", &error, backoff),
        }
        tokio::time::sleep(backoff).await;
        backoff = std::cmp::min(backoff * 2, MAX_RETRY_WAIT);
    };
    for row in &rows {
        let requeued_before = handled_again(row) && requeued_before(inbox, row.id).await;
        let again = handled_again(row) && !requeued_before;
        record_interrupted(row, again, requeued_before).await;
        if again {
            until_done("requeue_interrupted_event", row.id, || inbox.requeue(row.id)).await;
        } else if matches!(row.entry, Entry::Event(_)) {
            // An event that is not handled again is reconciled in its place, as a dropped one is, so what it would have booked comes before the events after it.
            until_done("drop_interrupted_event", row.id, || inbox.turn_into_gap(row.id)).await;
        } else {
            until_done("drop_interrupted_event", row.id, || inbox.finish(row.id)).await;
        }
    }
}

/// A row interrupted again after it was queued again is dropped, so a handler that stops the daemon can't do so at every start.
async fn requeued_before(inbox: &Inbox, id: i64) -> bool {
    let mut backoff = Duration::from_secs(1);
    loop {
        match inbox.requeued_before(id) {
            Ok(requeued) => return requeued,
            Err(error) => inbox_unavailable("read", &error, backoff),
        }
        tokio::time::sleep(backoff).await;
        backoff = std::cmp::min(backoff * 2, MAX_RETRY_WAIT);
    }
}

/// Before its decision, a correlated trade request's handler writes only audit rows, the idempotent settlement marker and a waiting cut that a second run finds already made, and it looks for a saved decision first, so handling it again decides it once and answers the wallet, which otherwise waits for an answer forever.
fn handled_again(row: &Row) -> bool {
    match &row.entry {
        Entry::Event(EventEnvelope { event: Some(EventVariant::PaymentReceived(received)) }) => {
            crate::stable_manager::carries_correlated_trade_request(&received.custom_records)
        },
        _ => false,
    }
}

/// Try an inbox write until it takes effect, backing off; nothing is handled before it does.
async fn until_done<T>(op: &str, row_id: i64, mut write: impl FnMut() -> rusqlite::Result<T>) {
    let mut backoff = Duration::from_secs(1);
    while let Err(error) = write() {
        inbox_write_failed(op, Some(row_id), &error);
        tokio::time::sleep(backoff).await;
        backoff = std::cmp::min(backoff * 2, MAX_RETRY_WAIT);
    }
}

/// Save the ledger record of a row whose handler started, trying until it is written; keyed by the row, so recording it again after a stop adds nothing.
async fn record_interrupted(row: &Row, handled_again: bool, requeued_before: bool) {
    let (event, payment_id) = match &row.entry {
        Entry::Event(envelope) => (event_name(envelope), payment_of(envelope)),
        Entry::Connected => ("connected", None),
        Entry::Dropped(_) => ("dropped", None),
        Entry::Unreadable => ("unreadable", None),
    };
    if handled_again {
        warn!("[event_loop] saved event {} ({}) was being handled when it stopped; handling it again", row.id, event);
    } else {
        warn!("[event_loop] saved event {} ({}) was being handled when it stopped; not handling it again", row.id, event);
    }
    let record = serde_json::json!({
        "row_id": row.id,
        "event": event,
        "payment_id": payment_id,
        "received_ms": row.received_ms,
        "handled_again": handled_again,
        "requeued_before": requeued_before,
        "dedup_key": format!("lsp:event-interrupted:{}:{}{}", row.id, row.received_ms, if requeued_before { ":again" } else { "" }),
    });
    until_recorded(row.id, || stable_channels::audit::record_event("EVENT_INTERRUPTED", record.clone())).await;
}

/// Try a ledger record about a saved row until it is written, before the row changes; its dedup key makes writing it again after a stop add nothing.
async fn until_recorded<T>(row_id: i64, mut record: impl FnMut() -> rusqlite::Result<T>) {
    let mut backoff = Duration::from_secs(1);
    while let Err(error) = record() {
        warn!("[event_loop] couldn't record saved event {}: {}; trying again in {:?}", row_id, error, backoff);
        tokio::time::sleep(backoff).await;
        backoff = std::cmp::min(backoff * 2, MAX_RETRY_WAIT);
    }
}

/// Longest the first rows wait at startup for a price, so a trade saved before a restart isn't rejected for want of one.
const STARTUP_PRICE_WAIT: Duration = Duration::from_secs(60);

/// Wait until `price` gives a price, up to `limit`; false when none came.
async fn wait_for_price(price: impl Fn() -> f64, limit: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if price() > 0.0 {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            warn!("[event_loop] no BTC price after {:?}; handling saved events without one", limit);
            return false;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// A subscription that ended at once without an event, as while LDK Server shuts down, waits like a failed subscribe before the next.
fn resubscribe_delay(read_an_event: bool, lived: Duration, backoff: &mut Duration) -> Option<Duration> {
    if read_an_event || lived >= STREAM_HEALTH_INTERVAL {
        *backoff = Duration::from_secs(1);
        return None;
    }
    let delay = *backoff;
    *backoff = std::cmp::min(*backoff * 2, MAX_RETRY_WAIT);
    Some(delay)
}

async fn run(state: AppState) {
    let mut backoff = Duration::from_secs(1);
    let inbox = start_inbox(&state.data_dir).await;
    state.stable_manager.lock().await.attach_event_inbox(inbox.clone());
    // Reload the durable boundary, including unresolved gaps surviving earlier processes. The
    // compatibility AppState timestamp is never used as a substitute for a failed database read.
    let mut health = StreamHealth::new(begin_gap_with_retry(state.db.as_ref()).await);
    let mut first = true;
    loop {
        // Nothing writes the inbox between subscriptions, so counting it first lets the reader start the moment the stream opens.
        let saved = count_saved(&inbox);
        let stream = match state.ldk_server.subscribe_events().await {
            // The backoff starts over only once a subscription delivers or lasts.
            Ok(s) => s,
            Err(e) => {
                let correlation_id = health.gap.as_ref().map(|gap| gap.1.as_str());
                stable_channels::audit::audit_event(
                    "EVENT_STREAM_CONNECT_FAILED",
                    serde_json::json!({
                        "correlation_id": correlation_id,
                        "error": e.to_string(),
                        "retry_delay_ms": backoff.as_millis(),
                    }),
                );
                warn!(
                    "[event_loop] subscribe_events failed: {}; retry in {:?}",
                    e, backoff
                );
                tokio::time::sleep(backoff).await;
                backoff = std::cmp::min(backoff * 2, Duration::from_secs(60));
                continue;
            },
        };
        let subscribed_at = tokio::time::Instant::now();
        let (_reader, mut events, active) = start_reader(stream, Arc::clone(&inbox), saved, LIMITS);
        info!("[event_loop] subscribed");
        let node_info = state
            .ldk_server
            .get_node_info(ldk_server_client::ldk_server_grpc::api::GetNodeInfoRequest {})
            .await;
        if let Ok(info) = &node_info {
            state.funding_outpoints.remember_lsp_node_id(&info.node_id);
        }
        let ldk_server_version = match node_info {
            Ok(info) if !info.version.is_empty() => {
                if ldk_server_matches_pin(Some(&info.version)) == Some(false) {
                    warn!("[event_loop] LDK Server reports {}, but this daemon is built for LDK Server {}; run them at the same rev", info.version, PINNED_LDK_SERVER_REV);
                }
                Some(info.version)
            },
            Ok(_) => {
                warn!("[event_loop] LDK Server reported no build version, so it is likely older than {} and its payment events may not decode", PINNED_LDK_SERVER_REV);
                None
            },
            Err(e) => {
                warn!("[event_loop] get_node_info failed: {}", e);
                None
            },
        };
        stable_channels::audit::audit_event(
            "EVENT_STREAM_CONNECTED",
            connected_audit_data(health.gap.as_ref().map(|gap| gap.1.as_str()), ldk_server_version.as_deref()),
        );
        if std::mem::take(&mut first) {
            // The price task starts with the daemon; the reader keeps saving meanwhile.
            wait_for_price(stable_channels::price_feeds::get_fresh_cached_price_no_fetch, STARTUP_PRICE_WAIT).await;
        }
        serve(&mut events, &active, &state.stable_manager, state.db.as_ref(), state.ldk_server.as_ref(), &mut health).await;
        warn!("[event_loop] stream ended; reconnecting");
        // Persist before announcing the transition or attempting another subscription. If this
        // write fails, the prior durable health still bounds a crash/restart conservatively.
        health = StreamHealth::new(begin_gap_with_retry(state.db.as_ref()).await);
        stable_channels::audit::audit_event(
            "EVENT_STREAM_DISCONNECTED",
            serde_json::json!({ "correlation_id": health.gap.as_ref().map(|gap| gap.1.as_str()) }),
        );
        if let Some(delay) = resubscribe_delay(events.read_an_event(), subscribed_at.elapsed(), &mut backoff) {
            warn!("[event_loop] the subscription ended at once without an event; subscribing again in {:?}", delay);
            tokio::time::sleep(delay).await;
        }
    }
}

/// Longest wait between reconciliation passes while terminal settlement outcomes can't be applied, and between tries of an event LDK Server didn't answer for or whose booking is held.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(60);

/// Handle saved rows oldest first, each deleted once handled, until the reader ends; rows left then wait for the next subscription.
async fn serve(
    events: &mut EventBuffer,
    active: &AtomicBool,
    manager: &tokio::sync::Mutex<StableChannelManager>,
    db: &stable_channels::db::Database,
    ldk: &dyn LdkServerCalls,
    health: &mut StreamHealth,
) {
    let mut heartbeat = health_interval(STREAM_HEALTH_INTERVAL);
    let mut connect_reconciled = false;
    loop {
        tokio::select! {
            row = events.recv() => {
                let Some(row) = row else {
                    // A subscription that ended before a connected row was reached still reconciles its gap now, as on main. One pass, so resubscribing isn't held up; the row stays saved, and the next subscription reconciles until safe. `run` replaces this health next.
                    if !connect_reconciled && health.gap.is_some() {
                        let mut ended = StreamHealth { gap: health.gap.clone(), reconciled: None };
                        reconcile(manager, db, ldk, &mut ended, "stream_connected").await;
                    }
                    return;
                };
                // Within one run only a delete that didn't take effect leaves a row marked, and its handler already ran.
                if row.started {
                    record_interrupted(&row, false, false).await;
                    events.finish(row.id).await;
                    continue;
                }
                let connected = row.entry == Entry::Connected;
                match row.entry {
                    Entry::Event(envelope) => handle(row.id, (row.received_ms > 0).then_some(row.received_ms), envelope, events.inbox(), manager, db, ldk, health).await,
                    Entry::Connected => {
                        // Rows saved before this subscription started are handled first, then its gap is reconciled; a start right behind it reconciles the same open gap later.
                        let id = row.id;
                        if !off_worker(events.inbox(), move |inbox| inbox.next_is_connected(id)).await.unwrap_or(false) {
                            reconcile_until_safe(manager, db, ldk, health, "stream_connected").await;
                            connect_reconciled = true;
                        }
                    },
                    Entry::Dropped(_) => reconcile_in_place(manager, db, ldk, health, "events_dropped").await,
                    Entry::Unreadable => {
                        warn!("[event_loop] saved event {} can't be read; skipping it", row.id);
                        let record = serde_json::json!({
                            "row_id": row.id,
                            "received_ms": row.received_ms,
                            "dedup_key": format!("lsp:event-unreadable:{}:{}", row.id, row.received_ms),
                        });
                        until_recorded(row.id, || stable_channels::audit::record_event("EVENT_UNREADABLE", record.clone())).await;
                        // Its event is lost as a hole's are, so reconcile as for a hole before any checkpoint can pass it.
                        reconcile_in_place(manager, db, ldk, health, "event_unreadable").await;
                    },
                }
                events.finish(row.id).await;
                if connected {
                    checkpoint_if_ready(health, db, active, events).await;
                }
            },
            _ = heartbeat.tick() => {
                checkpoint_if_ready(health, db, active, events).await;
            },
        }
    }
}

/// Longest an event waits for LDK Server: as long as a wallet waits for a trade's result.
const MAX_EVENT_RETRY: Duration = Duration::from_secs(stable_channels::constants::TRADE_RESULT_TIMEOUT_SECS);

/// Handle one saved event, received at `received_ms`, trying again while LDK Server doesn't answer for it; its row is marked started only while its handler can change something.
async fn handle(
    id: i64,
    received_ms: Option<i64>,
    envelope: EventEnvelope,
    inbox: &Arc<Inbox>,
    manager: &tokio::sync::Mutex<StableChannelManager>,
    db: &stable_channels::db::Database,
    ldk: &dyn LdkServerCalls,
    health: &mut StreamHealth,
) {
    let mut started = tokio::time::Instant::now();
    let mut retry = Duration::from_secs(1);
    let mut unmarked = Duration::from_secs(1);
    let mut held = Duration::from_secs(1);
    loop {
        let attempt = tokio::time::Instant::now();
        let (outcome, marking) = dispatch(envelope.clone(), received_ms, manager, db, ldk, || off_worker(inbox, move |inbox| inbox.set_started(id, true))).await;
        match outcome {
            DispatchOutcome::Continue => return,
            DispatchOutcome::NotMarked => {
                warn!("[event_loop] couldn't mark saved event {} started; trying again in {:?}", id, unmarked);
                tokio::time::sleep(unmarked).await;
                unmarked = std::cmp::min(unmarked * 2, MAX_RETRY_WAIT);
                // A try that couldn't be marked never reached LDK Server, so its time doesn't count toward giving up on it.
                started += attempt.elapsed();
            },
            DispatchOutcome::Reconcile => {
                reconcile_in_place(manager, db, ldk, health, "dispatch_write_failed").await;
                return;
            },
            DispatchOutcome::Hold => {
                // Nothing of it was kept, so a crash while it waits replays it.
                if let Err(error) = off_worker(inbox, move |inbox| inbox.set_started(id, false)).await {
                    inbox_write_failed("clear_event_started", Some(id), &error);
                }
                // One record a day while events wait behind it: their bookings, and the top-ups they would allow, wait too.
                stable_channels::audit::audit_event(
                    "EVENT_BOOKING_HELD",
                    serde_json::json!({
                        "event": event_name(&envelope),
                        "payment_id": payment_of(&envelope),
                        "row_id": id,
                        "dedup_key": format!("lsp:event-booking-held:{}", utc_day()),
                    }),
                );
                warn!("[event_loop] a booking for saved event {} couldn't be read or written; handling it again in {:?}", id, held);
                tokio::time::sleep(held).await;
                held = std::cmp::min(held * 2, MAX_RETRY_WAIT);
            },
            DispatchOutcome::Retry => {
                // Writes to the inbox, however slow, aren't waits for LDK Server, so they don't count toward giving up on it either.
                started += marking;
                if started.elapsed() >= MAX_EVENT_RETRY {
                    warn!("[event_loop] LDK Server didn't answer for an event within {:?}; moving on", MAX_EVENT_RETRY);
                    // A trade request given up on can never be decided, so its fee is refused for good.
                    if let Some(payment_id) = payment_of(&envelope) {
                        StableChannelManager::lock_for_event(manager, ldk).await.give_up_trade(payment_id);
                    }
                    stable_channels::audit::audit_event(
                        "EVENT_RETRY_ABANDONED",
                        serde_json::json!({ "payment_id": payment_of(&envelope), "waited_secs": started.elapsed().as_secs() }),
                    );
                    return;
                }
                let clearing = tokio::time::Instant::now();
                // Nothing of it was decided (a waiting cut it made is found made on a replay), so a crash while it waits replays it.
                if let Err(error) = off_worker(inbox, move |inbox| inbox.set_started(id, false)).await {
                    inbox_write_failed("clear_event_started", Some(id), &error);
                }
                started += clearing.elapsed();
                warn!("[event_loop] LDK Server didn't answer for an event; trying it again in {:?}", retry);
                tokio::time::sleep(retry).await;
                retry = std::cmp::min(retry * 2, MAX_RETRY_WAIT);
            },
        }
    }
}

/// The kind of event, for records about a saved row.
fn event_name(envelope: &EventEnvelope) -> &'static str {
    match envelope.event {
        Some(EventVariant::PaymentReceived(_)) => "payment_received",
        Some(EventVariant::PaymentForwarded(_)) => "payment_forwarded",
        Some(EventVariant::PaymentSuccessful(_)) => "payment_successful",
        Some(EventVariant::PaymentFailed(_)) => "payment_failed",
        Some(EventVariant::PaymentClaimable(_)) => "payment_claimable",
        Some(EventVariant::ChannelStateChanged(_)) => "channel_state_changed",
        Some(EventVariant::SpliceNegotiated(_)) => "splice_negotiated",
        Some(EventVariant::SpliceNegotiationFailed(_)) => "splice_negotiation_failed",
        None => "none",
    }
}

/// The payment an event reports; forwards and channel events have none.
fn payment_of(envelope: &EventEnvelope) -> Option<&str> {
    let payment = match envelope.event.as_ref()? {
        EventVariant::PaymentReceived(event) => event.payment.as_ref(),
        EventVariant::PaymentSuccessful(event) => event.payment.as_ref(),
        EventVariant::PaymentFailed(event) => event.payment.as_ref(),
        EventVariant::PaymentClaimable(event) => event.payment.as_ref(),
        _ => None,
    };
    payment.map(|payment| payment.payment_id.as_str())
}

/// Reopen the gap from the last checkpoint and reconcile it, keeping the stream; persisted first, so a crash during recovery still bounds the gap.
async fn reconcile_in_place(
    manager: &tokio::sync::Mutex<StableChannelManager>,
    db: &stable_channels::db::Database,
    ldk: &dyn LdkServerCalls,
    health: &mut StreamHealth,
    trigger: &str,
) {
    *health = StreamHealth::new(begin_gap_with_retry(db).await);
    reconcile_until_safe(manager, db, ldk, health, trigger).await;
}

/// One reconcile pass over a gap opened now, as a reconnect runs it.
#[cfg(test)]
pub(crate) async fn reconcile_after_reconnect(
    manager: &tokio::sync::Mutex<StableChannelManager>,
    db: &stable_channels::db::Database,
    ldk: &dyn LdkServerCalls,
) -> bool {
    let mut health = StreamHealth::new(begin_gap_with_retry(db).await);
    reconcile(manager, db, ldk, &mut health, "stream_connected").await
}

/// Reconcile until every terminal settlement outcome is applied, waiting up to a minute between passes; the subscription keeps reading meanwhile.
async fn reconcile_until_safe(
    manager: &tokio::sync::Mutex<StableChannelManager>,
    db: &stable_channels::db::Database,
    ldk: &dyn LdkServerCalls,
    health: &mut StreamHealth,
    trigger: &str,
) {
    let mut retry = Duration::from_secs(1);
    while !reconcile(manager, db, ldk, health, trigger).await {
        warn!(
            "[event_loop] terminal settlement reconciliation incomplete; retrying in {:?} before live dispatch",
            retry
        );
        tokio::time::sleep(retry).await;
        retry = std::cmp::min(retry * 2, MAX_RETRY_WAIT);
    }
}

/// One pass over LDK Server's records for the current gap; true when every terminal settlement outcome was applied.
async fn reconcile(
    manager: &tokio::sync::Mutex<StableChannelManager>,
    db: &stable_channels::db::Database,
    ldk: &dyn LdkServerCalls,
    health: &mut StreamHealth,
    trigger: &str,
) -> bool {
    stable_channels::audit::audit_event(
        "RECONCILIATION_STARTED",
        serde_json::json!({
            "correlation_id": health.gap.as_ref().map(|gap| gap.1.as_str()),
            "scopes": ["channels", "payments", "forwards", "peers", "sweeps"],
            "trigger": trigger,
        }),
    );
    // Finish failed accounting writes before hydration or backfill can change the same books; the stream keeps reading meanwhile.
    let mut mgr = StableChannelManager::lock_for_event_with_top_ups_resolved(manager, ldk).await;
    // The books need no price, so the list is reloaded whatever the price cache holds.
    let btc_price = stable_channels::price_feeds::get_fresh_cached_price_no_fetch();
    mgr.reconcile_from_grpc(ldk, btc_price).await;
    // A forward whose event the gap lost is booked from LDK's totals before the events after it are handled; until it is, they wait.
    let caught_up = mgr.catch_up_forwards_after_reconnect(ldk, btc_price).await;
    drop(mgr);
    let counts = crate::backfill::reconcile_event_history(ldk, db, health.gap.as_ref().map(|gap| gap.0)).await;
    let reconciliation_complete = reconciliation_allows_health(&counts);
    let reconciliation = serde_json::json!({
        "correlation_id": health.gap.as_ref().map(|gap| gap.1.as_str()),
        "gap_started_ms": health.gap.as_ref().map(|gap| gap.0),
        "counts": counts,
        "status": if !reconciliation_complete { "partial" }
            else if counts.lost_scopes > 0 { "completed_with_loss" } else { "completed" },
        "history_complete": reconciliation_complete && counts.lost_scopes == 0,
        "coverage": "current_gap_only",
    });
    // Only a committed ledger row counts; a JSONL mirror would make the guard pass vacuously.
    let result_recorded = match stable_channels::audit::record_event("RECONCILIATION_RESULT", reconciliation.clone()) {
        Ok(outcome) => outcome.event_id > 0,
        Err(error) => {
            checkpoint_failed("record_reconciliation_result", &error);
            false
        },
    };
    health.reconciliation_finished(&counts, reconciliation, result_recorded);
    counts.settlement_outcomes_safe && caught_up
}

/// Run one event's handler under the manager lock, recording that it started only once the lock is held; also returns how long that record took.
async fn dispatch<Marked>(
    envelope: EventEnvelope,
    received_ms: Option<i64>,
    manager: &tokio::sync::Mutex<StableChannelManager>,
    db: &stable_channels::db::Database,
    ldk: &dyn LdkServerCalls,
    mark_started: impl FnOnce() -> Marked,
) -> (DispatchOutcome, Duration)
where
    Marked: std::future::Future<Output = rusqlite::Result<()>>,
{
    // Waiting here applies nothing, so the row isn't marked yet and a crash meanwhile replays it.
    let mut mgr = StableChannelManager::lock_for_event_with_top_ups_resolved(manager, ldk).await;
    let marking = tokio::time::Instant::now();
    let marked = mark_started().await;
    let marking = marking.elapsed();
    // A handler run on an unmarked row would be replayed after a crash, and forwards deduct each time they're handled.
    if let Err(error) = marked {
        inbox_write_failed("mark_event_started", None, &error);
        drop(mgr);
        return (DispatchOutcome::NotMarked, marking);
    }
    // A lost place's window ends before the first event after the ones waiting then.
    mgr.close_order_windows();
    let btc_price = stable_channels::price_feeds::get_fresh_cached_price_no_fetch();
    let outcome = dispatch_event(envelope.event, &mut mgr, db, ldk, btc_price, received_ms).await;
    drop(mgr);
    if outcome == DispatchOutcome::Continue {
        // The last event may itself have queued a failed accounting correction. Finish that
        // existing retry barrier before idle health can pass it, even if no next event arrives.
        drop(StableChannelManager::lock_for_event(manager, ldk).await);
    }
    (outcome, marking)
}

/// Whether a record of a channel that hasn't become usable may be written for its peer today.
fn allow_channel_record(mgr: &mut StableChannelManager, peer: Option<&str>) -> bool {
    mgr.record_limits.allow(peer.unwrap_or_default(), crate::record_limits::RecordKind::NeverUsable, crate::revenue::now_secs())
}

/// Run one event's handler; `received_ms`, when known, is when the inbox received it, and dates a forward so it pairs with LDK Server's record of it.
pub(crate) async fn dispatch_event(
    event: Option<EventVariant>,
    mgr: &mut crate::stable_manager::StableChannelManager,
    db: &stable_channels::db::Database,
    ldk: &dyn LdkServerCalls,
    btc_price: f64,
    received_ms: Option<i64>,
) -> DispatchOutcome {
    match event {
        Some(EventVariant::ChannelStateChanged(e)) => {
            if e.state == ChannelState::Ready as i32 {
                let booking = mgr.handle_channel_ready(
                    e.channel_id.clone(),
                    e.user_channel_id.clone(),
                    e.funding_txo.clone(),
                    ldk,
                    btc_price,
                )
                .await;
                if booking == crate::stable_manager::Booking::Hold {
                    return DispatchOutcome::Hold;
                }
            } else if e.state == ChannelState::Closed as i32 {
                mgr.handle_channel_closed(
                    e.channel_id.clone(),
                    e.user_channel_id.clone(),
                    e.counterparty_node_id.clone(),
                    e.funding_txo.clone(),
                    e.closure_initiator,
                    e.reason.clone(),
                );
                crate::queued_splice::on_channel_closed(db, &e.user_channel_id, crate::revenue::now_secs());
            } else if e.state == ChannelState::Pending as i32 {
                // Whether the channel will become usable isn't known yet, so every opening counts toward the peer's daily limit.
                if allow_channel_record(mgr, e.counterparty_node_id.as_deref()) {
                    stable_channels::audit::audit_event(
                        "CHANNEL_PENDING",
                        crate::channel_audit::pending_audit_data(
                            &e.channel_id,
                            &e.user_channel_id,
                            e.counterparty_node_id.as_deref(),
                            e.funding_txo.as_deref(),
                            e.former_temporary_channel_id.as_deref(),
                        ),
                    );
                }
            } else if e.state == ChannelState::OpenFailed as i32 {
                if allow_channel_record(mgr, e.counterparty_node_id.as_deref()) {
                    stable_channels::audit::audit_event(
                        "CHANNEL_OPEN_FAILED",
                        crate::channel_close::close_audit_data(
                            &e.channel_id,
                            &e.user_channel_id,
                            e.counterparty_node_id.as_deref(),
                            e.funding_txo.as_deref(),
                            e.closure_initiator,
                            e.reason.as_ref(),
                        ),
                    );
                }
            } else {
                stable_channels::audit::audit_event(
                    "CHANNEL_STATE_UNKNOWN",
                    crate::channel_close::unknown_state_audit_data(
                        &e.channel_id,
                        &e.user_channel_id,
                        e.counterparty_node_id.as_deref(),
                        e.state,
                    ),
                );
            }
        },
        Some(EventVariant::PaymentReceived(e)) => {
            let payment_id = e.payment.as_ref().map(|p| p.payment_id.clone());
            let amount_msat = e.payment.as_ref().and_then(|p| p.amount_msat);
            let handled = mgr.handle_payment_received(e.custom_records, payment_id, amount_msat, ldk, btc_price).await;
            if handled == crate::stable_manager::Handled::Retry {
                return DispatchOutcome::Retry;
            }
        },
        Some(EventVariant::PaymentForwarded(e)) => {
            // The event carries per-HTLC locators; take the first of each list as the representative channel/node.
            let prev = e.prev_htlcs.first();
            let next = e.next_htlcs.first();
            let prev_channel_id = prev.map(|h| h.channel_id.clone()).unwrap_or_default();
            let next_channel_id = next.map(|h| h.channel_id.clone()).unwrap_or_default();
            let booking = mgr.handle_payment_forwarded_at(
                prev.and_then(|h| h.user_channel_id.clone()).unwrap_or_default(),
                next.and_then(|h| h.user_channel_id.clone()),
                prev_channel_id,
                next_channel_id,
                prev.and_then(|h| h.node_id.clone()).unwrap_or_default(),
                next.and_then(|h| h.node_id.clone()).unwrap_or_default(),
                e.outbound_amount_forwarded_msat,
                e.total_fee_earned_msat,
                e.skimmed_fee_msat,
                received_ms,
                crate::books::counted_by_ldk(e.prev_htlcs.len(), e.next_htlcs.len(), e.total_fee_earned_msat),
                ldk,
                btc_price,
            )
            .await;
            if booking == crate::stable_manager::Booking::Hold {
                return DispatchOutcome::Hold;
            }
        },
        Some(EventVariant::PaymentSuccessful(e)) => {
            let payment_id = e.payment.as_ref().map(|p| p.payment_id.clone());
            let amount_msat = e.payment.as_ref().and_then(|p| p.amount_msat);
            let fee_paid_msat = e.payment.as_ref().and_then(|p| p.fee_paid_msat);
            let direction = e.payment.as_ref().map(|p| if p.direction == 1 { "outbound" } else { "inbound" });
            let mut settlement_handled = false;
            if let Some(payment_id) = payment_id.as_deref() {
                match db.mark_trade_response_delivered(
                    payment_id,
                    crate::stable_manager::StableChannelManager::unix_time_secs(),
                ) {
                    Ok(true) => settlement_handled = true,
                    Ok(false) => {}
                    Err(error) => {
                        stable_channels::audit::audit_event(
                            "DB_WRITE_FAILED",
                            serde_json::json!({
                                "op": "mark_trade_response_delivered",
                                "payment_id": payment_id,
                                "error": error.to_string(),
                            }),
                        );
                        return DispatchOutcome::Reconcile;
                    }
                }
                // Safe to book directly: dispatch runs under lock_for_event, which has already saved any correction that would replace these books.
                match mgr.settle_stability_top_up(payment_id, amount_msat, fee_paid_msat) {
                    Ok(crate::stable_manager::TopUpSettlement::NotOnTheWay) => {}
                    Ok(_) => settlement_handled = true,
                    Err(error) => {
                        stable_channels::audit::audit_event(
                            "DB_WRITE_FAILED",
                            serde_json::json!({
                                "op": "claim_stability_top_up",
                                "payment_id": payment_id,
                                "error": error.to_string(),
                            }),
                        );
                        return DispatchOutcome::Reconcile;
                    }
                }
                let known_settlement = db
                    .settlement_exists(payment_id)
                    .ok()
                    .unwrap_or(false);
                match db.mark_settlement_succeeded(
                    payment_id,
                    amount_msat,
                    fee_paid_msat,
                    direction,
                ) {
                    Ok(true) => settlement_handled = true,
                    Ok(false) if known_settlement => settlement_handled = true,
                    Ok(false) => {},
                    Err(error) => {
                        stable_channels::audit::audit_event(
                            "DB_WRITE_FAILED",
                            serde_json::json!({
                                "op": "mark_settlement_succeeded",
                                "payment_id": payment_id,
                                "error": error.to_string(),
                            }),
                        );
                        return DispatchOutcome::Reconcile;
                    },
                }
                // Raises the user's books by what arrived; a top-up was already booked by its claim above. A held event handled again finds the steps above already done.
                if mgr.book_lsp_payment(payment_id, amount_msat) == crate::stable_manager::Booking::Hold {
                    return DispatchOutcome::Hold;
                }
            }
            if !settlement_handled {
                stable_channels::audit::audit_event(
                    "PAYMENT_SETTLED",
                    serde_json::json!({
                        "payment_id": payment_id,
                        "amount_msat": amount_msat,
                        "fee_paid_msat": fee_paid_msat,
                        "direction": direction,
                    }),
                );
            }
        },
        Some(EventVariant::PaymentFailed(e)) => {
            let payment_id = e.payment.as_ref().map(|p| p.payment_id.clone());
            let amount_msat = e.payment.as_ref().and_then(|p| p.amount_msat);
            let fee_paid_msat = e.payment.as_ref().and_then(|p| p.fee_paid_msat);
            let direction = e.payment.as_ref().map(|p| if p.direction == 1 { "outbound" } else { "inbound" });
            if let Some(payment_id) = payment_id.as_deref() {
                // Persist the failure before continuing. The retry tick derives ordinary SYNC
                // obligations from these outcomes, including after a restart or reconnect.
                if let Err(error) = db.mark_sync_payment_failed(payment_id) {
                    stable_channels::audit::audit_event(
                        "DB_WRITE_FAILED",
                        serde_json::json!({
                            "op": "mark_sync_payment_failed",
                            "payment_id": payment_id,
                            "error": error.to_string(),
                        }),
                    );
                    return DispatchOutcome::Reconcile;
                }
                if let Err(error) = db.mark_trade_response_failed(
                    payment_id,
                    crate::stable_manager::StableChannelManager::unix_time_secs(),
                ) {
                    stable_channels::audit::audit_event(
                        "DB_WRITE_FAILED",
                        serde_json::json!({
                            "op": "mark_trade_response_failed",
                            "payment_id": payment_id,
                            "error": error.to_string(),
                        }),
                    );
                    return DispatchOutcome::Reconcile;
                }
            }
            let top_up_channel = match payment_id.as_deref().map(|payment_id| mgr.fail_stability_top_up(payment_id)) {
                Some(Ok(channel)) => channel,
                Some(Err(error)) => {
                    stable_channels::audit::audit_event(
                        "DB_WRITE_FAILED",
                        serde_json::json!({
                            "op": "fail_stability_top_up",
                            "payment_id": payment_id,
                            "error": error.to_string(),
                        }),
                    );
                    return DispatchOutcome::Reconcile;
                }
                None => None,
            };
            if let (None, Some(payment_id)) = (&top_up_channel, payment_id.as_deref()) {
                mgr.note_failure_of_booked_top_up(payment_id);
            }
            // Only a top-up booked when it was sent has anything to roll back; for any other payment this finds nothing.
            let rollback = payment_id
                .as_deref()
                .and_then(|payment_id| mgr.handle_failed_stability_payment(payment_id));
            let user_channel_id = top_up_channel
                .or_else(|| rollback.as_ref().map(|rollback| rollback.user_channel_id.clone()))
                .or_else(|| {
                    payment_id.as_deref()
                        .and_then(|pid| db.get_settlement_channel(pid).ok().flatten())
                });
            stable_channels::audit::audit_event(
                "PAYMENT_FAILED",
                serde_json::json!({
                    "payment_id": payment_id,
                    "amount_msat": amount_msat,
                    "fee_paid_msat": fee_paid_msat,
                    "direction": direction,
                    "user_channel_id": user_channel_id,
                    "stability_rollback_applied": rollback.map(|rollback| rollback.applied),
                    "reason": payment_failure_reason_name(e.reason),
                }),
            );
        },
        Some(EventVariant::PaymentClaimable(e)) => {
            let payment_id = e.payment.as_ref().map(|p| p.payment_id.clone());
            let amount_msat = e.payment.as_ref().and_then(|p| p.amount_msat);
            let has_custom_records = !e.custom_records.is_empty();
            stable_channels::audit::audit_event(
                "PAYMENT_CLAIMABLE",
                claimable_audit_data(payment_id.as_deref(), amount_msat, has_custom_records),
            );
        },
        // Audit-only: balances are reconciled when the spliced channel re-fires Ready.
        Some(EventVariant::SpliceNegotiated(e)) => {
            stable_channels::audit::audit_event(
                "SPLICE_NEGOTIATED",
                crate::channel_audit::splice_negotiated_audit_data(&e),
            );
            crate::queued_splice::on_splice_negotiated(db, &e.user_channel_id, &e.new_funding_txo, crate::revenue::now_secs());
        },
        Some(EventVariant::SpliceNegotiationFailed(e)) => {
            stable_channels::audit::audit_event(
                "SPLICE_NEGOTIATION_FAILED",
                crate::channel_audit::splice_failed_audit_data(&e),
            );
            crate::queued_splice::on_splice_negotiation_failed(db, &e.user_channel_id, crate::revenue::now_secs(), received_ms);
        },
        // prost decodes a oneof variant this pin does not know as None.
        None => warn!("[event_loop] unrecognized event variant; LDK Server is likely newer than this daemon's ldk-server-client pin"),
    }
    DispatchOutcome::Continue
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete_counts() -> crate::backfill::ReconstructedCounts {
        crate::backfill::ReconstructedCounts {
            settlement_outcomes_safe: true,
            ..Default::default()
        }
    }

    fn completed_result() -> serde_json::Value {
        serde_json::json!({"status": "completed", "history_complete": true})
    }

    #[test]
    fn partial_failed_terminal_and_unsaved_reconciliation_keep_gap_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        let gap = db.begin_event_stream_gap(1_000).unwrap();
        let mut health = StreamHealth::new(gap.clone());
        assert!(!health.checkpoint(&db, 2_000, true, true).unwrap(), "subscribe alone is not recovery");
        for (counts, recorded) in [
            (crate::backfill::ReconstructedCounts { incomplete_scopes: 1, ..complete_counts() }, true),
            (crate::backfill::ReconstructedCounts { failed_scopes: 1, ..complete_counts() }, true),
            (crate::backfill::ReconstructedCounts { settlement_outcomes_safe: false, ..complete_counts() }, true),
            (complete_counts(), false),
        ] {
            health.reconciliation_finished(&counts, completed_result(), recorded);
            assert!(!health.checkpoint(&db, 90_000_000, true, true).unwrap());
            let restarted = stable_channels::db::Database::open(dir.path()).unwrap();
            assert_eq!(restarted.begin_event_stream_gap(100_000_000).unwrap(), gap);
        }
        health.reconciliation_finished(&complete_counts(), completed_result(), true);
        assert!(!health.checkpoint(&db, 110_000_000, true, false).unwrap(), "buffered events precede health");
        assert!(!health.checkpoint(&db, 110_000_000, false, true).unwrap(), "ended reader is not healthy");
        assert_eq!(db.begin_event_stream_gap(110_000_001).unwrap(), gap);
        assert!(health.checkpoint(&db, 120_000_000, true, true).unwrap());
        assert!(health.gap.is_none());
    }

    #[test]
    fn checkpoint_failure_retains_memory_and_disk_gap_until_successful_retry() {
        let dir = tempfile::tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        let conn = rusqlite::Connection::open(dir.path().join(stable_channels::db::DB_FILENAME)).unwrap();
        let gap = db.begin_event_stream_gap(1_000).unwrap();
        let mut health = StreamHealth::new(gap.clone());
        health.reconciliation_finished(&complete_counts(), completed_result(), true);
        conn.execute_batch(
            "CREATE TRIGGER fail_gap_audit BEFORE INSERT ON ledger_events
             WHEN NEW.event_type = 'EVENT_STREAM_GAP_CLOSED'
             BEGIN SELECT RAISE(FAIL, 'injected audit failure'); END;",
        ).unwrap();
        assert!(health.checkpoint(&db, 2_000, true, true).is_err());
        assert_eq!(health.gap.as_ref(), Some(&gap));
        assert_eq!(db.begin_event_stream_gap(3_000).unwrap(), gap);
        conn.execute_batch("DROP TRIGGER fail_gap_audit").unwrap();
        assert!(health.checkpoint(&db, 4_000, true, true).unwrap());
        assert!(health.gap.is_none());
        conn.execute_batch(
            "CREATE TRIGGER fail_health BEFORE UPDATE ON event_stream_checkpoint
             BEGIN SELECT RAISE(FAIL, 'injected heartbeat failure'); END;",
        ).unwrap();
        assert!(health.checkpoint(&db, 9_000_000, true, true).is_err());
        conn.execute_batch("DROP TRIGGER fail_health").unwrap();
        let restarted = stable_channels::db::Database::open(dir.path()).unwrap();
        assert_eq!(restarted.begin_event_stream_gap(9_000_001).unwrap().0, 4_000);
    }

    struct TestSource(tokio::sync::mpsc::UnboundedReceiver<EventItem>);

    #[async_trait::async_trait]
    impl EventSource for TestSource {
        async fn next_event(&mut self) -> Option<EventItem> {
            self.0.recv().await
        }
    }

    #[tokio::test]
    async fn idle_live_reader_can_checkpoint_but_eof_during_reconcile_cannot_close_gap() {
        let dir = tempfile::tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        health.reconciliation_finished(&complete_counts(), completed_result(), true);
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (mut reader, mut events, active) = buffer_events_with_health(TestSource(receiver), Arc::new(Inbox::in_memory()), LIMITS);
        tokio::time::timeout(Duration::from_secs(1), async {
            while !active.load(Ordering::Acquire) { tokio::task::yield_now().await; }
        }).await.unwrap();
        assert!(!events.is_empty().await, "the subscription's connected row comes first");
        assert_eq!(events.take().await, Some(Entry::Connected));
        assert!(events.is_empty().await);
        assert!(health.checkpoint(&db, 2_000, active.load(Ordering::Acquire), events.is_empty().await).unwrap());
        // Many hours of idle service advance coverage without manufacturing payment/audit activity.
        assert!(health.checkpoint(&db, 90_000_000, active.load(Ordering::Acquire), events.is_empty().await).unwrap());
        let gap = db.begin_event_stream_gap(90_005_000).unwrap();
        assert_eq!(gap.0, 90_000_000);
        health = StreamHealth::new(gap.clone());
        health.reconciliation_finished(&complete_counts(), completed_result(), true);
        drop(sender);
        reader.join_next().await.unwrap().unwrap();
        assert!(!active.load(Ordering::Acquire));
        assert!(!health.checkpoint(&db, 90_006_000, active.load(Ordering::Acquire), events.is_empty().await).unwrap());
        assert_eq!(db.begin_event_stream_gap(90_007_000).unwrap(), gap);
    }

    fn claimable(payment_id: &str) -> EventEnvelope {
        use ldk_server_client::ldk_server_grpc::events::PaymentClaimable;
        use ldk_server_client::ldk_server_grpc::types::Payment;
        EventEnvelope {
            event: Some(EventVariant::PaymentClaimable(PaymentClaimable {
                payment: Some(Payment { payment_id: payment_id.to_owned(), ..Default::default() }),
                ..Default::default()
            })),
        }
    }

    fn payment_id_of(entry: Option<Entry>) -> String {
        match entry {
            Some(Entry::Event(EventEnvelope { event: Some(EventVariant::PaymentClaimable(event)) })) => event.payment.unwrap().payment_id,
            other => panic!("unexpected entry {other:?}"),
        }
    }

    /// The inbox and hand-off limits a test sets, with the production hand-off unless it says otherwise.
    fn inbox_limit(events: usize, bytes: usize) -> Limits {
        Limits { inbox: BufferLimit { events, bytes }, handoff: HANDOFF_LIMIT }
    }

    /// Every save of an event fails, as on a full disk.
    const FAIL_EVENT_SAVES: &str = "CREATE TRIGGER fail_save BEFORE INSERT ON events WHEN NEW.kind = 'event'
         BEGIN SELECT RAISE(FAIL, 'disk full'); END;";

    /// An inbox on disk, and a second connection to it for injecting failures.
    fn inbox_on_disk() -> (tempfile::TempDir, Arc<Inbox>, rusqlite::Connection) {
        let dir = tempfile::tempdir().unwrap();
        let inbox = Arc::new(Inbox::open(dir.path()).unwrap());
        let conn = rusqlite::Connection::open(dir.path().join(crate::event_inbox::INBOX_FILENAME)).unwrap();
        (dir, inbox, conn)
    }

    async fn saved(inbox: &Inbox, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while inbox.held().unwrap().0 != count {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the reader saves what it was sent");
    }

    /// A subscription with LDK Server's bounded per-subscriber queue.
    struct BoundedSource(tokio::sync::mpsc::Receiver<EventItem>);

    #[async_trait::async_trait]
    impl EventSource for BoundedSource {
        async fn next_event(&mut self) -> Option<EventItem> {
            self.0.recv().await
        }
    }

    #[tokio::test]
    async fn a_subscription_is_saved_in_order_after_its_connected_row() {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (_reader, mut events) = buffer_events(TestSource(receiver));
        assert!(!events.is_empty().await, "the connected row counts from the start, before the reader first runs");
        for n in 0..3 {
            sender.send(Ok(claimable(&format!("pay-{n}")))).unwrap();
        }
        assert_eq!(events.take().await, Some(Entry::Connected));
        for n in 0..3 {
            assert_eq!(payment_id_of(events.take().await), format!("pay-{n}"));
        }
        assert_eq!(events.inbox().held().unwrap(), (0, 0));
        assert!(events.is_empty().await);
    }

    #[tokio::test]
    async fn saved_events_outlive_the_reader() {
        let inbox = Arc::new(Inbox::in_memory());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (reader, events, _active) = buffer_events_with_health(TestSource(receiver), Arc::clone(&inbox), LIMITS);
        sender.send(Ok(claimable("pay-0"))).unwrap();
        sender.send(Ok(claimable("pay-1"))).unwrap();
        saved(&inbox, 2).await;
        drop((reader, events, sender));
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (_reader, mut events, _active) = buffer_events_with_health(TestSource(receiver), Arc::clone(&inbox), LIMITS);
        assert_eq!(events.len(), 2, "counted from what was saved");
        assert_eq!(events.take().await, Some(Entry::Connected));
        assert_eq!(payment_id_of(events.take().await), "pay-0");
        assert_eq!(payment_id_of(events.take().await), "pay-1");
        assert_eq!(events.take().await, Some(Entry::Connected), "the new subscription's row goes behind them");
        drop(sender);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_save_keeps_the_batch_and_retries() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (_dir, inbox, conn) = inbox_on_disk();
        conn.execute_batch(FAIL_EVENT_SAVES).unwrap();
        stable_channels::audit::enable_test_capture();
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (_reader, mut events, _active) = buffer_events_with_health(TestSource(receiver), Arc::clone(&inbox), LIMITS);
        sender.send(Ok(claimable("pay-0"))).unwrap();
        sender.send(Ok(claimable("pay-1"))).unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        let rows = stable_channels::audit::drain_test_capture();
        assert!(rows.iter().any(|(name, data)| name == "DB_WRITE_FAILED" && data["op"] == "save_events"), "{rows:?}");
        assert_eq!(inbox.held().unwrap(), (0, 0), "nothing was saved");
        assert_eq!(events.len(), 2, "both are kept");
        conn.execute_batch("DROP TRIGGER fail_save").unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
        stable_channels::audit::disable_test_capture();
        let mut taken = vec![];
        for _ in 0..3 {
            taken.push(tokio::time::timeout(Duration::from_secs(120), events.take()).await.expect("saved once writes work"));
        }
        assert_eq!(taken[0], Some(Entry::Connected));
        assert_eq!(payment_id_of(taken[1].clone()), "pay-0");
        assert_eq!(payment_id_of(taken[2].clone()), "pay-1");
        assert_eq!(inbox.oldest().unwrap(), None, "each was saved once");
        drop(sender);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_saves_drop_past_the_handoff_limit_and_save_the_hole_later() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (_dir, inbox, conn) = inbox_on_disk();
        conn.execute_batch(FAIL_EVENT_SAVES).unwrap();
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let asks = Arc::new(AtomicUsize::new(0));
        let limits = Limits { inbox: INBOX_LIMIT, handoff: BufferLimit { events: 2, bytes: usize::MAX } };
        let (_reader, mut events, _active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::clone(&inbox), limits);
        for n in 0..5 {
            sender.send(Ok(claimable(&format!("pay-{n}")))).unwrap();
        }
        dealt_with(&asks, 5).await;
        assert_eq!(events.len(), 2, "two wait in memory and the rest are dropped");
        conn.execute_batch("DROP TRIGGER fail_save").unwrap();
        assert_eq!(events.take().await, Some(Entry::Connected));
        assert_eq!(payment_id_of(events.take().await), "pay-0");
        assert_eq!(payment_id_of(events.take().await), "pay-1");
        assert_eq!(events.take().await, Some(Entry::Dropped(3)), "the hole is saved once the hand-off drains");
        sender.send(Ok(claimable("pay-5"))).unwrap();
        assert_eq!(payment_id_of(events.take().await), "pay-5");
    }

    #[tokio::test]
    async fn the_reader_keeps_reading_while_a_commit_is_blocked() {
        let inbox = Arc::new(Inbox::in_memory());
        let (sender, source) = tokio::sync::mpsc::channel(64);
        let (_reader, mut events, _active) = buffer_events_with_health(BoundedSource(source), Arc::clone(&inbox), LIMITS);
        let blocked = inbox.lock_for_test();
        tokio::time::timeout(Duration::from_secs(5), async {
            for n in 0..2048 {
                sender.send(Ok(claimable(&format!("pay-{n}")))).await.unwrap();
            }
            while events.len() != 2048 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the reader keeps reading while a commit waits");
        drop(blocked);
        assert_eq!(events.take().await, Some(Entry::Connected));
        for n in 0..2048 {
            assert_eq!(payment_id_of(events.take().await), format!("pay-{n}"));
        }
    }

    async fn reader_ended(reader: &mut tokio::task::JoinSet<()>) {
        tokio::time::timeout(Duration::from_secs(5), reader.join_next())
            .await
            .expect("the reader stops by itself")
            .unwrap()
            .unwrap();
    }

    /// A subscription that counts how often the reader asked it for an event.
    struct CountingSource(tokio::sync::mpsc::UnboundedReceiver<EventItem>, Arc<AtomicUsize>);

    #[async_trait::async_trait]
    impl EventSource for CountingSource {
        async fn next_event(&mut self) -> Option<EventItem> {
            self.1.fetch_add(1, Ordering::SeqCst);
            self.0.recv().await
        }
    }

    /// Wait until the reader has dealt with `count` events and asks for the next.
    async fn dealt_with(asks: &AtomicUsize, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while asks.load(Ordering::SeqCst) <= count {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the reader deals with what it was sent");
    }

    async fn holds(events: &EventBuffer, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while events.len() != count {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the reader buffers what it was sent");
    }

    #[tokio::test]
    async fn a_full_buffer_drops_events_only_until_half_of_it_is_handled() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let asks = Arc::new(AtomicUsize::new(0));
        stable_channels::audit::enable_test_capture();
        let (_reader, mut events, active) = buffer_events_with_health(
            CountingSource(receiver, Arc::clone(&asks)),
            Arc::new(Inbox::in_memory()),
            inbox_limit(4, usize::MAX),
        );
        for n in 0..6 {
            sender.send(Ok(claimable(&format!("pay-{n}")))).unwrap();
        }
        dealt_with(&asks, 6).await;
        assert_eq!(events.len(), 4);
        assert_eq!(events.take().await, Some(Entry::Connected), "markers don't count toward the limit");
        for n in 0..2 {
            assert_eq!(payment_id_of(events.take().await), format!("pay-{n}"));
        }
        // Two of four held is not fewer than half yet.
        sender.send(Ok(claimable("pay-6"))).unwrap();
        dealt_with(&asks, 7).await;
        for n in 2..4 {
            assert_eq!(payment_id_of(events.take().await), format!("pay-{n}"));
        }
        let hole = tokio::time::timeout(Duration::from_secs(5), events.take()).await;
        assert!(
            matches!(hole, Ok(Some(Entry::Dropped(3)))),
            "pay-4, pay-5 and pay-6 were dropped, and the hole is queued once half is free with no event after it: {hole:?}"
        );
        assert!(events.is_empty().await);
        sender.send(Ok(claimable("pay-7"))).unwrap();
        dealt_with(&asks, 8).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert_eq!(payment_id_of(events.take().await), "pay-7");
        assert!(active.load(Ordering::Acquire) && !sender.is_closed(), "the subscription stays open");
        let full: Vec<_> = rows.iter().filter(|(name, _)| name == "EVENT_BUFFER_FULL").collect();
        assert_eq!(full.len(), 1);
        assert_eq!(full[0].1["events"], 4);
        let resumed: Vec<_> = rows.iter().filter(|(name, _)| name == "EVENT_BUFFER_RESUMED").collect();
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].1["dropped"], 3);
    }

    #[tokio::test]
    async fn the_byte_limit_counts_encoded_size_and_an_empty_buffer_takes_any_one_event() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap();
        let size = prost::Message::encoded_len(&claimable("pay-0"));
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let asks = Arc::new(AtomicUsize::new(0));
        let (mut reader, mut events, _active) = buffer_events_with_health(
            CountingSource(receiver, Arc::clone(&asks)),
            Arc::new(Inbox::in_memory()),
            inbox_limit(100, 2 * size),
        );
        for n in 0..3 {
            sender.send(Ok(claimable(&format!("pay-{n}")))).unwrap();
        }
        dealt_with(&asks, 3).await;
        assert_eq!(events.len(), 2, "a third event is over the byte limit");
        saved(events.inbox(), 2).await;
        sender.send(Err(ldk_server_client::error::LdkServerError::new(
            ldk_server_client::error::LdkServerErrorCode::InternalError, "stream failed",
        ))).unwrap();
        reader_ended(&mut reader).await;
        assert!(events.recv().await.is_none(), "an ended reader hands out nothing more");
        let mut left = vec![];
        while let Some(row) = events.inbox().oldest().unwrap() {
            events.finish(row.id).await;
            left.push(row.entry);
        }
        assert_eq!(left, [Entry::Connected, Entry::Event(claimable("pay-0")), Entry::Event(claimable("pay-1"))], "a stream that fails while dropping leaves the hole to the reconnect");
        assert!(!events.is_empty().await, "the hole still holds its place, so no checkpoint passes it");
        // One event larger than the whole limit still goes through when nothing else waits.
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        sender.send(Ok(claimable("pay-big"))).unwrap();
        let (mut reader, mut events, active) =
            buffer_events_with_health(TestSource(receiver), Arc::new(Inbox::in_memory()), inbox_limit(100, 1));
        assert_eq!(events.take().await, Some(Entry::Connected));
        assert_eq!(payment_id_of(events.take().await), "pay-big");
        assert!(active.load(Ordering::Acquire));
        drop(sender);
        reader_ended(&mut reader).await;
        assert_eq!(events.inbox().oldest().unwrap(), None, "nothing was dropped");
        assert!(events.is_empty().await);
    }

    #[tokio::test]
    async fn the_production_limits_are_a_million_events_or_1_gib_and_100_000_or_64_mib_in_memory() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!((LIMITS.inbox.events, LIMITS.inbox.bytes), (1_000_000, 1 << 30));
        assert_eq!((LIMITS.handoff.events, LIMITS.handoff.bytes), (100_000, 64 << 20));
        // An inbox one short of the limit takes one more event and drops the next.
        let (_dir, inbox, conn) = inbox_on_disk();
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 999999)
             INSERT INTO events (kind, payload, received_ms) SELECT 'event', x'', 0 FROM n;",
        ).unwrap();
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let asks = Arc::new(AtomicUsize::new(0));
        let (reader, events, _active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::clone(&inbox), LIMITS);
        assert_eq!(events.len(), 999_999);
        sender.send(Ok(EventEnvelope::default())).unwrap();
        sender.send(Ok(EventEnvelope::default())).unwrap();
        dealt_with(&asks, 2).await;
        assert_eq!(events.len(), 1_000_000, "the next event is over the inbox limit");
        drop((reader, events, sender));
        // While saving waits, memory takes 100,000 events and drops the next.
        let inbox = Arc::new(Inbox::in_memory());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let asks = Arc::new(AtomicUsize::new(0));
        let (reader, events, _active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::clone(&inbox), LIMITS);
        let blocked = inbox.lock_for_test();
        for _ in 0..100_001 {
            sender.send(Ok(EventEnvelope::default())).unwrap();
        }
        dealt_with(&asks, 100_001).await;
        assert_eq!(events.len(), 100_000, "the next event is over the hand-off's event limit");
        drop((reader, events, sender, blocked));
        // Events of exactly 1 MiB encoded: 64 wait in memory and the next is over the hand-off's byte limit.
        let overhead = prost::Message::encoded_len(&claimable(&"x".repeat(1 << 20))) - (1 << 20);
        let id = "x".repeat((1 << 20) - overhead);
        assert_eq!(prost::Message::encoded_len(&claimable(&id)), 1 << 20);
        let inbox = Arc::new(Inbox::in_memory());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let asks = Arc::new(AtomicUsize::new(0));
        let (_reader, events, _active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::clone(&inbox), LIMITS);
        let blocked = inbox.lock_for_test();
        for _ in 0..65 {
            sender.send(Ok(claimable(&id))).unwrap();
        }
        dealt_with(&asks, 65).await;
        assert_eq!(events.len(), 64);
        drop(blocked);
    }

    #[tokio::test]
    async fn a_hole_is_queued_ahead_of_the_event_that_ends_it() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let asks = Arc::new(AtomicUsize::new(0));
        let (_reader, mut events, _active) = buffer_events_with_health(
            CountingSource(receiver, Arc::clone(&asks)),
            Arc::new(Inbox::in_memory()),
            inbox_limit(2, usize::MAX),
        );
        for n in 0..3 {
            sender.send(Ok(claimable(&format!("pay-{n}")))).unwrap();
        }
        dealt_with(&asks, 3).await;
        assert_eq!(events.take().await, Some(Entry::Connected));
        assert_eq!(payment_id_of(events.take().await), "pay-0");
        // Free the last held event and send the next before the reader runs, so it finds both at once.
        assert_eq!(payment_id_of(events.take().await), "pay-1");
        sender.send(Ok(claimable("pay-3"))).unwrap();
        assert_eq!(events.take().await, Some(Entry::Dropped(1)), "pay-2 was dropped");
        assert_eq!(payment_id_of(events.take().await), "pay-3");
    }

    #[tokio::test]
    async fn a_handled_event_frees_its_room() {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (mut reader, mut events, active) =
            buffer_events_with_health(TestSource(receiver), Arc::new(Inbox::in_memory()), inbox_limit(2, usize::MAX));
        sender.send(Ok(claimable("pay-0"))).unwrap();
        sender.send(Ok(claimable("pay-1"))).unwrap();
        holds(&events, 2).await;
        assert_eq!(events.take().await, Some(Entry::Connected));
        assert_eq!(payment_id_of(events.take().await), "pay-0");
        sender.send(Ok(claimable("pay-2"))).unwrap();
        holds(&events, 2).await;
        assert!(active.load(Ordering::Acquire), "the room pay-0 freed took pay-2");
        assert_eq!(payment_id_of(events.take().await), "pay-1");
        assert_eq!(payment_id_of(events.take().await), "pay-2");
        drop(sender);
        reader_ended(&mut reader).await;
        assert!(events.recv().await.is_none());
    }

    /// A manager and a second handle on its database, which audit rows go to as well.
    fn serving_fixture() -> (tokio::sync::Mutex<StableChannelManager>, stable_channels::db::Database) {
        let mgr = crate::stable_manager::tests::make_manager();
        let db = stable_channels::db::Database::open(mgr.data_dir()).unwrap();
        stable_channels::audit::set_audit_ledger(db.clone());
        (tokio::sync::Mutex::new(mgr), db)
    }

    /// Every settlement outcome write fails, so a failed payment's event can't be booked.
    async fn fail_settlement_outcomes(manager: &tokio::sync::Mutex<StableChannelManager>) {
        let path = manager.lock().await.data_dir().join(stable_channels::db::DB_FILENAME);
        rusqlite::Connection::open(path).unwrap().execute_batch(
            "CREATE TRIGGER fail_sync_outcome BEFORE UPDATE OF outcome ON settlement_payments
             BEGIN SELECT RAISE(FAIL, 'injected outcome failure'); END;",
        ).unwrap();
    }

    fn failed_payment(payment_id: &str) -> EventEnvelope {
        use ldk_server_client::ldk_server_grpc::events::PaymentFailed;
        use ldk_server_client::ldk_server_grpc::types::Payment;
        EventEnvelope {
            event: Some(EventVariant::PaymentFailed(PaymentFailed {
                payment: Some(Payment { payment_id: payment_id.to_owned(), ..Default::default() }),
                ..Default::default()
            })),
        }
    }

    /// LDK Server keeps every forward, so a recent gap can reconcile completely.
    fn complete_history() -> crate::stable_manager::tests::FakeLdkServer {
        use ldk_server_client::ldk_server_grpc::types::ForwardedPaymentTrackingMode;
        crate::stable_manager::tests::FakeLdkServer::new(vec![]).with_tracking_mode(ForwardedPaymentTrackingMode::Detailed)
    }

    #[tokio::test]
    async fn a_failed_write_reconciles_in_place_and_keeps_the_events_behind_it() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap();
        let (manager, db) = serving_fixture();
        db.record_settlement("sync-1", "sync").unwrap();
        fail_settlement_outcomes(&manager).await;
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![]);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        sender.send(Ok(failed_payment("sync-1"))).unwrap();
        sender.send(Ok(claimable("after-1"))).unwrap();
        sender.send(Ok(claimable("after-2"))).unwrap();
        let asks = Arc::new(AtomicUsize::new(0));
        let (_reader, mut events, active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::new(Inbox::in_memory()), LIMITS);
        stable_channels::audit::enable_test_capture();
        serve_until_handled(&mut events, &active, &asks, 3, sender, &manager, &db, &ldk, &mut health).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let names: Vec<&str> = rows.iter().map(|(name, _)| name.as_str()).collect();
        let failed_write = rows
            .iter()
            .position(|(name, data)| name == "DB_WRITE_FAILED" && data["op"] == "mark_sync_payment_failed")
            .expect("the write failed");
        let in_place = rows
            .iter()
            .position(|(name, data)| name == "RECONCILIATION_STARTED" && data["trigger"] == "dispatch_write_failed")
            .expect("reconciled in place");
        let handled: Vec<usize> = rows.iter().enumerate().filter(|(_, (name, _))| name == "PAYMENT_CLAIMABLE").map(|(at, _)| at).collect();
        assert_eq!(handled.len(), 2, "the events behind the failed write are still handled: {names:?}");
        assert!(failed_write < in_place && in_place < handled[0], "{names:?}");
        assert_eq!(names.iter().filter(|name| **name == "RECONCILIATION_STARTED").count(), 2, "{names:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_write_on_a_healthy_stream_reopens_the_gap_from_its_last_checkpoint() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap();
        let (manager, db) = serving_fixture();
        db.record_settlement("sync-3", "sync").unwrap();
        fail_settlement_outcomes(&manager).await;
        let ldk = complete_history();
        // The stream was healthy: its last gap was reconciled and closed at the last checkpoint.
        let healthy_at = now_millis() as i64 - 1_000;
        let mut health = StreamHealth::new(db.begin_event_stream_gap(healthy_at - 1_000).unwrap());
        health.reconciliation_finished(&complete_counts(), completed_result(), true);
        assert!(health.checkpoint(&db, healthy_at, true, true).unwrap());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        sender.send(Ok(failed_payment("sync-3"))).unwrap();
        sender.send(Ok(claimable("after"))).unwrap();
        let (_reader, mut events, active) = buffer_events_with_health(TestSource(receiver), Arc::new(Inbox::in_memory()), LIMITS);
        stable_channels::audit::enable_test_capture();
        // The subscription stays open past a heartbeat, then ends.
        let end = async move {
            tokio::time::sleep(STREAM_HEALTH_INTERVAL + Duration::from_secs(5)).await;
            drop(sender);
        };
        let (served, ()) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(3_600), serve(&mut events, &active, &manager, &db, &ldk, &mut health)),
            end,
        );
        served.expect("serve returns once the subscription ends");
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let names: Vec<&str> = rows.iter().map(|(name, _)| name.as_str()).collect();
        let in_place = rows
            .iter()
            .position(|(name, data)| name == "RECONCILIATION_STARTED" && data["trigger"] == "dispatch_write_failed")
            .expect("reconciled in place");
        let result = rows[in_place..]
            .iter()
            .find(|(name, _)| name == "RECONCILIATION_RESULT")
            .expect("the in-place pass recorded its result");
        assert_eq!(result.1["gap_started_ms"], healthy_at, "the gap is persisted from the last checkpoint before reconciling: {names:?}");
        assert_eq!(result.1["status"], "completed", "{names:?}");
        assert!(rows.iter().any(|(name, data)| name == "PAYMENT_CLAIMABLE" && data["payment_id"] == "after"));
        let next = db.begin_event_stream_gap(now_millis() as i64).unwrap();
        assert!(next.0 > healthy_at, "the heartbeat closed the reopened gap once the events behind it were handled");
    }

    #[tokio::test(start_paused = true)]
    async fn an_overflow_reconciles_in_place_from_the_last_checkpoint_and_keeps_the_stream() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let ldk = complete_history();
        let healthy_at = now_millis() as i64 - 1_000;
        let mut health = StreamHealth::new(db.begin_event_stream_gap(healthy_at - 1_000).unwrap());
        health.reconciliation_finished(&complete_counts(), completed_result(), true);
        assert!(health.checkpoint(&db, healthy_at, true, true).unwrap());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        for n in 0..5 {
            sender.send(Ok(claimable(&format!("pay-{n}")))).unwrap();
        }
        let (_reader, mut events, active) =
            buffer_events_with_health(TestSource(receiver), Arc::new(Inbox::in_memory()), inbox_limit(3, usize::MAX));
        stable_channels::audit::enable_test_capture();
        // One more event once the held ones are handled; the subscription then stays open past a heartbeat and ends.
        let feed = async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            sender.send(Ok(claimable("pay-5"))).unwrap();
            tokio::time::sleep(STREAM_HEALTH_INTERVAL + Duration::from_secs(5)).await;
            drop(sender);
        };
        let (served, ()) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(3_600), serve(&mut events, &active, &manager, &db, &ldk, &mut health)),
            feed,
        );
        served.expect("serve returns once the subscription ends");
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let names: Vec<&str> = rows.iter().map(|(name, _)| name.as_str()).collect();
        let handled: Vec<&str> = rows
            .iter()
            .filter(|(name, _)| name == "PAYMENT_CLAIMABLE")
            .filter_map(|(_, data)| data["payment_id"].as_str())
            .collect();
        assert_eq!(handled, ["pay-0", "pay-1", "pay-2", "pay-5"], "{names:?}");
        let resumed = rows.iter().find(|(name, _)| name == "EVENT_BUFFER_RESUMED").expect("reading resumed");
        assert_eq!(resumed.1["dropped"], 2);
        let in_place = rows
            .iter()
            .position(|(name, data)| name == "RECONCILIATION_STARTED" && data["trigger"] == "events_dropped")
            .expect("reconciled in place");
        let result = rows[in_place..].iter().find(|(name, _)| name == "RECONCILIATION_RESULT").expect("the pass recorded its result");
        assert_eq!(result.1["gap_started_ms"], healthy_at, "the gap runs from the last checkpoint, before the dropped events: {names:?}");
        let after = rows.iter().position(|(name, data)| name == "PAYMENT_CLAIMABLE" && data["payment_id"] == "pay-5").unwrap();
        assert!(in_place < after, "{names:?}");
        let next = db.begin_event_stream_gap(now_millis() as i64).unwrap();
        assert!(next.0 > healthy_at, "the heartbeat closed the gap once the hole was reconciled");
    }

    /// Serve a subscription that ends once the reader has read `count` events and every row is handled; returns when that was.
    #[allow(clippy::too_many_arguments)]
    async fn serve_until_handled(
        events: &mut EventBuffer,
        active: &AtomicBool,
        asks: &AtomicUsize,
        count: usize,
        sender: tokio::sync::mpsc::UnboundedSender<EventItem>,
        manager: &tokio::sync::Mutex<StableChannelManager>,
        db: &stable_channels::db::Database,
        ldk: &dyn LdkServerCalls,
        health: &mut StreamHealth,
    ) -> tokio::time::Instant {
        let watch = events.watcher();
        let end = async move {
            while asks.load(Ordering::SeqCst) <= count || !watch.is_empty().await {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            drop(sender);
            tokio::time::Instant::now()
        };
        let (served, handled) = tokio::join!(tokio::time::timeout(Duration::from_secs(3_600), serve(events, active, manager, db, ldk, health)), end);
        served.expect("serve returns once the subscription ends");
        handled
    }

    /// Save one event into an empty inbox and return its row id.
    fn save_only(inbox: &Inbox, envelope: &EventEnvelope) -> i64 {
        inbox.save(&[(Entry::Event(envelope.clone()), 0)]).unwrap();
        inbox.oldest().unwrap().unwrap().id
    }

    fn claimed(rows: &[(String, serde_json::Value)]) -> Vec<String> {
        rows.iter()
            .filter(|(name, _)| name == "PAYMENT_CLAIMABLE")
            .filter_map(|(_, data)| data["payment_id"].as_str().map(str::to_owned))
            .collect()
    }

    #[tokio::test]
    async fn rows_saved_before_a_reconnect_are_handled_before_its_reconcile() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![]);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let inbox = Arc::new(Inbox::in_memory());
        inbox.save(&[(Entry::Event(claimable("old")), 0)]).unwrap();
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        sender.send(Ok(claimable("new"))).unwrap();
        let asks = Arc::new(AtomicUsize::new(0));
        let (_reader, mut events, active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::clone(&inbox), LIMITS);
        stable_channels::audit::enable_test_capture();
        serve_until_handled(&mut events, &active, &asks, 1, sender, &manager, &db, &ldk, &mut health).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let names: Vec<&str> = rows.iter().map(|(name, _)| name.as_str()).collect();
        let at = |payment_id: &str| rows.iter().position(|(name, data)| name == "PAYMENT_CLAIMABLE" && data["payment_id"] == payment_id).unwrap();
        let connect = rows
            .iter()
            .position(|(name, data)| name == "RECONCILIATION_STARTED" && data["trigger"] == "stream_connected")
            .expect("the connect reconcile ran");
        assert!(at("old") < connect && connect < at("new"), "{names:?}");
    }

    #[tokio::test]
    async fn serve_returns_when_the_reader_ends_and_leaves_the_rest_saved() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![]);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let inbox = Arc::new(Inbox::in_memory());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        for n in 0..3 {
            sender.send(Ok(claimable(&format!("pay-{n}")))).unwrap();
        }
        let (mut reader, mut events, active) = buffer_events_with_health(TestSource(receiver), Arc::clone(&inbox), LIMITS);
        stable_channels::audit::enable_test_capture();
        let held = manager.lock().await;
        let serving = serve(&mut events, &active, &manager, &db, &ldk, &mut health);
        tokio::pin!(serving);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut serving).await.is_err(), "handling waits for the manager");
        saved(&inbox, 3).await;
        drop(sender);
        reader_ended(&mut reader).await;
        drop(held);
        tokio::time::timeout(Duration::from_secs(5), serving).await.expect("serve returns once the reader has ended");
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert!(claimed(&rows).len() <= 1, "at most the row it was handling");
        assert_eq!(inbox.held().unwrap().0, 3 - claimed(&rows).len(), "the rest stay saved for the next subscription");
    }

    #[tokio::test]
    async fn back_to_back_connected_rows_reconcile_once_and_then_checkpoint() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let ldk = complete_history();
        let gap_from = now_millis() as i64 - 2_000;
        let mut health = StreamHealth::new(db.begin_event_stream_gap(gap_from).unwrap());
        // Subscriptions that ended at once, before their connected rows were handled, as while LDK Server shuts down.
        let inbox = Arc::new(Inbox::in_memory());
        inbox.save(&[(Entry::Connected, 0), (Entry::Connected, 1), (Entry::Connected, 2)]).unwrap();
        let last = inbox.oldest().unwrap().unwrap().id + 2;
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let asks = Arc::new(AtomicUsize::new(0));
        let (_reader, mut events, active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::clone(&inbox), LIMITS);
        // A start still waiting to be saved isn't seen yet, which costs at most one more reconcile.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !inbox.next_is_connected(last).unwrap() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the new subscription's start is saved");
        stable_channels::audit::enable_test_capture();
        serve_until_handled(&mut events, &active, &asks, 0, sender, &manager, &db, &ldk, &mut health).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let names: Vec<&str> = rows.iter().map(|(name, _)| name.as_str()).collect();
        let connects = rows.iter().filter(|(name, data)| name == "RECONCILIATION_STARTED" && data["trigger"] == "stream_connected").count();
        assert_eq!(connects, 1, "the last of them covers the same open gap: {names:?}");
        assert!(health.gap.is_none(), "the gap closes once they are handled: {names:?}");
        assert!(db.begin_event_stream_gap(now_millis() as i64).unwrap().0 > gap_from);
        assert_eq!(inbox.oldest().unwrap(), None);
    }

    #[tokio::test]
    async fn a_connected_row_with_events_after_it_still_reconciles() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![]);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let inbox = Arc::new(Inbox::in_memory());
        inbox.save(&[(Entry::Connected, 0), (Entry::Event(claimable("old")), 1)]).unwrap();
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let asks = Arc::new(AtomicUsize::new(0));
        let (_reader, mut events, active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::clone(&inbox), LIMITS);
        stable_channels::audit::enable_test_capture();
        serve_until_handled(&mut events, &active, &asks, 0, sender, &manager, &db, &ldk, &mut health).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let names: Vec<&str> = rows.iter().map(|(name, _)| name.as_str()).collect();
        let connects: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, (name, data))| name == "RECONCILIATION_STARTED" && data["trigger"] == "stream_connected")
            .map(|(at, _)| at)
            .collect();
        let old = rows.iter().position(|(name, data)| name == "PAYMENT_CLAIMABLE" && data["payment_id"] == "old").unwrap();
        assert_eq!(connects.len(), 2, "an event between them keeps both: {names:?}");
        assert!(connects[0] < old && old < connects[1], "{names:?}");
    }

    #[tokio::test]
    async fn a_subscription_that_ends_before_its_connected_row_still_reconciles_its_gap() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let ldk = complete_history();
        let mut health = StreamHealth::new(db.begin_event_stream_gap(now_millis() as i64 - 2_000).unwrap());
        let gap = health.gap.clone();
        let inbox = Arc::new(Inbox::in_memory());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (mut reader, mut events, active) = buffer_events_with_health(TestSource(receiver), Arc::clone(&inbox), LIMITS);
        // It ends at once, as while LDK Server shuts down, before serve reads the row its start saved.
        drop(sender);
        reader_ended(&mut reader).await;
        stable_channels::audit::enable_test_capture();
        tokio::time::timeout(Duration::from_secs(60), serve(&mut events, &active, &manager, &db, &ldk, &mut health))
            .await
            .expect("serve returns once the subscription has ended");
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let names: Vec<&str> = rows.iter().map(|(name, _)| name.as_str()).collect();
        let connects = rows.iter().filter(|(name, data)| name == "RECONCILIATION_STARTED" && data["trigger"] == "stream_connected").count();
        assert_eq!(connects, 1, "its gap is reconciled now, not at the next subscription: {names:?}");
        assert_eq!(inbox.oldest().unwrap().map(|row| row.entry), Some(Entry::Connected), "the row stays saved for the next subscription");
        assert_eq!(health.gap, gap, "the gap stays open");
        assert!(health.reconciled.is_none(), "nothing can checkpoint the ended subscription's health");
    }

    #[tokio::test]
    async fn a_subscription_that_reconciled_its_gap_does_not_reconcile_again_when_it_ends() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        // An LSP keeping only forwarding stats reconciles partially, so the gap stays open after its connect reconcile.
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![])
            .with_tracking_mode(ldk_server_client::ldk_server_grpc::types::ForwardedPaymentTrackingMode::Stats);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let asks = Arc::new(AtomicUsize::new(0));
        let (_reader, mut events, active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::new(Inbox::in_memory()), LIMITS);
        stable_channels::audit::enable_test_capture();
        serve_until_handled(&mut events, &active, &asks, 0, sender, &manager, &db, &ldk, &mut health).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let names: Vec<&str> = rows.iter().map(|(name, _)| name.as_str()).collect();
        let connects = rows.iter().filter(|(name, data)| name == "RECONCILIATION_STARTED" && data["trigger"] == "stream_connected").count();
        assert!(health.gap.is_some(), "the partial reconcile leaves the gap open: {names:?}");
        assert_eq!(connects, 1, "its connected row's reconcile already covered it: {names:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn the_reconcile_after_an_early_end_is_one_pass_so_resubscribing_is_not_held_up() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        db.record_settlement("sync-1", "sync").unwrap();
        let ldk = complete_history();
        // LDK Server doesn't answer for the pending settlement, so no pass can apply its outcome.
        ldk.payment_lookup_failures.store(1_000, Ordering::SeqCst);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(now_millis() as i64 - 2_000).unwrap());
        let inbox = Arc::new(Inbox::in_memory());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (mut reader, mut events, active) = buffer_events_with_health(TestSource(receiver), Arc::clone(&inbox), LIMITS);
        drop(sender);
        reader_ended(&mut reader).await;
        stable_channels::audit::enable_test_capture();
        let served = tokio::time::timeout(Duration::from_secs(600), serve(&mut events, &active, &manager, &db, &ldk, &mut health)).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let names: Vec<&str> = rows.iter().map(|(name, _)| name.as_str()).collect();
        served.unwrap_or_else(|_| panic!("serve returns after one pass: {names:?}"));
        let connects = rows.iter().filter(|(name, data)| name == "RECONCILIATION_STARTED" && data["trigger"] == "stream_connected").count();
        assert_eq!(connects, 1, "{names:?}");
        assert_eq!(inbox.oldest().unwrap().map(|row| row.entry), Some(Entry::Connected), "the next subscription reconciles until safe from it");
    }

    /// Hold the inbox from another thread, as a save waiting on the disk does, until released or 2 s pass.
    fn hold_inbox(inbox: &Arc<Inbox>) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (held, holding) = std::sync::mpsc::channel();
        let inbox = Arc::clone(inbox);
        let holder = std::thread::spawn(move || {
            let _held = inbox.lock_for_test();
            held.send(()).unwrap();
            let _ = released.recv_timeout(Duration::from_secs(2));
        });
        holding.recv().unwrap();
        (release, holder)
    }

    /// Still waiting after 100 ms, with the test's only worker free meanwhile; a call that blocks the worker returns only once the inbox is let go.
    async fn waits_off_the_worker<T>(call: impl std::future::Future<Output = T>) -> bool {
        let started = std::time::Instant::now();
        tokio::time::timeout(Duration::from_millis(100), call).await.is_err() && started.elapsed() < Duration::from_secs(1)
    }

    #[tokio::test]
    async fn a_read_cut_off_by_a_heartbeat_is_kept_for_the_next_recv() {
        let inbox = Arc::new(Inbox::in_memory());
        let (_sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (_reader, mut events, _active) = buffer_events_with_health(TestSource(receiver), Arc::clone(&inbox), LIMITS);
        tokio::time::timeout(Duration::from_secs(5), async {
            while inbox.oldest().unwrap().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the subscription's start is saved");
        let (release, holder) = hold_inbox(&inbox);
        assert!(tokio::time::timeout(Duration::from_millis(100), events.recv()).await.is_err());
        let kept = events.reading.as_ref().map(|read| read.id()).expect("the waiting read is kept");
        assert!(tokio::time::timeout(Duration::from_millis(100), events.recv()).await.is_err());
        assert_eq!(events.reading.as_ref().map(|read| read.id()), Some(kept), "the next recv waits on it instead of starting another");
        release.send(()).unwrap();
        holder.join().unwrap();
        assert_eq!(events.recv().await.map(|row| row.entry), Some(Entry::Connected));
        assert!(events.reading.is_none(), "and lets it go once it returns");
    }

    #[tokio::test]
    async fn reads_and_deletes_wait_for_a_held_inbox_off_the_worker() {
        let inbox = Arc::new(Inbox::in_memory());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (_reader, mut events, _active) = buffer_events_with_health(TestSource(receiver), Arc::clone(&inbox), LIMITS);
        tokio::time::timeout(Duration::from_secs(5), async {
            while inbox.oldest().unwrap().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the subscription's start is saved");
        let (release, holder) = hold_inbox(&inbox);
        assert!(waits_off_the_worker(events.recv()).await, "the next row's read");
        assert!(waits_off_the_worker(events.is_empty()).await, "the checkpoint's emptiness check");
        release.send(()).unwrap();
        holder.join().unwrap();
        let row = events.recv().await.expect("the read left waiting is picked up");
        assert_eq!(row.entry, Entry::Connected);
        let (release, holder) = hold_inbox(&inbox);
        assert!(waits_off_the_worker(events.finish(row.id)).await, "the handled row's delete");
        release.send(()).unwrap();
        holder.join().unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while inbox.oldest().unwrap().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the delete still lands");
        drop(sender);
    }

    #[tokio::test]
    async fn marking_an_event_started_waits_for_a_held_inbox_off_the_worker() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![]);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let inbox = Arc::new(Inbox::in_memory());
        let id = save_only(&inbox, &claimable("pay-0"));
        let (release, holder) = hold_inbox(&inbox);
        assert!(waits_off_the_worker(handle(id, None, claimable("pay-0"), &inbox, &manager, &db, &ldk, &mut health)).await);
        release.send(()).unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn a_subscription_that_ends_at_once_without_an_event_backs_off() {
        let at_once = Duration::from_millis(5);
        let mut backoff = Duration::from_secs(1);
        let waits: Vec<_> = (0..8).map(|_| resubscribe_delay(false, at_once, &mut backoff)).collect();
        let secs: Vec<_> = waits.iter().map(|wait| wait.map(|wait| wait.as_secs())).collect();
        assert_eq!(secs, [Some(1), Some(2), Some(4), Some(8), Some(16), Some(32), Some(60), Some(60)], "like a failed subscribe");
        assert_eq!(resubscribe_delay(true, at_once, &mut backoff), None, "one that delivered an event resubscribes at once");
        assert_eq!(resubscribe_delay(false, at_once, &mut backoff), Some(Duration::from_secs(1)), "and starts the backoff over");
        assert_eq!(resubscribe_delay(false, STREAM_HEALTH_INTERVAL, &mut backoff), None, "as does one that lasted");
        assert_eq!(backoff, Duration::from_secs(1));
    }

    #[tokio::test]
    async fn an_event_is_marked_started_only_once_the_manager_lock_is_held() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![]);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let inbox = Arc::new(Inbox::in_memory());
        let id = save_only(&inbox, &claimable("pay-0"));
        stable_channels::audit::enable_test_capture();
        let held = manager.lock().await;
        let handling = handle(id, None, claimable("pay-0"), &inbox, &manager, &db, &ldk, &mut health);
        tokio::pin!(handling);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut handling).await.is_err(), "it waits for the manager");
        assert!(!inbox.oldest().unwrap().unwrap().started, "not marked while it waits");
        assert!(inbox.interrupted().unwrap().is_empty(), "a crash now would replay it");
        drop(held);
        handling.await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert_eq!(claimed(&rows), ["pay-0"]);
        assert!(inbox.oldest().unwrap().unwrap().started, "marked while its handler ran, until serve finishes it");
    }

    #[tokio::test(start_paused = true)]
    async fn a_retrying_event_is_not_marked_started_while_it_sleeps() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let (ldk, request, fee) = crate::stable_manager::tests::trade_request(&mut *manager.lock().await);
        ldk.list_channels_fails.store(true, Ordering::SeqCst);
        let payment_id = "c".repeat(64);
        let envelope = paid_request(&payment_id, &request, fee);
        let inbox = Arc::new(Inbox::in_memory());
        let id = save_only(&inbox, &envelope);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let check = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(!inbox.oldest().unwrap().unwrap().started, "not marked while it waits to try again");
            ldk.list_channels_fails.store(false, Ordering::SeqCst);
        };
        tokio::join!(handle(id, None, envelope.clone(), &inbox, &manager, &db, &ldk, &mut health), check);
        assert!(db.trade_decision_by_payment(&payment_id).unwrap().is_some(), "decided once LDK Server answered");
        StableChannelManager::retry_pending_trade_responses(&db, &ldk).await;
        assert_eq!(trade_responses(&ldk), 1, "and answered once");
    }

    #[tokio::test(start_paused = true)]
    async fn an_event_whose_start_cannot_be_recorded_is_not_handled() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![]);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let (_dir, inbox, conn) = inbox_on_disk();
        let id = save_only(&inbox, &claimable("pay-0"));
        conn.execute_batch("CREATE TRIGGER fail_start BEFORE UPDATE OF started ON events BEGIN SELECT RAISE(FAIL, 'disk full'); END;").unwrap();
        stable_channels::audit::enable_test_capture();
        let fix = async {
            tokio::time::sleep(Duration::from_millis(2_500)).await;
            let rows = stable_channels::audit::drain_test_capture();
            assert!(claimed(&rows).is_empty(), "nothing is handled before its start is recorded");
            assert!(rows.iter().any(|(name, data)| name == "DB_WRITE_FAILED" && data["op"] == "mark_event_started"), "{rows:?}");
            conn.execute_batch("DROP TRIGGER fail_start").unwrap();
        };
        tokio::join!(handle(id, None, claimable("pay-0"), &inbox, &manager, &db, &ldk, &mut health), fix);
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert_eq!(claimed(&rows), ["pay-0"], "handled once, after its start was recorded");
    }

    /// A paid trade whose start can't be recorded for longer than LDK Server is waited for, from its first try or after one LDK Server didn't answer; once it can be, one more read goes unanswered. Returns the records and whether the trade was decided.
    async fn trade_after_its_start_could_not_be_recorded(after_a_try: bool) -> (Vec<(String, serde_json::Value)>, bool) {
        let (manager, db) = serving_fixture();
        let (ldk, request, fee) = crate::stable_manager::tests::trade_request(&mut *manager.lock().await);
        let payment_id = "c".repeat(64);
        let envelope = paid_request(&payment_id, &request, fee);
        let (_dir, inbox, conn) = inbox_on_disk();
        let id = save_only(&inbox, &envelope);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let refuse_marks = || {
            conn.execute_batch("CREATE TRIGGER fail_start BEFORE UPDATE OF started ON events BEGIN SELECT RAISE(FAIL, 'disk full'); END;").unwrap()
        };
        if after_a_try {
            ldk.payment_lookup_failures.store(1, Ordering::SeqCst);
        } else {
            refuse_marks();
        }
        stable_channels::audit::enable_test_capture();
        let outage = async {
            if after_a_try {
                while ldk.payment_lookup_failures.load(Ordering::SeqCst) > 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                refuse_marks();
            }
            tokio::time::sleep(MAX_EVENT_RETRY + MAX_RETRY_WAIT).await;
            ldk.payment_lookup_failures.store(1, Ordering::SeqCst);
            conn.execute_batch("DROP TRIGGER fail_start").unwrap();
        };
        tokio::join!(handle(id, None, envelope, &inbox, &manager, &db, &ldk, &mut health), outage);
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        (rows, db.trade_decision_by_payment(&payment_id).unwrap().is_some())
    }

    #[tokio::test(start_paused = true)]
    async fn time_a_trade_waits_to_be_marked_started_is_not_spent_waiting_for_ldk_server() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (rows, decided) = trade_after_its_start_could_not_be_recorded(false).await;
        assert!(!rows.iter().any(|(name, _)| name == "EVENT_RETRY_ABANDONED"), "{rows:?}");
        assert!(decided, "the paid trade is decided once LDK Server answers");
    }

    #[tokio::test(start_paused = true)]
    async fn nor_is_time_it_waits_to_be_marked_again_after_ldk_server_did_not_answer() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (rows, decided) = trade_after_its_start_could_not_be_recorded(true).await;
        assert!(!rows.iter().any(|(name, _)| name == "EVENT_RETRY_ABANDONED"), "{rows:?}");
        assert!(decided, "the paid trade is decided once LDK Server answers");
    }

    #[derive(Clone, Copy)]
    enum SlowWrite {
        FirstMark,
        LaterMark,
        Clear,
    }

    /// A paid trade whose inbox is held for longer than LDK Server is waited for while its start is marked on the first try or a later one, or while that mark is cleared after LDK Server didn't answer; each write then succeeds and one more read goes unanswered. Returns the records and whether the trade was decided.
    async fn trade_after_a_slow_inbox_write(slow: SlowWrite) -> (Vec<(String, serde_json::Value)>, bool) {
        let (manager, db) = serving_fixture();
        let (ldk, request, fee) = crate::stable_manager::tests::trade_request(&mut *manager.lock().await);
        let payment_id = "c".repeat(64);
        let envelope = paid_request(&payment_id, &request, fee);
        let inbox = Arc::new(Inbox::in_memory());
        let id = save_only(&inbox, &envelope);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let held = Arc::new(std::sync::Mutex::new(None));
        match slow {
            SlowWrite::FirstMark => *held.lock().unwrap() = Some(hold_inbox(&inbox)),
            SlowWrite::LaterMark => ldk.payment_lookup_failures.store(1, Ordering::SeqCst),
            SlowWrite::Clear => {
                ldk.payment_lookup_failures.store(1, Ordering::SeqCst);
                let (inbox, held) = (Arc::clone(&inbox), Arc::clone(&held));
                *ldk.failed_lookup_hook.lock().unwrap() = Some(Box::new(move || *held.lock().unwrap() = Some(hold_inbox(&inbox))));
            },
        }
        stable_channels::audit::enable_test_capture();
        let stall = async {
            if let SlowWrite::LaterMark = slow {
                // After the first try's mark is cleared, hold the inbox while it waits to try again.
                while ldk.payment_lookup_failures.load(Ordering::SeqCst) > 0 || manager.try_lock().is_err() || inbox.oldest().unwrap().unwrap().started {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                *held.lock().unwrap() = Some(hold_inbox(&inbox));
            }
            match slow {
                // A mark is written under the manager lock.
                SlowWrite::FirstMark | SlowWrite::LaterMark => {
                    while manager.try_lock().is_ok() {
                        tokio::time::advance(Duration::from_millis(100)).await;
                    }
                },
                // A clear is written once the try has let the manager go.
                SlowWrite::Clear => {
                    while held.lock().unwrap().is_none() || manager.try_lock().is_err() {
                        tokio::task::yield_now().await;
                    }
                },
            }
            tokio::time::advance(MAX_EVENT_RETRY + MAX_RETRY_WAIT).await;
            ldk.payment_lookup_failures.store(1, Ordering::SeqCst);
            let (release, holder) = held.lock().unwrap().take().expect("the inbox is held");
            release.send(()).unwrap();
            holder.join().unwrap();
        };
        tokio::join!(handle(id, None, envelope, &inbox, &manager, &db, &ldk, &mut health), stall);
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        (rows, db.trade_decision_by_payment(&payment_id).unwrap().is_some())
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_write_of_a_trades_start_is_not_spent_waiting_for_ldk_server() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (rows, decided) = trade_after_a_slow_inbox_write(SlowWrite::FirstMark).await;
        assert!(!rows.iter().any(|(name, _)| name == "EVENT_RETRY_ABANDONED"), "{rows:?}");
        assert!(decided, "the paid trade is decided once LDK Server answers");
    }

    #[tokio::test(start_paused = true)]
    async fn nor_is_a_slow_write_of_its_start_on_a_later_try() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (rows, decided) = trade_after_a_slow_inbox_write(SlowWrite::LaterMark).await;
        assert!(!rows.iter().any(|(name, _)| name == "EVENT_RETRY_ABANDONED"), "{rows:?}");
        assert!(decided, "the paid trade is decided once LDK Server answers");
    }

    #[tokio::test(start_paused = true)]
    async fn nor_is_a_slow_clear_of_its_start_between_tries() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (rows, decided) = trade_after_a_slow_inbox_write(SlowWrite::Clear).await;
        assert!(!rows.iter().any(|(name, _)| name == "EVENT_RETRY_ABANDONED"), "{rows:?}");
        assert!(decided, "the paid trade is decided once LDK Server answers");
    }

    #[tokio::test]
    async fn an_unreadable_row_is_recorded_and_skipped() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![]);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let (_dir, inbox, conn) = inbox_on_disk();
        inbox.save(&[(Entry::Event(claimable("bad")), 5), (Entry::Event(claimable("good")), 6)]).unwrap();
        let bad = inbox.oldest().unwrap().unwrap().id;
        conn.execute("UPDATE events SET payload = x'ff' WHERE id = ?1", [bad]).unwrap();
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let asks = Arc::new(AtomicUsize::new(0));
        let (_reader, mut events, active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::clone(&inbox), LIMITS);
        stable_channels::audit::enable_test_capture();
        serve_until_handled(&mut events, &active, &asks, 0, sender, &manager, &db, &ldk, &mut health).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let unreadable: Vec<_> = rows.iter().filter(|(name, _)| name == "EVENT_UNREADABLE").collect();
        assert_eq!(unreadable.len(), 1);
        assert_eq!(unreadable[0].1["row_id"], bad);
        assert_eq!(unreadable[0].1["received_ms"], 5);
        assert_eq!(claimed(&rows), ["good"], "the queue keeps moving");
        assert_eq!(inbox.oldest().unwrap(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreadable_row_stays_until_its_record_is_saved() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let ledger = rusqlite::Connection::open(manager.lock().await.data_dir().join(stable_channels::db::DB_FILENAME)).unwrap();
        ledger.execute_batch(
            "CREATE TRIGGER fail_unreadable BEFORE INSERT ON ledger_events WHEN NEW.event_type = 'EVENT_UNREADABLE'
             BEGIN SELECT RAISE(FAIL, 'injected ledger failure'); END;",
        ).unwrap();
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![]);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let (_dir, inbox, conn) = inbox_on_disk();
        let bad = save_only(&inbox, &claimable("bad"));
        conn.execute("UPDATE events SET payload = x'ff' WHERE id = ?1", [bad]).unwrap();
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let asks = Arc::new(AtomicUsize::new(0));
        let (_reader, mut events, active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::clone(&inbox), LIMITS);
        let served = tokio::time::timeout(Duration::from_secs(120), serve(&mut events, &active, &manager, &db, &ldk, &mut health)).await;
        assert!(served.is_err(), "still trying to record it");
        assert_eq!(inbox.oldest().unwrap().unwrap().id, bad, "kept until its record is saved");
        ledger.execute_batch("DROP TRIGGER fail_unreadable").unwrap();
        serve_until_handled(&mut events, &active, &asks, 0, sender, &manager, &db, &ldk, &mut health).await;
        assert_eq!(inbox.oldest().unwrap(), None);
        let recorded: i64 = ledger.query_row("SELECT COUNT(*) FROM ledger_events WHERE event_type = 'EVENT_UNREADABLE'", [], |row| row.get(0)).unwrap();
        assert_eq!(recorded, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreadable_row_is_reconciled_as_a_hole_is() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![]);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let (_dir, inbox, conn) = inbox_on_disk();
        let bad = save_only(&inbox, &claimable("bad"));
        conn.execute("UPDATE events SET payload = x'ff' WHERE id = ?1", [bad]).unwrap();
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let asks = Arc::new(AtomicUsize::new(0));
        let (_reader, mut events, active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::clone(&inbox), LIMITS);
        stable_channels::audit::enable_test_capture();
        serve_until_handled(&mut events, &active, &asks, 0, sender, &manager, &db, &ldk, &mut health).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let names: Vec<&str> = rows.iter().map(|(name, _)| name.as_str()).collect();
        let recorded = rows.iter().position(|(name, _)| name == "EVENT_UNREADABLE").expect("recorded");
        let reconciled = rows
            .iter()
            .position(|(name, data)| name == "RECONCILIATION_STARTED" && data["trigger"] == "event_unreadable")
            .expect("reconciled as for a hole");
        assert!(recorded < reconciled, "{names:?}");
        assert!(rows[reconciled..].iter().any(|(name, _)| name == "RECONCILIATION_RESULT"), "{names:?}");
        assert_eq!(inbox.oldest().unwrap(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_reads_back_off_to_a_minute_though_each_heartbeat_restarts_the_read() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![]);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let (_dir, inbox, conn) = inbox_on_disk();
        conn.execute_batch("ALTER TABLE events RENAME TO events_gone").unwrap();
        let (_sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let asks = Arc::new(AtomicUsize::new(0));
        let (_reader, mut events, active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::clone(&inbox), LIMITS);
        stable_channels::audit::enable_test_capture();
        let served = tokio::time::timeout(Duration::from_secs(600), serve(&mut events, &active, &manager, &db, &ldk, &mut health)).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert!(served.is_err());
        let reads = rows.iter().filter(|(event, data)| event == "EVENT_INBOX_UNAVAILABLE" && data["op"] == "read").count();
        // Reads at 0, 1, 3, 7, 15, 31 and 63 s, then once a minute: 15 in ten minutes, not five every 30 s heartbeat.
        assert_eq!(reads, 15, "{reads} failed reads recorded");
        let ledger = rusqlite::Connection::open(manager.lock().await.data_dir().join(stable_channels::db::DB_FILENAME)).unwrap();
        let kept: i64 = ledger.query_row("SELECT COUNT(*) FROM ledger_events WHERE event_type = 'EVENT_INBOX_UNAVAILABLE'", [], |row| row.get(0)).unwrap();
        assert_eq!(kept, 1, "the ledger keeps one a day; the log keeps each try");
    }

    #[tokio::test]
    async fn a_trade_request_interrupted_again_after_being_handled_again_is_dropped() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, _db) = serving_fixture();
        let (_ldk, request, fee) = crate::stable_manager::tests::trade_request(&mut *manager.lock().await);
        let dir = tempfile::tempdir().unwrap();
        let inbox = Inbox::open(dir.path()).unwrap();
        let id = save_only(&inbox, &paid_request(&"c".repeat(64), &request, fee));
        inbox.set_started(id, true).unwrap();
        drop(inbox);
        // A stop after the record and before the requeue still handles it again.
        let stopped = Inbox::open(dir.path()).unwrap();
        record_interrupted(&stopped.interrupted().unwrap()[0], true, false).await;
        drop(stopped);
        stable_channels::audit::enable_test_capture();
        let inbox = start_inbox(dir.path()).await;
        assert!(!inbox.oldest().unwrap().unwrap().started, "queued to be handled again");
        // Its second run stops the daemon too.
        inbox.set_started(id, true).unwrap();
        drop(inbox);
        let inbox = start_inbox(dir.path()).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let interrupted: Vec<_> = rows.iter().filter(|(name, _)| name == "EVENT_INTERRUPTED").map(|(_, data)| data).collect();
        assert_eq!(interrupted.len(), 2, "{rows:?}");
        assert_eq!(interrupted[0]["handled_again"], true);
        assert_eq!(interrupted[1]["handled_again"], false);
        assert_eq!(interrupted[1]["requeued_before"], true);
        assert_ne!(interrupted[0]["dedup_key"], interrupted[1]["dedup_key"], "the drop gets its own record");
        assert_eq!(inbox.oldest().unwrap().map(|row| (row.id, row.entry)), Some((id, Entry::Dropped(1))), "not handled a third time; reconciled in its place");
    }

    #[tokio::test]
    async fn the_checkpoint_waits_for_every_row() {
        let dir = tempfile::tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        let gap = db.begin_event_stream_gap(1_000).unwrap();
        let mut health = StreamHealth::new(gap.clone());
        health.reconciliation_finished(&complete_counts(), completed_result(), true);
        let inbox = Arc::new(Inbox::in_memory());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (_reader, mut events, active) = buffer_events_with_health(TestSource(receiver), Arc::clone(&inbox), LIMITS);
        assert_eq!(events.take().await, Some(Entry::Connected));
        let id = save_only(&inbox, &claimable("pay-0"));
        checkpoint_if_ready(&mut health, &db, &active, &events).await;
        assert_eq!(db.begin_event_stream_gap(2_000).unwrap(), gap, "a saved row holds the gap open");
        inbox.set_started(id, true).unwrap();
        checkpoint_if_ready(&mut health, &db, &active, &events).await;
        assert_eq!(db.begin_event_stream_gap(3_000).unwrap(), gap, "so does one being handled");
        events.finish(id).await;
        checkpoint_if_ready(&mut health, &db, &active, &events).await;
        assert!(health.gap.is_none(), "it closes once every row is handled");
        drop(sender);
    }

    /// Trade decisions sent to the wallet, leaving out SYNCs.
    fn trade_responses(ldk: &crate::stable_manager::tests::FakeLdkServer) -> usize {
        ldk.sends.lock().unwrap().iter().filter(|send| send.custom_tlvs.iter().any(|tlv| String::from_utf8_lossy(&tlv.value).contains("TRADE_"))).count()
    }

    #[tokio::test]
    async fn a_row_still_marked_started_is_not_handled_again() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![]);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let inbox = Arc::new(Inbox::in_memory());
        // Handled already, but its delete didn't take effect.
        let id = save_only(&inbox, &claimable("pay-0"));
        inbox.set_started(id, true).unwrap();
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let asks = Arc::new(AtomicUsize::new(0));
        let (_reader, mut events, active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::clone(&inbox), LIMITS);
        stable_channels::audit::enable_test_capture();
        serve_until_handled(&mut events, &active, &asks, 0, sender, &manager, &db, &ldk, &mut health).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert!(claimed(&rows).is_empty(), "not handled a second time");
        let interrupted: Vec<_> = rows.iter().filter(|(name, _)| name == "EVENT_INTERRUPTED").collect();
        assert_eq!(interrupted.len(), 1);
        assert_eq!(interrupted[0].1["row_id"], id);
        assert_eq!(inbox.oldest().unwrap(), None);
    }

    #[tokio::test]
    async fn building_a_reader_does_not_wait_on_the_inbox() {
        let inbox = Arc::new(Inbox::in_memory());
        let (_sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let blocked = inbox.lock_for_test();
        let building = {
            let inbox = Arc::clone(&inbox);
            tokio::task::spawn_blocking(move || drop(start_reader(TestSource(receiver), inbox, (0, 0), LIMITS)))
        };
        let built = tokio::time::timeout(Duration::from_secs(2), building).await;
        drop(blocked);
        assert!(built.is_ok(), "the subscription is read from as soon as it is open, so nothing may wait on the inbox first");
    }

    #[tokio::test(start_paused = true)]
    async fn startup_waits_a_while_for_a_price_to_decide_trades_with() {
        let started = tokio::time::Instant::now();
        let asked = AtomicUsize::new(0);
        let priced = wait_for_price(|| if asked.fetch_add(1, Ordering::SeqCst) < 3 { 0.0 } else { 100_000.0 }, Duration::from_secs(60)).await;
        assert!(priced);
        assert_eq!(tokio::time::Instant::now() - started, Duration::from_secs(3), "handling starts as soon as a price is there");
        let started = tokio::time::Instant::now();
        assert!(!wait_for_price(|| 0.0, Duration::from_secs(60)).await);
        assert_eq!(tokio::time::Instant::now() - started, Duration::from_secs(60), "and no later than the limit without one");
    }

    /// One event, then a gate; once opened, a burst of events that are all ready at once, each taking a moment to read.
    struct BurstSource {
        first: bool,
        gate: Option<tokio::sync::oneshot::Receiver<()>>,
        read: usize,
        inbox: Arc<Inbox>,
        saved_during_burst: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl EventSource for BurstSource {
        async fn next_event(&mut self) -> Option<EventItem> {
            if std::mem::take(&mut self.first) {
                return Some(Ok(claimable("pay-0")));
            }
            if let Some(gate) = self.gate.take() {
                let _ = gate.await;
            }
            if self.read == 6_000 {
                std::future::pending::<()>().await;
            }
            self.read += 1;
            std::thread::sleep(Duration::from_micros(200));
            if self.read == 5_000 {
                self.saved_during_burst.store(self.inbox.held().unwrap().0 > 0, Ordering::SeqCst);
            }
            Some(Ok(claimable(&format!("burst-{}", self.read))))
        }
    }

    #[tokio::test]
    async fn a_failed_save_is_retried_during_a_burst() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (_dir, inbox, conn) = inbox_on_disk();
        conn.execute_batch(FAIL_EVENT_SAVES).unwrap();
        let (open, gate) = tokio::sync::oneshot::channel();
        let saved_during_burst = Arc::new(AtomicBool::new(false));
        let source = BurstSource { first: true, gate: Some(gate), read: 0, inbox: Arc::clone(&inbox), saved_during_burst: Arc::clone(&saved_during_burst) };
        let (_reader, _events, _active) = buffer_events_with_health(source, Arc::clone(&inbox), LIMITS);
        // The first save fails and is due again 1 s later, half a second into a 1.2 s burst.
        tokio::time::sleep(Duration::from_millis(200)).await;
        conn.execute_batch("DROP TRIGGER fail_save").unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        open.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(2_000)).await;
        assert!(saved_during_burst.load(Ordering::SeqCst), "the retry ran when due, not after the burst");
    }

    #[tokio::test]
    async fn a_forward_handled_after_a_long_stop_keeps_its_arrival_time_so_its_fee_counts_once() {
        use ldk_server_client::ldk_server_grpc::events::PaymentForwarded;
        use ldk_server_client::ldk_server_grpc::types::{ForwardedPayment, HtlcLocator};
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        // Saved a day and an hour before the restart that handles it; LDK Server's record of it is a few seconds older.
        let arrived_ms = now_millis() as i64 - 25 * 3_600_000;
        let locator = |channel: &str, uid: &str, node: &str| HtlcLocator {
            channel_id: channel.into(),
            user_channel_id: Some(uid.into()),
            node_id: Some(node.into()),
            ..Default::default()
        };
        let event = PaymentForwarded {
            prev_htlcs: vec![locator("late-prev", "10", "02aa")],
            next_htlcs: vec![locator("late-next", "20", "02bb")],
            outbound_amount_forwarded_msat: 1_000,
            total_fee_earned_msat: Some(7),
            ..Default::default()
        };
        let history = ForwardedPayment {
            id: "late-history".into(),
            prev_channel_id: "late-prev".into(),
            next_channel_id: "late-next".into(),
            prev_user_channel_id: Some("10".into()),
            next_user_channel_id: Some("20".into()),
            prev_node_id: Some("02aa".into()),
            next_node_id: Some("02bb".into()),
            total_fee_earned_msat: Some(7),
            outbound_amount_forwarded_msat: Some(1_000),
            forwarded_at_timestamp: (arrived_ms / 1_000 - 5) as u64,
            ..Default::default()
        };
        let ldk = complete_history().with_forwarded(vec![history]);
        let inbox = Arc::new(Inbox::in_memory());
        inbox.save(&[(Entry::Event(EventEnvelope { event: Some(EventVariant::PaymentForwarded(event)) }), arrived_ms)]).unwrap();
        let forward = inbox.oldest().unwrap().unwrap().id;
        let mut health = StreamHealth::new(db.begin_event_stream_gap(arrived_ms - 60_000).unwrap());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (mut reader, mut events, active) = buffer_events_with_health(TestSource(receiver), Arc::clone(&inbox), LIMITS);
        // The restart's start is saved behind the forward, so the forward is handled first and the connect reconcile then reads LDK Server's history.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !inbox.next_is_connected(forward).unwrap() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the subscription's start is saved");
        let restart = async {
            tokio::time::timeout(Duration::from_secs(30), async {
                while inbox.oldest().unwrap().is_some() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("both rows are handled");
            drop(sender);
        };
        tokio::join!(serve(&mut events, &active, &manager, &db, &ldk, &mut health), restart);
        reader_ended(&mut reader).await;
        let store = crate::revenue::RevenueStore::default();
        crate::revenue::rebuild(&store, &ldk, &Arc::new(db.clone()), crate::revenue::now_secs()).await.unwrap();
        let fees: Vec<_> = store.snapshot().unwrap().items.iter().map(|item| (item.amount_msat, item.occurred_at)).collect();
        assert_eq!(fees, [(7, arrived_ms / 1_000)], "one fee, dated when the forward arrived");
    }

    fn forwarded() -> EventEnvelope {
        use ldk_server_client::ldk_server_grpc::events::PaymentForwarded;
        EventEnvelope { event: Some(EventVariant::PaymentForwarded(PaymentForwarded { outbound_amount_forwarded_msat: 5_000, ..Default::default() })) }
    }

    #[tokio::test]
    async fn an_event_started_before_a_crash_is_recorded_and_not_replayed() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let inbox = Inbox::open(dir.path()).unwrap();
        inbox.save(&[(Entry::Event(forwarded()), 41), (Entry::Event(claimable("pay-0")), 42)]).unwrap();
        let forward = inbox.oldest().unwrap().unwrap().id;
        inbox.set_started(forward, true).unwrap();
        // The daemon stops while the forward's handler runs.
        drop(inbox);
        stable_channels::audit::enable_test_capture();
        let inbox = start_inbox(dir.path()).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let interrupted: Vec<_> = rows.iter().filter(|(name, _)| name == "EVENT_INTERRUPTED").collect();
        assert_eq!(interrupted.len(), 1, "{rows:?}");
        assert_eq!(interrupted[0].1["row_id"], forward);
        assert_eq!(interrupted[0].1["event"], "payment_forwarded");
        assert_eq!(interrupted[0].1["received_ms"], 41);
        assert!(interrupted[0].1["payment_id"].is_null());
        assert_eq!(interrupted[0].1["handled_again"], false);
        let marker = inbox.oldest().unwrap().unwrap();
        assert_eq!((marker.id, &marker.entry, marker.started), (forward, &Entry::Dropped(1), false), "the forward isn't replayed; it is reconciled in its place, before the next row");
        inbox.finish(forward).unwrap();
        assert_eq!(inbox.oldest().unwrap().unwrap().entry, Entry::Event(claimable("pay-0")));
    }

    #[tokio::test(start_paused = true)]
    async fn an_interrupted_row_stays_until_its_record_is_saved_and_is_recorded_once() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, _db) = serving_fixture();
        let ledger = rusqlite::Connection::open(manager.lock().await.data_dir().join(stable_channels::db::DB_FILENAME)).unwrap();
        ledger.execute_batch(
            "CREATE TRIGGER fail_interrupted BEFORE INSERT ON ledger_events WHEN NEW.event_type = 'EVENT_INTERRUPTED'
             BEGIN SELECT RAISE(FAIL, 'injected ledger failure'); END;",
        ).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let inbox = Inbox::open(dir.path()).unwrap();
        inbox.save(&[(Entry::Event(forwarded()), 41)]).unwrap();
        let id = inbox.oldest().unwrap().unwrap().id;
        inbox.set_started(id, true).unwrap();
        drop(inbox);
        let waited = tokio::time::timeout(Duration::from_secs(600), start_inbox(dir.path())).await;
        assert!(waited.is_err(), "nothing is handled while the record can't be saved");
        assert_eq!(Inbox::open(dir.path()).unwrap().interrupted().unwrap().len(), 1, "and the row is kept for it");
        ledger.execute_batch("DROP TRIGGER fail_interrupted").unwrap();
        // A stop after the record is saved and before the row is deleted records it again at the next start.
        let stopped = Inbox::open(dir.path()).unwrap();
        record_interrupted(&stopped.interrupted().unwrap()[0], false, false).await;
        drop(stopped);
        let inbox = start_inbox(dir.path()).await;
        assert_eq!(inbox.oldest().unwrap().map(|row| row.entry), Some(Entry::Dropped(1)), "reconciled in its place once recorded");
        let recorded: i64 = ledger.query_row("SELECT COUNT(*) FROM ledger_events WHERE event_type = 'EVENT_INTERRUPTED'", [], |row| row.get(0)).unwrap();
        assert_eq!(recorded, 1, "recorded once, though written twice");
    }

    #[tokio::test]
    async fn a_trade_request_interrupted_before_its_decision_is_decided_after_a_restart() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let (ldk, request, fee) = crate::stable_manager::tests::trade_request(&mut *manager.lock().await);
        let payment_id = "c".repeat(64);
        let dir = tempfile::tempdir().unwrap();
        let inbox = Inbox::open(dir.path()).unwrap();
        let id = save_only(&inbox, &paid_request(&payment_id, &request, fee));
        // The daemon stops while the request's handler runs, before it decides.
        inbox.set_started(id, true).unwrap();
        drop(inbox);
        stable_channels::audit::enable_test_capture();
        let inbox = start_inbox(dir.path()).await;
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let asks = Arc::new(AtomicUsize::new(0));
        let (_reader, mut events, active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::clone(&inbox), LIMITS);
        serve_until_handled(&mut events, &active, &asks, 0, sender, &manager, &db, &ldk, &mut health).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let interrupted: Vec<_> = rows.iter().filter(|(name, _)| name == "EVENT_INTERRUPTED").collect();
        assert_eq!(interrupted.len(), 1, "{rows:?}");
        assert_eq!(interrupted[0].1["handled_again"], true);
        assert_eq!(interrupted[0].1["payment_id"], payment_id.as_str());
        assert!(db.trade_decision_by_payment(&payment_id).unwrap().is_some(), "decided after the restart");
        StableChannelManager::retry_pending_trade_responses(&db, &ldk).await;
        assert_eq!(trade_responses(&ldk), 1, "so the wallet gets its answer");
    }

    #[tokio::test]
    async fn a_trade_request_interrupted_after_its_decision_is_answered_and_not_decided_again() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let (ldk, request, fee) = crate::stable_manager::tests::trade_request(&mut *manager.lock().await);
        let payment_id = "c".repeat(64);
        let envelope = paid_request(&payment_id, &request, fee);
        let dir = tempfile::tempdir().unwrap();
        let inbox = Arc::new(Inbox::open(dir.path()).unwrap());
        let id = save_only(&inbox, &envelope);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        handle(id, None, envelope, &inbox, &manager, &db, &ldk, &mut health).await;
        let decided = db.trade_decision_summary(&payment_id).unwrap().expect("decided");
        // Its answer is sent and reaches the wallet, so only the replay can send it again.
        StableChannelManager::retry_pending_trade_responses(&db, &ldk).await;
        for response in db.in_flight_trade_response_payment_ids().unwrap() {
            assert!(db.mark_trade_response_delivered(&response, StableChannelManager::unix_time_secs()).unwrap());
        }
        let answered = trade_responses(&ldk);
        assert!(answered >= 1, "answered before the stop");
        // The daemon stops after the decision and before the row is deleted.
        assert!(inbox.oldest().unwrap().unwrap().started);
        drop(inbox);
        let inbox = start_inbox(dir.path()).await;
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let asks = Arc::new(AtomicUsize::new(0));
        let (_reader, mut events, active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::clone(&inbox), LIMITS);
        serve_until_handled(&mut events, &active, &asks, 0, sender, &manager, &db, &ldk, &mut health).await;
        assert_eq!(db.trade_decision_summary(&payment_id).unwrap(), Some(decided), "the saved decision stands");
        StableChannelManager::retry_pending_trade_responses(&db, &ldk).await;
        assert_eq!(trade_responses(&ldk), answered + 1, "the replay found the saved decision and sent its answer once more");
    }

    #[tokio::test(start_paused = true)]
    async fn a_trade_request_interrupted_while_retrying_is_decided_once_after_a_restart() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let (ldk, request, fee) = crate::stable_manager::tests::trade_request(&mut *manager.lock().await);
        ldk.list_channels_fails.store(true, Ordering::SeqCst);
        let payment_id = "c".repeat(64);
        let envelope = paid_request(&payment_id, &request, fee);
        let dir = tempfile::tempdir().unwrap();
        let inbox = Arc::new(Inbox::open(dir.path()).unwrap());
        let id = save_only(&inbox, &envelope);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        // The daemon stops 2 s in, while the request waits to be tried again.
        let crashed = tokio::time::timeout(Duration::from_secs(2), handle(id, None, envelope, &inbox, &manager, &db, &ldk, &mut health)).await;
        assert!(crashed.is_err(), "still waiting for LDK Server");
        drop(inbox);
        stable_channels::audit::enable_test_capture();
        let inbox = start_inbox(dir.path()).await;
        ldk.list_channels_fails.store(false, Ordering::SeqCst);
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let asks = Arc::new(AtomicUsize::new(0));
        let (_reader, mut events, active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::clone(&inbox), LIMITS);
        serve_until_handled(&mut events, &active, &asks, 0, sender, &manager, &db, &ldk, &mut health).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert!(!rows.iter().any(|(name, _)| name == "EVENT_INTERRUPTED"), "a request only waiting wasn't started");
        assert!(db.trade_decision_by_payment(&payment_id).unwrap().is_some(), "decided after the restart");
        StableChannelManager::retry_pending_trade_responses(&db, &ldk).await;
        assert_eq!(trade_responses(&ldk), 1, "and answered once");
    }

    #[tokio::test]
    async fn events_saved_before_a_restart_come_before_the_new_subscription() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![]);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let inbox = Inbox::open(dir.path()).unwrap();
        inbox.save(&[(Entry::Event(claimable("pay-0")), 0), (Entry::Event(claimable("pay-1")), 1)]).unwrap();
        drop(inbox);
        let inbox = start_inbox(dir.path()).await;
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        sender.send(Ok(claimable("pay-2"))).unwrap();
        let asks = Arc::new(AtomicUsize::new(0));
        let (_reader, mut events, active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::clone(&inbox), LIMITS);
        stable_channels::audit::enable_test_capture();
        serve_until_handled(&mut events, &active, &asks, 1, sender, &manager, &db, &ldk, &mut health).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let names: Vec<&str> = rows.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(claimed(&rows), ["pay-0", "pay-1", "pay-2"]);
        let at = |payment_id: &str| rows.iter().position(|(name, data)| name == "PAYMENT_CLAIMABLE" && data["payment_id"] == payment_id).unwrap();
        let connect = rows.iter().position(|(name, data)| name == "RECONCILIATION_STARTED" && data["trigger"] == "stream_connected").unwrap();
        assert!(at("pay-1") < connect && connect < at("pay-2"), "{names:?}");
    }

    fn set_aside_files(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).filter(|name| name.contains(".unreadable-")).collect();
        names.sort();
        names
    }

    #[tokio::test(start_paused = true)]
    async fn an_inbox_that_is_not_a_database_is_set_aside_after_three_tries_and_a_new_one_used() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let name = crate::event_inbox::INBOX_FILENAME;
        std::fs::write(dir.path().join(name), vec![0x5a; 8_192]).unwrap();
        stable_channels::audit::enable_test_capture();
        let started = tokio::time::Instant::now();
        let inbox = tokio::time::timeout(Duration::from_secs(600), start_inbox(dir.path())).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let inbox = inbox.expect("not waited on forever");
        assert_eq!(tokio::time::Instant::now() - started, Duration::from_secs(1 + 2 + 4), "set aside on the third failure, opened at the next try");
        let unavailable: Vec<_> = rows.iter().filter(|(event, data)| event == "EVENT_INBOX_UNAVAILABLE" && data["op"] == "open").collect();
        assert_eq!(unavailable.len(), 3, "each failed open is recorded: {rows:?}");
        let set_aside: Vec<_> = rows.iter().filter(|(event, _)| event == "EVENT_INBOX_SET_ASIDE").collect();
        assert_eq!(set_aside.len(), 1);
        let aside = set_aside_files(dir.path());
        assert_eq!(aside.len(), 1, "{aside:?}");
        assert_eq!(std::fs::read(dir.path().join(&aside[0])).unwrap(), vec![0x5a; 8_192], "kept as it was");
        assert!(set_aside[0].1["moved_to"].as_str().unwrap().ends_with(&aside[0]));
        inbox.save(&[(Entry::Event(claimable("pay-0")), 1)]).unwrap();
        assert_eq!(inbox.oldest().unwrap().unwrap().entry, Entry::Event(claimable("pay-0")), "the new inbox works");
    }

    #[tokio::test(start_paused = true)]
    async fn an_inbox_that_fails_to_open_for_another_reason_is_left_in_place() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        // A directory in the file's place can't be opened, and moving it would cure nothing.
        std::fs::create_dir(dir.path().join(crate::event_inbox::INBOX_FILENAME)).unwrap();
        stable_channels::audit::enable_test_capture();
        let waited = tokio::time::timeout(Duration::from_secs(600), start_inbox(dir.path())).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert!(waited.is_err(), "still trying");
        assert!(set_aside_files(dir.path()).is_empty());
        assert!(dir.path().join(crate::event_inbox::INBOX_FILENAME).is_dir());
        assert!(rows.iter().filter(|(event, _)| event == "EVENT_INBOX_UNAVAILABLE").count() >= 5, "{rows:?}");
        assert!(!rows.iter().any(|(event, _)| event == "EVENT_INBOX_SET_ASIDE"));
    }

    /// A paid request as LDK Server reports it, carrying a wallet's signed message.
    fn paid_request(payment_id: &str, request: &str, amount_msat: u64) -> EventEnvelope {
        use ldk_server_client::ldk_server_grpc::events::PaymentReceived;
        use ldk_server_client::ldk_server_grpc::types::{CustomTlvRecord, Payment};
        EventEnvelope {
            event: Some(EventVariant::PaymentReceived(PaymentReceived {
                payment: Some(Payment { payment_id: payment_id.to_owned(), amount_msat: Some(amount_msat), ..Default::default() }),
                custom_records: vec![CustomTlvRecord {
                    type_num: stable_channels::constants::STABLE_CHANNEL_TLV_TYPE,
                    value: request.as_bytes().to_vec().into(),
                }],
                ..Default::default()
            })),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_event_ldk_server_does_not_answer_for_is_handled_again_backing_off() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let (ldk, request, fee) = crate::stable_manager::tests::trade_request(&mut *manager.lock().await);
        ldk.list_channels_fails.store(true, Ordering::SeqCst);
        let payment_id = "c".repeat(64);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        stable_channels::audit::enable_test_capture();
        let started = tokio::time::Instant::now();
        // LDK Server answers again after 10 s; attempts run at 0, 1, 3, 7 and 15 s.
        let recover = async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            assert!(manager.try_lock().is_ok(), "the lock is free between tries, so the stability tick still runs");
            ldk.list_channels_fails.store(false, Ordering::SeqCst);
        };
        let envelope = paid_request(&payment_id, &request, fee);
        let inbox = Arc::new(Inbox::in_memory());
        let id = save_only(&inbox, &envelope);
        tokio::join!(handle(id, None, envelope, &inbox, &manager, &db, &ldk, &mut health), recover);
        let waited = tokio::time::Instant::now() - started;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert_eq!(waited, Duration::from_secs(15));
        let unanswered = rows.iter().filter(|(name, data)| name == "LDK_CALL_FAILED" && data["op"] == "list_channels").count();
        assert_eq!(unanswered, 4);
        assert!(db.trade_decision_by_payment(&payment_id).unwrap().is_some(), "decided once LDK Server answered");
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_booking_is_handled_again_until_it_lands_and_never_given_up() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        use crate::stable_manager::tests::books_pass::{anchor, fixture, money, totals_after_spending, user_holds};
        use crate::stable_manager::tests::{CHANNEL_ID_HEX, OTHER_USER_CHANNEL_ID_DECIMAL, ROUTING_CHANNEL_HEX, USER_CHANNEL_ID_DECIMAL};
        use ldk_server_client::ldk_server_grpc::events::PaymentForwarded;
        use ldk_server_client::ldk_server_grpc::types::HtlcLocator;
        // $50 at $100k on the user's 50,000 sats, with books.
        let (mut mgr, ldk, inbox) = fixture(50.0).await;
        anchor(&mut mgr, &ldk).await;
        let db = stable_channels::db::Database::open(mgr.data_dir()).unwrap();
        let manager = tokio::sync::Mutex::new(mgr);
        // A 10,000-sat spend whose totals can't be read for half an hour, twice as long as an event waits for LDK Server before it is given up.
        *ldk.forwarding_stats.lock().unwrap() = totals_after_spending(10_000_000);
        user_holds(&ldk, 40_000_000);
        ldk.stats_fail.store(true, Ordering::SeqCst);
        let locator = |channel_id: &str, user_channel_id: &str| {
            vec![HtlcLocator { channel_id: channel_id.to_owned(), user_channel_id: Some(user_channel_id.to_owned()), ..Default::default() }]
        };
        let envelope = EventEnvelope {
            event: Some(EventVariant::PaymentForwarded(PaymentForwarded {
                prev_htlcs: locator(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL),
                next_htlcs: locator(ROUTING_CHANNEL_HEX, OTHER_USER_CHANNEL_ID_DECIMAL),
                outbound_amount_forwarded_msat: 10_000_000,
                total_fee_earned_msat: Some(0),
                ..Default::default()
            })),
        };
        let id = save_only(&inbox, &envelope);
        let recover = async {
            tokio::time::sleep(Duration::from_secs(900)).await;
            // Mid-hold the row is queued, not started, so a crash now replays it rather than taking it as interrupted.
            let waiting = inbox.oldest().unwrap().unwrap();
            assert!(waiting.id == id && !waiting.started, "a held event is cleared from started while it waits");
            assert!(inbox.interrupted().unwrap().is_empty());
            tokio::time::sleep(Duration::from_secs(900)).await;
            ldk.stats_fail.store(false, Ordering::SeqCst);
        };
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        stable_channels::audit::enable_test_capture();
        let started = tokio::time::Instant::now();
        tokio::join!(handle(id, None, envelope, &inbox, &manager, &db, &ldk, &mut health), recover);
        let waited = tokio::time::Instant::now() - started;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert!(waited >= Duration::from_secs(1_800) && waited < Duration::from_secs(1_800) + MAX_RETRY_WAIT, "{waited:?}");
        assert!(rows.iter().all(|(name, _)| name != "EVENT_RETRY_ABANDONED"), "a held booking is never given up");
        let held: Vec<_> = rows.iter().filter(|(name, _)| name == "EVENT_BOOKING_HELD").map(|(_, data)| data).collect();
        assert!(held.len() > 1);
        let key = format!("lsp:event-booking-held:{}", utc_day());
        assert!(held.iter().all(|data| data["event"] == "payment_forwarded" && data["row_id"] == id && data["dedup_key"] == key.as_str()), "{held:?}");
        // With no price cached the cut waits for the tick, but the books take the spend once its totals read.
        let books = db.booked_balance(USER_CHANNEL_ID_DECIMAL.parse().unwrap()).unwrap().unwrap();
        assert_eq!((books.booked_user_msat, books.uncut.map(|uncut| uncut.spent_msat)), (40_000_000, Some(10_000_000)));
        assert_eq!(money(&*manager.lock().await), ((50.0, 50_000, 0), (50.0, 50_000, 0)));
    }

    #[tokio::test(start_paused = true)]
    async fn an_event_saved_behind_a_held_booking_waits_for_it() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        use crate::stable_manager::tests::books_pass::{anchor, fixture, totals};
        use crate::stable_manager::tests::{CHANNEL_ID_HEX, OTHER_USER_CHANNEL_ID_DECIMAL, ROUTING_CHANNEL_HEX, USER_CHANNEL_ID_DECIMAL};
        use ldk_server_client::ldk_server_grpc::events::PaymentForwarded;
        use ldk_server_client::ldk_server_grpc::types::HtlcLocator;
        let (mut mgr, ldk, inbox) = fixture(50.0).await;
        anchor(&mut mgr, &ldk).await;
        let db = stable_channels::db::Database::open(mgr.data_dir()).unwrap();
        let manager = tokio::sync::Mutex::new(mgr);
        let forward = |from: (&str, &str), to: (&str, &str)| {
            let locator = |(channel_id, user_channel_id): (&str, &str)| vec![HtlcLocator { channel_id: channel_id.to_owned(), user_channel_id: Some(user_channel_id.to_owned()), ..Default::default() }];
            EventEnvelope {
                event: Some(EventVariant::PaymentForwarded(PaymentForwarded {
                    prev_htlcs: locator(from),
                    next_htlcs: locator(to),
                    outbound_amount_forwarded_msat: 10_000_000,
                    total_fee_earned_msat: Some(0),
                    ..Default::default()
                })),
            }
        };
        // A 10,000-sat spend, then a 10,000-sat receive, both counted by LDK, saved in that order while its totals can't be read.
        let (user, routing) = ((CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL), (ROUTING_CHANNEL_HEX, OTHER_USER_CHANNEL_ID_DECIMAL));
        inbox.save(&[(Entry::Event(forward(user, routing)), 0), (Entry::Event(forward(routing, user)), 0)]).unwrap();
        *ldk.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 17_350_000, 4, 14_125_500, 3), totals(ROUTING_CHANNEL_HEX, 14_127_100, 3, 17_342_650, 4)];
        ldk.stats_fail.store(true, Ordering::SeqCst);
        let recover = async {
            tokio::time::sleep(Duration::from_secs(600)).await;
            ldk.stats_fail.store(false, Ordering::SeqCst);
        };
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let asks = Arc::new(AtomicUsize::new(0));
        let (_reader, mut events, active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::clone(&inbox), LIMITS);
        let (handled_at, ()) = tokio::join!(serve_until_handled(&mut events, &active, &asks, 0, sender, &manager, &db, &ldk, &mut health), recover);
        assert!(handled_at.elapsed() < Duration::from_secs(3_600));
        // The receive was booked only after the spend, so the spend was weighed against the books before it.
        let changes = crate::stable_manager::tests::books_pass::ledger_rows(&*manager.lock().await, "BOOKED_BALANCE_CHANGED");
        let reasons: Vec<_> = changes.iter().map(|row| (row["reason"].clone(), row["booked_before_msat"].clone())).collect();
        assert_eq!(reasons, [(serde_json::json!("forward_out"), serde_json::json!(50_000_000)), (serde_json::json!("forward_in"), serde_json::json!(40_000_000))]);
        let books = db.booked_balance(USER_CHANNEL_ID_DECIMAL.parse().unwrap()).unwrap().unwrap();
        assert_eq!((books.booked_user_msat, books.uncut.map(|uncut| uncut.overflow_msat)), (50_000_000, Some(10_000_000)));
    }

    #[tokio::test(start_paused = true)]
    async fn an_event_ldk_server_never_answers_for_is_given_up_after_fifteen_minutes() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(MAX_EVENT_RETRY, Duration::from_secs(stable_channels::constants::TRADE_RESULT_TIMEOUT_SECS));
        let (manager, db) = serving_fixture();
        let (ldk, request, fee) = crate::stable_manager::tests::trade_request(&mut *manager.lock().await);
        ldk.list_channels_fails.store(true, Ordering::SeqCst);
        let payment_id = "c".repeat(64);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        stable_channels::audit::enable_test_capture();
        let envelope = paid_request(&payment_id, &request, fee);
        let inbox = Arc::new(Inbox::in_memory());
        let id = save_only(&inbox, &envelope);
        let started = tokio::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(3_600), handle(id, None, envelope, &inbox, &manager, &db, &ldk, &mut health))
            .await
            .expect("handling gives up");
        let waited = tokio::time::Instant::now() - started;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert!(waited >= MAX_EVENT_RETRY && waited < MAX_EVENT_RETRY + MAX_RETRY_WAIT, "{waited:?}");
        let abandoned: Vec<_> = rows.iter().filter(|(name, _)| name == "EVENT_RETRY_ABANDONED").collect();
        assert_eq!(abandoned.len(), 1);
        assert_eq!(abandoned[0].1["payment_id"], payment_id.as_str());
        assert!(db.trade_decision_by_payment(&payment_id).unwrap().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_trade_given_up_after_its_retries_has_its_fee_refused_once() {
        use crate::stable_manager::tests::USER_CHANNEL_ID_DECIMAL;
        use crate::stable_manager::TickScope;
        use ldk_server_client::ldk_server_grpc::types::{Payment, PaymentDirection, PaymentStatus};
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        let (ldk, request, fee) = crate::stable_manager::tests::trade_request(&mut *manager.lock().await);
        // $50 on 50,000 sats of backing with 50,000 spare, the books anchored on the user's 100,000 sats by two regular ticks.
        {
            let mut channels = ldk.channels.lock().unwrap();
            (channels[0].outbound_capacity_msat, channels[0].inbound_capacity_msat) = (200_000_000, 100_000_000);
            channels[0].next_outbound_htlc_limit_msat = channels[0].outbound_capacity_msat;
        }
        let inbox = Arc::new(Inbox::in_memory());
        manager.lock().await.attach_event_inbox(Arc::clone(&inbox));
        let tick = || async { manager.lock().await.run_tick_plan(&ldk, 100_000.0, TickScope::All).await };
        for _ in 0..2 {
            tick().await;
        }
        let uid: u128 = USER_CHANNEL_ID_DECIMAL.parse().unwrap();
        assert_eq!(db.booked_balance(uid).unwrap().map(|books| books.booked_user_msat), Some(100_000_000));
        // The trade's fee arrives, and every signature its decision needs goes unanswered until the event loop gives it up.
        let payment_id = "7c0f3b6e9d2a5c8f1b4e7a0d3c6f9b2e5a8d1c4f7b0e3a6d9c2f5b8e1a4d7c0f";
        ldk.payments.lock().unwrap().push(Payment {
            payment_id: payment_id.to_owned(),
            amount_msat: Some(fee),
            direction: PaymentDirection::Inbound as i32,
            status: PaymentStatus::Succeeded as i32,
            ..Default::default()
        });
        {
            let mut channels = ldk.channels.lock().unwrap();
            channels[0].inbound_capacity_msat -= fee;
            channels[0].outbound_capacity_msat += fee;
            channels[0].next_outbound_htlc_limit_msat = channels[0].outbound_capacity_msat;
        }
        ldk.sign_failures.store(usize::MAX, Ordering::SeqCst);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let envelope = paid_request(payment_id, &request, fee);
        let id = save_only(&inbox, &envelope);
        tokio::time::timeout(Duration::from_secs(3_600), handle(id, None, envelope, &inbox, &manager, &db, &ldk, &mut health))
            .await
            .expect("handling gives up");
        inbox.finish(id).unwrap();
        ldk.sign_failures.store(0, Ordering::SeqCst);

        // Given up, the request is refused for good, and its fee is booked once, marked for the tick to cut.
        assert_eq!(db.trade_decision_summary(payment_id).unwrap().map(|decision| decision.outcome).as_deref(), Some("rejected"));
        let books = db.booked_balance(uid).unwrap().unwrap();
        assert_eq!((books.booked_user_msat, books.uncut.map(|uncut| uncut.spent_msat)), (100_000_000 - fee, Some(fee)));
        let path = manager.lock().await.data_dir().join(stable_channels::db::DB_FILENAME);
        let fee_bookings = || {
            rusqlite::Connection::open(&path)
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM ledger_events WHERE event_type = 'BOOKED_BALANCE_CHANGED' AND json_extract(detail_json, '$.reason') = 'trade_fee'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
        };
        assert_eq!(fee_bookings(), 1);
        // The next tick cuts it from the spare BTC once, and the ticks after it cut nothing more.
        let saved = || db.load_channel(USER_CHANNEL_ID_DECIMAL).unwrap().map(|row| (row.expected_usd, row.backing_sats, row.native_sats));
        tick().await;
        let cut = Some((50.0, 50_000, (100_000_000 - fee) / 1000 - 50_000));
        assert_eq!(saved(), cut);
        assert_eq!(db.booked_balance(uid).unwrap().unwrap().uncut, None);
        for _ in 0..2 {
            tick().await;
        }
        assert_eq!(saved(), cut);
        assert_eq!(fee_bookings(), 1);
        // The refused fee is a rejected trade's fee the operator can refund.
        let refunded = crate::revenue::refund_trade_fee(&Arc::new(db.clone()), &ldk, payment_id, crate::revenue::now_secs()).await;
        assert_eq!(refunded.map(|(_, amount_msat)| amount_msat).ok(), Some(fee));
    }

    #[tokio::test(start_paused = true)]
    async fn unsafe_settlement_outcomes_are_retried_in_place_backing_off_to_a_minute() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (manager, db) = serving_fixture();
        db.record_settlement("sync-2", "sync").unwrap();
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![]);
        ldk.payment_lookup_failures.store(usize::MAX, Ordering::SeqCst);
        let mut health = StreamHealth::new(db.begin_event_stream_gap(1_000).unwrap());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        sender.send(Ok(claimable("buffered"))).unwrap();
        let asks = Arc::new(AtomicUsize::new(0));
        let (_reader, mut events, active) = buffer_events_with_health(CountingSource(receiver, Arc::clone(&asks)), Arc::new(Inbox::in_memory()), LIMITS);
        stable_channels::audit::enable_test_capture();
        let started = tokio::time::Instant::now();
        // Lookups work again after 150 s; passes run at 0, 1, 3, 7, 15, 31, 63, 123 and 183 s.
        let recover = async {
            tokio::time::sleep(Duration::from_secs(150)).await;
            ldk.payment_lookup_failures.store(0, Ordering::SeqCst);
        };
        let (handled, ()) = tokio::join!(serve_until_handled(&mut events, &active, &asks, 1, sender, &manager, &db, &ldk, &mut health), recover);
        let waited = handled - started;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let names: Vec<&str> = rows.iter().map(|(name, _)| name.as_str()).collect();
        let passes = Duration::from_secs(1 + 2 + 4 + 8 + 16 + 32 + 60 + 60);
        assert!(waited >= passes && waited < passes + Duration::from_secs(1), "{waited:?} {names:?}");
        assert_eq!(names.iter().filter(|name| **name == "RECONCILIATION_RESULT").count(), 9);
        let named = rows
            .iter()
            .filter(|(name, data)| name == "RECONCILIATION_SCOPE_FAILED" && data["error"].as_str().is_some_and(|error| error.contains("sync-2")))
            .count();
        assert_eq!(named, 8, "each failed pass names the payment it could not settle");
        let last_pass = rows.iter().rposition(|(name, _)| name == "RECONCILIATION_RESULT").unwrap();
        let handled = rows
            .iter()
            .position(|(name, data)| name == "PAYMENT_CLAIMABLE" && data["payment_id"] == "buffered")
            .expect("the event buffered meanwhile is still handled");
        assert!(last_pass < handled);
    }

    #[tokio::test]
    async fn channel_openings_and_failed_opens_share_the_peers_daily_limit() {
        use crate::record_limits::NEVER_USABLE_RECORDS_PER_PEER;
        use crate::stable_manager::tests::{make_manager, FakeLdkServer, AUDIT_TEST_GUARD, COUNTERPARTY_HEX};
        use ldk_server_client::ldk_server_grpc::events::ChannelStateChanged;
        let _guard = AUDIT_TEST_GUARD.lock().unwrap();
        let mut mgr = make_manager();
        let dir = tempfile::tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        let ldk = FakeLdkServer::new(vec![]);
        stable_channels::audit::enable_test_capture();
        for n in 0..NEVER_USABLE_RECORDS_PER_PEER + 1 {
            let state = if n % 2 == 0 { ChannelState::Pending } else { ChannelState::OpenFailed };
            let event = ChannelStateChanged {
                channel_id: format!("{n:064x}"),
                user_channel_id: (u128::from(n) * 1_000_003 + 274_877_906_944).to_string(),
                counterparty_node_id: Some(COUNTERPARTY_HEX.to_string()),
                state: state as i32,
                funding_txo: Some(format!("{}:0", "ab".repeat(32))),
                ..Default::default()
            };
            dispatch_event(Some(EventVariant::ChannelStateChanged(event)), &mut mgr, &db, &ldk, 100_000.0, None).await;
        }
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let recorded = events.iter().filter(|(name, _)| name == "CHANNEL_PENDING" || name == "CHANNEL_OPEN_FAILED").count();
        assert_eq!(recorded, NEVER_USABLE_RECORDS_PER_PEER as usize);
    }

    #[tokio::test]
    async fn aborted_reader_is_not_reported_healthy() {
        let (_sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (mut reader, mut events, active) = buffer_events_with_health(TestSource(receiver), Arc::new(Inbox::in_memory()), LIMITS);
        tokio::time::timeout(Duration::from_secs(1), async {
            while !active.load(Ordering::Acquire) { tokio::task::yield_now().await; }
        }).await.unwrap();
        reader.abort_all();
        assert!(reader.join_next().await.unwrap().unwrap_err().is_cancelled());
        assert!(!active.load(Ordering::Acquire));
        assert!(events.recv().await.is_none(), "an aborted reader counts as ended");
    }

    #[tokio::test]
    async fn a_stream_error_marks_the_reader_unhealthy_and_leaves_its_events_saved() {
        use ldk_server_client::error::{LdkServerError, LdkServerErrorCode};
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (mut reader, mut events, active) = buffer_events_with_health(TestSource(receiver), Arc::new(Inbox::in_memory()), LIMITS);
        sender.send(Ok(EventEnvelope::default())).unwrap();
        sender.send(Err(LdkServerError::new(
            LdkServerErrorCode::InternalServerError, "stream failed during backfill",
        ))).unwrap();
        reader.join_next().await.unwrap().unwrap();
        assert!(!active.load(Ordering::Acquire));
        assert_eq!(events.inbox().held().unwrap(), (1, 0), "the event read before the error is saved");
        assert!(events.recv().await.is_none(), "the error itself isn't saved, and the ended reader hands out nothing");
        assert!(!events.is_empty().await);
    }

    #[tokio::test]
    async fn heartbeat_is_delayed_and_skips_catchup_bursts() {
        let period = Duration::from_millis(20);
        let started = tokio::time::Instant::now();
        let mut heartbeat = health_interval(period);
        // No immediate tick that could write on every fresh event-loop iteration.
        assert!(heartbeat.tick().await >= started + period);
        tokio::time::sleep(period * 5).await;
        let after_delay = tokio::time::Instant::now();
        heartbeat.tick().await;
        let next = heartbeat.tick().await;
        assert!(next > after_delay,
            "a delayed handler must skip stale heartbeat deadlines rather than burst writes");
    }

    #[test]
    fn claimable_full_fields_no_uid() {
        let d = claimable_audit_data(Some("abc123"), Some(150_000), false);
        assert_eq!(d["payment_id"], "abc123");
        assert_eq!(d["amount_msat"], 150_000u64);
        assert_eq!(d["has_custom_records"], false);
        assert!(d.get("user_channel_id").is_none());
    }

    #[test]
    fn claimable_omits_absent_amount() {
        let d = claimable_audit_data(Some("abc123"), None, false);
        assert!(d.get("amount_msat").is_none());
        assert_eq!(d["payment_id"], "abc123");
    }

    #[test]
    fn failure_reason_decodes_ldk_variants_and_keeps_unknown_numbers() {
        use ldk_server_client::ldk_server_grpc::events::PaymentFailureReason;
        assert_eq!(
            payment_failure_reason_name(Some(PaymentFailureReason::RouteNotFound as i32)).as_deref(),
            Some("ROUTE_NOT_FOUND")
        );
        assert_eq!(
            payment_failure_reason_name(Some(PaymentFailureReason::RecipientRejected as i32)).as_deref(),
            Some("RECIPIENT_REJECTED")
        );
        assert_eq!(payment_failure_reason_name(Some(99)).as_deref(), Some("UNKNOWN(99)"));
        assert_eq!(payment_failure_reason_name(None), None);
    }

    #[test]
    fn connected_row_names_the_ldk_server_build_and_whether_it_matches_the_pin() {
        let d = connected_audit_data(Some("event-stream-gap-1"), Some("0.1.0 (d7e7a2e708664af922c53c786ad6a5df622f5dd8)"));
        assert_eq!(d["correlation_id"], "event-stream-gap-1");
        assert_eq!(d["ldk_server_version"], "0.1.0 (d7e7a2e708664af922c53c786ad6a5df622f5dd8)");
        assert_eq!(d["expected_ldk_server_rev"], PINNED_LDK_SERVER_REV);
        assert_eq!(d["ldk_server_matches_pin"], true);
        assert_eq!(connected_audit_data(None, Some("0.1.0 (aa2d60f51ebacc7edd5dbdfb90b53a9c73ee0bd3)"))["ldk_server_matches_pin"], false);
        let unreported = connected_audit_data(None, Some(""));
        assert!(unreported["ldk_server_version"].is_null());
        assert!(unreported["ldk_server_matches_pin"].is_null());
    }

    #[test]
    fn every_ldk_server_pin_names_the_same_rev() {
        // The hex rev that follows `marker` on the first line starting with `line_start`, or "" if there is none.
        let rev_in = |text: &str, line_start: &str, marker: &str| -> String {
            text.lines()
                .map(str::trim_start)
                .find(|line| line.starts_with(line_start))
                .and_then(|line| line.split(marker).nth(1))
                .map(|rest| rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect())
                .unwrap_or_default()
        };
        let client = rev_in(include_str!("../Cargo.toml"), "ldk-server-client", "rev = \"");
        assert!(client.starts_with(PINNED_LDK_SERVER_REV), "update PINNED_LDK_SERVER_REV with the ldk-server-client pin");
        let grpc = rev_in(include_str!("../../sc-rest-client/Cargo.toml"), "ldk-server-grpc", "rev = \"");
        assert_eq!(grpc, client, "sc-rest-client's ldk-server-grpc must be pinned to the ldk-server-client rev");
        let image = rev_in(include_str!("../../../umbrel/docker/Dockerfile.ldk-server"), "&& git checkout", "git checkout ");
        assert_eq!(image, client, "Dockerfile.ldk-server must build the ldk-server-client rev");
    }

    #[test]
    fn claimable_reflects_custom_records_and_omits_absent_id() {
        let d = claimable_audit_data(None, None, true);
        assert_eq!(d["has_custom_records"], true);
        assert!(d.get("payment_id").is_none());
    }
}
