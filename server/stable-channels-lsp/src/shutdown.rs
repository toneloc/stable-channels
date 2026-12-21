//! Graceful stop: on SIGTERM or SIGINT the daemon refuses new requests, starts no new event, tick or send, lets work in progress finish, and exits within a budget.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::sync::{watch, Mutex, MutexGuard};
use tokio::task::JoinSet;
use tokio::time::{timeout_at, Instant};

/// How long a stop waits from the signal for requests, workers and the manager lock; under Umbrel's one-minute stop grace.
pub(crate) const SHUTDOWN_BUDGET: Duration = Duration::from_secs(45);

/// Set once the daemon is asked to stop; every clone sees it, with the requests a handler is answering and whether a REST server is still to be drained.
#[derive(Clone)]
pub struct Shutdown {
    stop: Arc<watch::Sender<bool>>,
    answering: Arc<watch::Sender<usize>>,
    serving: Arc<watch::Sender<bool>>,
}

impl Default for Shutdown {
    fn default() -> Self {
        Self {
            stop: Arc::new(watch::channel(false).0),
            answering: Arc::new(watch::channel(0).0),
            serving: Arc::new(watch::channel(false).0),
        }
    }
}

impl Shutdown {
    /// Ask every loop to stop at its next idle wait.
    pub(crate) fn begin(&self) {
        self.stop.send_replace(true);
    }

    pub(crate) fn is_stopping(&self) -> bool {
        *self.stop.borrow()
    }

    /// Returns once a stop is asked for.
    pub(crate) async fn stopped(&self) {
        let mut stop = self.stop.subscribe();
        // The sender lives as long as self, so this returns only on a stop.
        let _ = stop.wait_for(|stopping| *stopping).await;
    }

    /// A REST server is running, so a stop keeps reading events until it has drained it.
    pub(crate) fn serving_http(&self) {
        self.serving.send_replace(true);
    }

    /// The stop has drained the REST server, so the event reader may end.
    pub(crate) fn http_drained(&self) {
        self.serving.send_replace(false);
    }

    /// Returns once a stop is asked for and any REST server has drained, so events are still read while its requests finish, as they can make payments.
    pub(crate) async fn reading_ends(&self) {
        self.stopped().await;
        let mut serving = self.serving.subscribe();
        let _ = serving.wait_for(|serving| !*serving).await;
    }

    /// A request handed to a handler, counted until it is answered.
    fn answering(&self) -> Answering {
        self.answering.send_modify(|count| *count += 1);
        Answering(Arc::clone(&self.answering))
    }

    /// Returns once no handler is answering a request.
    async fn answered(&self) {
        let mut answering = self.answering.subscribe();
        let _ = answering.wait_for(|count| *count == 0).await;
    }

    /// An idle wait that a stop ends early; None when the stop came first. Never wrap work that writes or sends in this.
    pub(crate) async fn idle<T>(&self, wait: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            () = self.stopped() => None,
            done = wait => Some(done),
        }
    }

    /// Sleep unless a stop comes first; false when it did.
    pub(crate) async fn sleep(&self, duration: Duration) -> bool {
        self.idle(tokio::time::sleep(duration)).await.is_some()
    }
}

/// One request a handler is answering.
struct Answering(Arc<watch::Sender<usize>>);

impl Drop for Answering {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

/// SIGTERM and SIGINT, listened for before the workers start, so neither kills the daemon part-way through their work.
pub(crate) struct Signals {
    term: Signal,
    int: Signal,
}

impl Signals {
    pub(crate) fn listen() -> std::io::Result<Self> {
        Ok(Self { term: signal(SignalKind::terminate())?, int: signal(SignalKind::interrupt())? })
    }

    /// The name of the next stop signal.
    pub(crate) async fn recv(&mut self) -> &'static str {
        tokio::select! {
            _ = self.term.recv() => "SIGTERM",
            _ = self.int.recv() => "SIGINT",
        }
    }

    /// What starting the workers takes, so none can start before both signals are caught.
    pub(crate) fn listening(&self) -> Listening {
        Listening(())
    }
}

/// Proof that SIGTERM and SIGINT are already caught.
pub(crate) struct Listening(());

#[cfg(test)]
impl Listening {
    /// Tests start workers without catching the signals, which would change how the whole test process takes them.
    pub(crate) fn in_tests() -> Self {
        Listening(())
    }
}

/// How a stop ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    /// Requests, workers and the manager lock all finished within the budget.
    Clean,
    /// Everything finished within the budget, but not cleanly: the REST server had ended with an error, which may have cut requests in progress, or this many workers had ended with a panic.
    Failed { http: bool, workers: usize },
    /// The budget ran out while these steps were still running.
    BudgetExceeded(Vec<&'static str>),
}

/// Longest a request's body may take to arrive once its headers have.
pub(crate) const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// How long, within the budget, the stop lets connections send answers already given and close by themselves before it closes them.
pub(crate) const ANSWER_WRITE_GRACE: Duration = Duration::from_secs(2);

/// Every route's body cap plus one byte: what a body over the cap is replaced with, so each route refuses it as it would the real one.
static OVER_THE_CAP: [u8; crate::auth::MAX_AUTH_BODY_BYTES + 1] = [0; crate::auth::MAX_AUTH_BODY_BYTES + 1];

/// Read each request's body, then answer it with 503 and close its connection if a stop was asked for, whatever state the connection was in; otherwise the stop waits for its handler.
pub(crate) async fn refuse_once_stopping(
    axum::extract::State(stop): axum::extract::State<Shutdown>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    admit(stop, request, next, BODY_READ_TIMEOUT).await
}

/// Read the whole body within `body_read`, then count the request as answered by a handler until it is; one still arriving holds no stop up.
pub(crate) async fn admit(stop: Shutdown, request: axum::extract::Request, next: axum::middleware::Next, body_read: Duration) -> axum::response::Response {
    use axum::response::IntoResponse;
    let (parts, body) = request.into_parts();
    let declared = parts.headers.get(axum::http::header::CONTENT_LENGTH).and_then(|value| value.to_str().ok());
    let over_the_cap = || axum::body::Body::from(axum::body::Bytes::from_static(&OVER_THE_CAP));
    let body = if crate::auth::declared_length_exceeds(declared, crate::auth::MAX_AUTH_BODY_BYTES) {
        over_the_cap()
    } else {
        // A stop doesn't end this read: the request isn't counted yet, so the stop closes its connection.
        match tokio::time::timeout(body_read, axum::body::to_bytes(body, crate::auth::MAX_AUTH_BODY_BYTES + 1)).await {
            Err(_) => return (axum::http::StatusCode::REQUEST_TIMEOUT, [(axum::http::header::CONNECTION, "close")], "request body too slow").into_response(),
            Ok(Ok(bytes)) => axum::body::Body::from(bytes),
            // Too long, or cut off: refused as an over-cap body would be.
            Ok(Err(_)) => over_the_cap(),
        }
    };
    // Counted before the stop is checked, so a stop either waits for this request or it is refused.
    let _answering = stop.answering();
    if stop.is_stopping() {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, [(axum::http::header::CONNECTION, "close")], "stopping").into_response();
    }
    next.run(axum::extract::Request::from_parts(parts, body)).await
}

/// After a stop is asked for: drain HTTP, then wait for the workers, then take the manager lock, all by `deadline`; `server` ends with the REST server, true when it ended without an error. The lock comes back held so nothing runs under it before the exit.
pub(crate) async fn drain<'a, M>(
    deadline: Instant,
    http: &axum_server::Handle,
    stop: &Shutdown,
    server: impl Future<Output = bool>,
    workers: &mut JoinSet<()>,
    manager: &'a Mutex<M>,
) -> (Stop, Option<MutexGuard<'a, M>>) {
    // New connections are refused and requests a handler is answering finish; the refund route takes no manager lock, so only this covers it. No timer of its own, so a request cut at the deadline is reported as cut.
    http.graceful_shutdown(None);
    let mut server = std::pin::pin!(server);
    let drained = async {
        timeout_at(deadline, stop.answered()).await?;
        // Answers given may not be written yet, as an HTTP/2 one is written by its connection's task after the handler returns: the server first gets a moment to send them and close by itself.
        if let Ok(served) = timeout_at(deadline.min(Instant::now() + ANSWER_WRITE_GRACE), server.as_mut()).await {
            return Ok(served);
        }
        // Then every connection left, idle or still sending a request, is closed, so none can hold the stop.
        http.shutdown();
        timeout_at(deadline, server).await
    }
    .await;
    // Events were read while requests finished; the event reader may end now.
    stop.http_drained();
    let Ok(served) = drained else {
        return (Stop::BudgetExceeded(still_running(true, workers, manager)), None);
    };
    // Each worker ends at its next idle wait once the work in hand is done; the event loop first saves every event it read.
    let joined = timeout_at(deadline, async {
        let mut failed = 0;
        while let Some(ended) = workers.join_next().await {
            if let Err(error) = ended {
                tracing::error!("a worker had ended with an error: {}", error);
                failed += 1;
            }
        }
        failed
    })
    .await;
    let Ok(failed) = joined else {
        return (Stop::BudgetExceeded(still_running(false, workers, manager)), None);
    };
    // Anything else under the manager lock, such as the startup load or the observability pass, finishes before it is taken.
    match timeout_at(deadline, manager.lock()).await {
        Ok(held) if served && failed == 0 => (Stop::Clean, Some(held)),
        Ok(held) => (Stop::Failed { http: !served, workers: failed }, Some(held)),
        Err(_) => (Stop::BudgetExceeded(vec!["manager lock"]), None),
    }
}

/// Every step still running when the budget ran out, from the one that timed out on.
fn still_running<M>(http: bool, workers: &mut JoinSet<()>, manager: &Mutex<M>) -> Vec<&'static str> {
    while workers.try_join_next().is_some() {}
    [(http, "http requests"), (!workers.is_empty(), "workers"), (manager.try_lock().is_err(), "manager lock")]
        .into_iter()
        .filter_map(|(running, step)| running.then_some(step))
        .collect()
}

/// Log how the stop ended and give the exit code: 0 when clean, 1 when work was cut off, the REST server had failed or a worker had panicked.
pub(crate) fn exit_code(stop: &Stop, since_signal: Duration) -> i32 {
    match stop {
        Stop::Clean => {
            tracing::info!("stopped cleanly after {:?}", since_signal);
            0
        },
        Stop::Failed { http, workers } => {
            if *http {
                tracing::error!("stopped after {:?}, but the REST server had ended with an error, so requests in progress may have been cut", since_signal);
            }
            if *workers > 0 {
                tracing::error!("stopped after {:?}, but {} worker(s) had ended with a panic", since_signal, workers);
            }
            1
        },
        Stop::BudgetExceeded(running) => {
            tracing::warn!("SHUTDOWN_BUDGET_EXCEEDED: {} still running after {:?}; exiting anyway", running.join(", "), since_signal);
            1
        },
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Set in the process a test runs itself in, when it changes something the whole process shares.
    const OWN_PROCESS: &str = "SC_LSP_TEST_OWN_PROCESS";

    /// How long a test run in its own process may take before it is killed and failed.
    const OWN_PROCESS_LIMIT: Duration = Duration::from_secs(120);

    /// How long a drain test may run in real time, so a deadline that no longer bounds a step fails the test instead of hanging it.
    const LIMIT: Duration = Duration::from_secs(30);

    /// Fail a test body still running after `limit` of real time; unlike a timeout it also fires when a broken stop spins and the paused clock never moves.
    pub(crate) async fn within_real_time<T>(limit: Duration, body: impl Future<Output = T>) -> T {
        let (expired, expiry) = tokio::sync::oneshot::channel::<()>();
        // A plain thread, as a blocking task would hold the paused clock still.
        std::thread::spawn(move || {
            std::thread::sleep(limit);
            let _ = expired.send(());
        });
        // The expiry is polled first, as a body that spins uses up each turn's budget and would leave it never ready.
        tokio::select! {
            biased;
            _ = expiry => panic!("still running after {limit:?} of real time"),
            done = body => done,
        }
    }

    /// Run the named test alone in a new process and check that it passed in time; true only inside that process, where the test does its work.
    pub(crate) fn in_own_process(name: &str) -> bool {
        if std::env::var_os(OWN_PROCESS).is_some() {
            return true;
        }
        let (status, printed) = run_in_own_process(name, "1");
        assert!(status.success() && printed.contains("1 passed"), "{printed}");
        false
    }

    /// The case a test started this process for with `exit_in_own_process`; None in the test run itself.
    pub(crate) fn own_process_case() -> Option<String> {
        std::env::var(OWN_PROCESS).ok()
    }

    /// Run the named test alone in a new process for `case`, where it ends the process itself, and give the code it exited with and what it printed.
    pub(crate) fn exit_in_own_process(name: &str, case: &str) -> (Option<i32>, String) {
        let (status, printed) = run_in_own_process(name, case);
        (status.code(), printed)
    }

    /// Run the named test alone in a new process, killing it after the limit.
    fn run_in_own_process(name: &str, case: &str) -> (std::process::ExitStatus, String) {
        let dir = tempfile::tempdir().unwrap();
        let printed = dir.path().join("printed");
        let file = std::fs::File::create(&printed).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--nocapture", "--test-threads=1"])
            .env(OWN_PROCESS, case)
            .stdout(file.try_clone().unwrap())
            .stderr(file)
            .spawn()
            .unwrap();
        let started = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if started.elapsed() > OWN_PROCESS_LIMIT {
                child.kill().unwrap();
                child.wait().unwrap();
                break None;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let printed = std::fs::read_to_string(&printed).unwrap();
        let status = status.unwrap_or_else(|| panic!("{name} still running after {OWN_PROCESS_LIMIT:?}; killed it:\n{printed}"));
        (status, printed)
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_ends_idle_waits_and_every_clone_sees_it() {
        let stop = Shutdown::default();
        assert_eq!(stop.idle(async { 7 }).await, Some(7));
        assert!(stop.sleep(Duration::from_secs(1)).await, "a wait with no stop runs out");
        let asking = stop.clone();
        let start = Instant::now();
        let ((), slept) = tokio::join!(
            async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                asking.begin();
            },
            tokio::time::timeout(Duration::from_secs(3_600), stop.sleep(Duration::from_secs(600))),
        );
        assert!(!slept.expect("the wait ends"));
        assert_eq!(start.elapsed(), Duration::from_millis(500), "the wait ends when the stop comes");
        assert!(stop.is_stopping());
        for _ in 0..64 {
            assert_eq!(stop.idle(async { 7 }).await, None, "once stopping, even a ready wait gives way, every time");
        }
        tokio::time::timeout(Duration::from_secs(1), stop.stopped()).await.expect("a stop already asked for is seen at once");
    }

    #[test]
    fn sigterm_and_sigint_are_caught_and_named() {
        // Listening changes how the whole process takes these signals, so it runs in its own.
        if !in_own_process("shutdown::tests::sigterm_and_sigint_are_caught_and_named") {
            return;
        }
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let mut signals = Signals::listen().unwrap();
            for (flag, name) in [("-TERM", "SIGTERM"), ("-INT", "SIGINT")] {
                let sent = std::process::Command::new("kill").args([flag, &std::process::id().to_string()]).status().unwrap();
                assert!(sent.success());
                let caught = tokio::time::timeout(Duration::from_secs(5), signals.recv()).await.expect("the signal arrives");
                assert_eq!(caught, name);
            }
        });
    }

    #[tokio::test(start_paused = true)]
    async fn the_stop_waits_for_workers_then_takes_the_lock() {
        let manager = Arc::new(Mutex::new(()));
        let mut workers = JoinSet::new();
        workers.spawn(tokio::time::sleep(Duration::from_secs(10)));
        // Work outside the workers, such as the startup load, holds the lock a while longer.
        let load = Arc::clone(&manager).lock_owned().await;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(20)).await;
            drop(load);
        });
        let start = Instant::now();
        let (stop, held) = within_real_time(LIMIT, drain(start + SHUTDOWN_BUDGET, &axum_server::Handle::new(), &Shutdown::default(), async { true }, &mut workers, &manager)).await;
        assert_eq!(stop, Stop::Clean);
        assert_eq!(start.elapsed(), Duration::from_secs(20), "it waited for the worker, then for the lock");
        assert!(held.is_some() && manager.try_lock().is_err(), "the lock comes back held");
        assert_eq!(exit_code(&stop, start.elapsed()), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn the_stop_gives_up_on_work_still_running_when_the_budget_runs_out() {
        let manager = Mutex::new(());
        let mut workers = JoinSet::new();
        workers.spawn(std::future::pending::<()>());
        let start = Instant::now();
        let (stop, held) = within_real_time(LIMIT, drain(start + SHUTDOWN_BUDGET, &axum_server::Handle::new(), &Shutdown::default(), async { true }, &mut workers, &manager)).await;
        assert_eq!(stop, Stop::BudgetExceeded(vec!["workers"]));
        assert_eq!(start.elapsed(), SHUTDOWN_BUDGET);
        assert!(held.is_none());
        assert_eq!(exit_code(&stop, start.elapsed()), 1);

        // The lock held by work outside the workers is waited for up to the same deadline.
        let holder = manager.lock().await;
        let start = Instant::now();
        let (http, mut idle, no_server) = (axum_server::Handle::new(), JoinSet::new(), Shutdown::default());
        let draining = drain(start + SHUTDOWN_BUDGET, &http, &no_server, async { true }, &mut idle, &manager);
        let (stop, held) = within_real_time(LIMIT, draining).await;
        assert_eq!(stop, Stop::BudgetExceeded(vec!["manager lock"]));
        assert_eq!(start.elapsed(), SHUTDOWN_BUDGET);
        assert!(held.is_none());
        drop(holder);

        // HTTP requests still running count against it too, and the exit names every step still running then.
        let holder = manager.lock().await;
        let mut busy = JoinSet::new();
        busy.spawn(std::future::pending::<()>());
        let start = Instant::now();
        let (stop, _) = within_real_time(LIMIT, drain(start + SHUTDOWN_BUDGET, &axum_server::Handle::new(), &Shutdown::default(), std::future::pending(), &mut busy, &manager)).await;
        assert_eq!(stop, Stop::BudgetExceeded(vec!["http requests", "workers", "manager lock"]));
        assert_eq!(start.elapsed(), SHUTDOWN_BUDGET);
        drop(holder);
        let (stop, _) = within_real_time(LIMIT, drain(Instant::now() + SHUTDOWN_BUDGET, &axum_server::Handle::new(), &Shutdown::default(), std::future::pending(), &mut JoinSet::new(), &manager)).await;
        assert_eq!(stop, Stop::BudgetExceeded(vec!["http requests"]));
    }

    #[tokio::test(start_paused = true)]
    async fn the_wait_for_answers_to_be_written_ends_with_the_budget() {
        let manager = Mutex::new(());
        let start = Instant::now();
        let budget = ANSWER_WRITE_GRACE / 2;
        let (stop, held) = within_real_time(LIMIT, drain(start + budget, &axum_server::Handle::new(), &Shutdown::default(), std::future::pending(), &mut JoinSet::new(), &manager)).await;
        assert_eq!(stop, Stop::BudgetExceeded(vec!["http requests"]));
        assert_eq!(start.elapsed(), budget, "the grace is cut to what is left of the budget");
        assert!(held.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_worker_that_panicked_makes_the_stop_unclean() {
        let manager = Mutex::new(());
        let mut workers = JoinSet::new();
        workers.spawn(async { panic!("a bug in a worker") });
        workers.spawn(async {});
        let start = Instant::now();
        let (stop, held) = within_real_time(LIMIT, drain(start + SHUTDOWN_BUDGET, &axum_server::Handle::new(), &Shutdown::default(), async { true }, &mut workers, &manager)).await;
        assert_eq!(stop, Stop::Failed { http: false, workers: 1 });
        assert!(held.is_some(), "the lock is still taken, so nothing runs under it before the exit");
        assert_eq!(exit_code(&stop, start.elapsed()), 1, "a panic is not a clean stop");
    }

    #[tokio::test(start_paused = true)]
    async fn a_rest_server_that_failed_while_stopping_makes_the_stop_unclean() {
        let manager = Mutex::new(());
        let mut workers = JoinSet::new();
        workers.spawn(async {});
        let start = Instant::now();
        // The server ended with an error, so requests still in progress may have been cut.
        let (stop, held) = within_real_time(LIMIT, drain(start + SHUTDOWN_BUDGET, &axum_server::Handle::new(), &Shutdown::default(), async { false }, &mut workers, &manager)).await;
        assert_eq!(stop, Stop::Failed { http: true, workers: 0 });
        assert!(workers.is_empty(), "the workers are still waited for");
        assert!(held.is_some(), "the lock is still taken, so nothing runs under it before the exit");
        assert_eq!(exit_code(&stop, start.elapsed()), 1, "a failed server is not a clean stop");
    }

    /// A plain-HTTP server for `router` behind the stop's request layer, as the daemon's routes are.
    async fn serve_through_the_layer(router: axum::Router, stop: &Shutdown) -> (axum_server::Handle, tokio::task::JoinHandle<std::io::Result<()>>, std::net::SocketAddr) {
        let http = axum_server::Handle::new();
        let app = router.layer(axum::middleware::from_fn_with_state(stop.clone(), refuse_once_stopping));
        let server = tokio::spawn(axum_server::bind("127.0.0.1:0".parse().unwrap()).handle(http.clone()).serve(app.into_make_service()));
        let address = http.listening().await.unwrap();
        (http, server, address)
    }

    /// Everything the server sends on `stream` until it closes it.
    async fn until_closed(stream: &mut tokio::net::TcpStream) -> String {
        let mut sent = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut sent)).await.expect("the server closes the connection");
        String::from_utf8_lossy(&sent).into_owned()
    }

    #[tokio::test]
    async fn connections_idle_or_still_sending_a_request_at_the_stop_are_closed_and_the_stop_is_clean() {
        let stop = Shutdown::default();
        let ok = axum::routing::any(|| async { "ok" });
        let (http, server, address) = serve_through_the_layer(axum::Router::new().route("/ok", ok), &stop).await;
        // Half a request head.
        let mut half_head = tokio::net::TcpStream::connect(address).await.unwrap();
        half_head.write_all(b"GET /ok HTTP/1.1\r\nHost: lsp\r\n").await.unwrap();
        // A whole head and part of its body.
        let mut half_body = tokio::net::TcpStream::connect(address).await.unwrap();
        half_body.write_all(b"POST /ok HTTP/1.1\r\nHost: lsp\r\nContent-Length: 10\r\n\r\nabc").await.unwrap();
        // An idle HTTP/2 connection whose client no longer answers, so the server's goodbye ping is never acknowledged.
        let mut silent_h2 = tokio::net::TcpStream::connect(address).await.unwrap();
        silent_h2.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\x00\x00\x00\x04\x00\x00\x00\x00\x00").await.unwrap();
        // An idle HTTP/1 keep-alive connection after one answer.
        let mut kept_alive = tokio::net::TcpStream::connect(address).await.unwrap();
        kept_alive.write_all(b"GET /ok HTTP/1.1\r\nHost: lsp\r\n\r\n").await.unwrap();
        within_real_time(LIMIT, async {
            let mut first = Vec::new();
            while !first.ends_with(b"\r\n\r\nok") {
                let mut more = [0u8; 1024];
                let read = kept_alive.read(&mut more).await.unwrap();
                assert!(read > 0, "answered and kept open");
                first.extend_from_slice(&more[..read]);
            }
        })
        .await;
        within_real_time(LIMIT, async {
            while http.connection_count() < 4 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        // Time for the server to read what each sent; if it hasn't, these are closed at the stop's first step and the check below proves nothing new.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let manager = Mutex::new(());
        let served = async { server.await.unwrap().is_ok() };
        stop.begin();
        let start = Instant::now();
        // Had any of them held the stop, it would wait for the 45 s budget and fail this limit.
        let (outcome, held) = within_real_time(Duration::from_secs(10), drain(start + SHUTDOWN_BUDGET, &http, &stop, served, &mut JoinSet::new(), &manager)).await;
        assert_eq!(outcome, Stop::Clean);
        assert!(held.is_some());
        assert!(start.elapsed() < Duration::from_secs(5), "none held the stop: {:?}", start.elapsed());
        assert_eq!(exit_code(&outcome, start.elapsed()), 0);
        for (name, stream) in [("half a head", &mut half_head), ("half a body", &mut half_body), ("kept alive", &mut kept_alive)] {
            let answer = until_closed(stream).await;
            assert!(answer.is_empty() || answer.starts_with("HTTP/1.1 503"), "{name}: {answer}");
        }
        until_closed(&mut silent_h2).await;
    }

    #[tokio::test]
    async fn an_http2_answer_given_during_the_drain_is_sent_before_its_connection_closes() {
        let (began, mut beginning) = tokio::sync::mpsc::unbounded_channel::<()>();
        let release = Arc::new(tokio::sync::Notify::new());
        let route = {
            let release = Arc::clone(&release);
            axum::routing::get(move || async move {
                began.send(()).unwrap();
                release.notified().await;
                "done"
            })
        };
        let stop = Shutdown::default();
        let (http, server, address) = serve_through_the_layer(axum::Router::new().route("/slow", route), &stop).await;
        let (client, connection) = h2::client::handshake(tokio::net::TcpStream::connect(address).await.unwrap()).await.unwrap();
        tokio::spawn(connection);
        let mut client = client.ready().await.unwrap();
        let (answer, _) = client.send_request(axum::http::Request::get(format!("http://{address}/slow")).body(()).unwrap(), true).unwrap();
        tokio::time::timeout(Duration::from_secs(10), beginning.recv()).await.expect("the request reaches its handler").unwrap();
        stop.begin();
        // On a task of its own, as in the daemon, so it can run between the handler's answer and its connection's write of it.
        let draining = tokio::spawn({
            let (http, stop) = (http.clone(), stop.clone());
            async move {
                let manager = Mutex::new(());
                let start = Instant::now();
                let (outcome, held) = drain(start + SHUTDOWN_BUDGET, &http, &stop, async { server.await.unwrap().is_ok() }, &mut JoinSet::new(), &manager).await;
                (outcome, held.is_some(), start.elapsed())
            }
        });
        // Time for the drain to wait on the handler and for the client to answer the server's goodbye ping.
        tokio::time::sleep(Duration::from_millis(200)).await;
        release.notify_one();
        let answer = within_real_time(LIMIT, async {
            let mut body = answer.await.expect("answered, not cut off").into_body();
            let mut sent = Vec::new();
            while let Some(chunk) = body.data().await {
                sent.extend_from_slice(&chunk.expect("the whole answer"));
            }
            sent
        })
        .await;
        assert_eq!(answer, b"done");
        let (outcome, held, took) = within_real_time(LIMIT, draining).await.unwrap();
        assert_eq!(outcome, Stop::Clean);
        assert!(held);
        assert!(took < Duration::from_secs(5), "well inside the budget: {took:?}");
    }

    #[tokio::test]
    async fn a_request_whose_body_arrives_after_the_stop_is_refused() {
        let stop = Shutdown::default();
        let ok = axum::routing::post(|| async { "ok" });
        let (http, server, address) = serve_through_the_layer(axum::Router::new().route("/ok", ok), &stop).await;
        let mut late = tokio::net::TcpStream::connect(address).await.unwrap();
        late.write_all(b"POST /ok HTTP/1.1\r\nHost: lsp\r\nContent-Length: 6\r\n\r\nabc").await.unwrap();
        within_real_time(LIMIT, async {
            while http.connection_count() < 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        // Time for the server to read the head and start on the body.
        tokio::time::sleep(Duration::from_millis(200)).await;
        stop.begin();
        late.write_all(b"def").await.unwrap();
        let answer = until_closed(&mut late).await;
        assert!(answer.starts_with("HTTP/1.1 503"), "its handler never runs: {answer}");
        http.shutdown();
        let _ = server.await;
    }

    #[tokio::test]
    async fn a_body_that_stalls_is_answered_408_and_a_whole_one_reaches_its_route() {
        let stop = Shutdown::default();
        let echo = axum::routing::post(|body: axum::body::Bytes| async move { format!("{} bytes", body.len()) });
        let http = axum_server::Handle::new();
        let short = |axum::extract::State(stop): axum::extract::State<Shutdown>, request: axum::extract::Request, next: axum::middleware::Next| admit(stop, request, next, Duration::from_millis(300));
        let app = axum::Router::new().route("/echo", echo).layer(axum::middleware::from_fn_with_state(stop.clone(), short));
        let server = tokio::spawn(axum_server::bind("127.0.0.1:0".parse().unwrap()).handle(http.clone()).serve(app.into_make_service()));
        let address = http.listening().await.unwrap();
        let mut stalled = tokio::net::TcpStream::connect(address).await.unwrap();
        stalled.write_all(b"POST /echo HTTP/1.1\r\nHost: lsp\r\nContent-Length: 10\r\n\r\nabc").await.unwrap();
        let answer = until_closed(&mut stalled).await;
        assert!(answer.starts_with("HTTP/1.1 408"), "{answer}");
        let mut whole = tokio::net::TcpStream::connect(address).await.unwrap();
        whole.write_all(b"POST /echo HTTP/1.1\r\nHost: lsp\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc").await.unwrap();
        let answer = until_closed(&mut whole).await;
        assert!(answer.starts_with("HTTP/1.1 200") && answer.ends_with("3 bytes"), "{answer}");
        http.shutdown();
        let _ = server.await;
    }

    #[tokio::test]
    async fn events_are_read_until_the_rest_server_has_drained() {
        let stop = Shutdown::default();
        stop.serving_http();
        stop.begin();
        let manager = Mutex::new(());
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        // The REST server ends only once released.
        let served = async {
            released.await.unwrap();
            true
        };
        let reading = async {
            assert!(tokio::time::timeout(Duration::from_millis(100), stop.reading_ends()).await.is_err(), "events are still read while requests finish");
            release.send(()).unwrap();
            stop.reading_ends().await;
        };
        let (http, mut workers) = (axum_server::Handle::new(), JoinSet::new());
        let ((outcome, _), ()) = within_real_time(LIMIT, async { tokio::join!(drain(Instant::now() + SHUTDOWN_BUDGET, &http, &stop, served, &mut workers, &manager), reading) }).await;
        assert_eq!(outcome, Stop::Clean);
    }

    async fn get(address: std::net::SocketAddr, path: &str) -> std::io::Result<String> {
        let mut stream = tokio::net::TcpStream::connect(address).await?;
        stream.write_all(format!("GET {path} HTTP/1.1\r\nHost: lsp\r\nConnection: close\r\n\r\n").as_bytes()).await?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await?;
        Ok(answer)
    }

    #[tokio::test]
    async fn requests_in_progress_finish_and_new_ones_are_refused_before_the_lock_is_taken() {
        let manager = Arc::new(Mutex::new(()));
        let (began, mut beginning) = tokio::sync::mpsc::unbounded_channel::<()>();
        let release = Arc::new(tokio::sync::Notify::new());
        let answered = Arc::new(AtomicBool::new(false));
        let route = {
            let (release, answered) = (Arc::clone(&release), Arc::clone(&answered));
            // A request that takes no manager lock, as a fee refund doesn't.
            axum::routing::get(move || async move {
                began.send(()).unwrap();
                release.notified().await;
                answered.store(true, Ordering::SeqCst);
                "done"
            })
        };
        let stop = Shutdown::default();
        let (http, server, address) = serve_through_the_layer(axum::Router::new().route("/slow", route), &stop).await;
        let slow = tokio::spawn(get(address, "/slow"));
        tokio::time::timeout(Duration::from_secs(10), beginning.recv()).await.expect("the request reaches its handler").unwrap();

        let served = async {
            server.await.unwrap().unwrap();
            true
        };
        let stopping = async {
            let refused = tokio::time::timeout(Duration::from_secs(5), async {
                while tokio::net::TcpStream::connect(address).await.is_ok() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(refused.is_ok(), "a new request is refused once the stop starts");
            assert!(manager.try_lock().is_ok(), "the lock isn't taken while a request is still in progress");
            release.notify_one();
        };
        let ((stop, held), ()) = tokio::join!(
            async {
                let drained = within_real_time(LIMIT, drain(Instant::now() + SHUTDOWN_BUDGET, &http, &stop, served, &mut JoinSet::new(), &manager)).await;
                assert!(answered.load(Ordering::SeqCst), "the stop waited for the request in progress");
                drained
            },
            stopping,
        );
        assert_eq!(stop, Stop::Clean);
        assert!(held.is_some());
        let answer = slow.await.unwrap().unwrap();
        assert!(answer.starts_with("HTTP/1.1 200") && answer.ends_with("done"), "{answer}");
    }

    #[tokio::test]
    async fn a_request_still_running_at_the_deadline_is_reported_as_cut() {
        let manager = Mutex::new(());
        let (began, mut beginning) = tokio::sync::mpsc::unbounded_channel::<()>();
        let route = axum::routing::get(move || async move {
            began.send(()).unwrap();
            std::future::pending::<()>().await;
            "never"
        });
        let stop = Shutdown::default();
        let (http, server, address) = serve_through_the_layer(axum::Router::new().route("/stuck", route), &stop).await;
        let stuck = tokio::spawn(get(address, "/stuck"));
        tokio::time::timeout(Duration::from_secs(10), beginning.recv()).await.expect("the request arrives").unwrap();
        let served = async {
            let _ = server.await;
            true
        };
        let start = Instant::now();
        let (outcome, held) = within_real_time(LIMIT, drain(start + Duration::from_millis(300), &http, &stop, served, &mut JoinSet::new(), &manager)).await;
        assert_eq!(outcome, Stop::BudgetExceeded(vec!["http requests"]));
        assert!(start.elapsed() >= Duration::from_millis(300));
        assert!(held.is_none());
        assert_eq!(exit_code(&outcome, start.elapsed()), 1, "a cut request is not a clean stop");
        // The server has no stop timer of its own: had it closed the request at the deadline, the stop could have been reported as clean.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!stuck.is_finished(), "the server closed the request itself");
        http.shutdown();
        stuck.abort();
    }
}
