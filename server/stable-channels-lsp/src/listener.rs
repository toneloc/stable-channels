//! Limits on the REST listener: how many connections are open at once, and how long one may stay open with no request.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{ready, Context, Poll};
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::{header::CONNECTION, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Router;
use axum_server::accept::Accept;
use axum_server::tls_rustls::RustlsAcceptor;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, Sleep};
use tokio_rustls::server::TlsStream;

/// What the listener allows; the daemon serves under `LIMITS`.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    /// Connections open at once, those still in a TLS handshake included; one more is closed before its handshake.
    pub(crate) connections: usize,
    /// Longest a connection may take from its handshake to the headers of its first request.
    pub(crate) first_request: Duration,
    /// Longest a connection may then go with no request being handled, counted from when its last request was answered.
    pub(crate) idle: Duration,
    /// Requests one HTTP/2 connection may have open at once; a client is told the number and holds the rest back.
    pub(crate) streams: u32,
}

/// 256 connections is many times what GUIs and the proxies in front of the wallet routes open; a first request gets the 30 s an HTTP/1 header read does; 120 s idle outlasts the 90 s a GUI keeps an unused connection; 32 streams is over twice a GUI's largest burst.
pub(crate) const LIMITS: Limits = Limits { connections: 256, first_request: Duration::from_secs(30), idle: Duration::from_secs(120), streams: 32 };

/// The TLS acceptor under the listener's limits: a connection over the cap is closed unanswered, and one let in is watched for idleness.
#[derive(Clone)]
pub(crate) struct Limited {
    tls: RustlsAcceptor,
    limits: Limits,
    /// One permit for each connection open.
    slots: Arc<Semaphore>,
    /// Connections closed over the cap so far.
    refused: Arc<AtomicU64>,
}

impl Limited {
    /// Connections open now, those still in a TLS handshake included.
    #[cfg(test)]
    fn open(&self) -> usize {
        self.limits.connections - self.slots.available_permits()
    }
}

/// Put `limits` on `server`: the cap and the idle limits on its connections, and the requests an HTTP/2 connection may have open.
pub(crate) fn limit(server: axum_server::Server<RustlsAcceptor>, limits: Limits) -> axum_server::Server<Limited> {
    let slots = Arc::new(Semaphore::new(limits.connections));
    let mut server = server.map(|tls| Limited { tls, limits, slots, refused: Arc::default() });
    server.http_builder().http2().max_concurrent_streams(limits.streams);
    server
}

impl Accept<TcpStream, Router> for Limited {
    type Stream = Watched<TlsStream<TcpStream>>;
    type Service = Router;
    type Future = Pin<Box<dyn Future<Output = io::Result<(Self::Stream, Self::Service)>> + Send>>;

    fn accept(&self, stream: TcpStream, service: Router) -> Self::Future {
        // Taken before any TLS work and never waited for; the handshake holds it, then the connection's stream, so it comes back however the connection ends.
        let Ok(slot) = Arc::clone(&self.slots).try_acquire_owned() else {
            let refused = self.refused.fetch_add(1, Ordering::Relaxed) + 1;
            // Said at each doubling only, so refusals can't fill the log.
            if refused.is_power_of_two() {
                tracing::warn!("{} connections are open, the most allowed; {} more closed unanswered so far", self.limits.connections, refused);
            }
            return Box::pin(std::future::ready(Err(io::Error::other("too many connections"))));
        };
        let (handshake, limits) = (self.tls.accept(stream, service), self.limits);
        Box::pin(async move {
            let (stream, service) = handshake.await?;
            let opened = Instant::now();
            let watch = Arc::new(Watch { usage: Mutex::default(), first_request_by: opened + limits.first_request, idle: limits.idle });
            let timer = Box::pin(tokio::time::sleep_until(opened + limits.first_request.min(limits.idle)));
            let service = handled_on(&watch, service);
            Ok((Watched { inner: stream, watch, timer, closed: false, _slot: slot }, service))
        })
    }
}

/// What a connection's requests and its idle timer both see.
struct Watch {
    usage: Mutex<Usage>,
    /// When a connection that has sent no request yet is closed.
    first_request_by: Instant,
    idle: Duration,
}

#[derive(Default)]
struct Usage {
    /// Requests being handled now.
    handling: usize,
    /// When a request last stopped being handled; None until one has.
    answered: Option<Instant>,
    /// Set once the connection is closed for idleness; no request is handled on it after.
    closed: bool,
}

impl Watch {
    fn usage(&self) -> MutexGuard<'_, Usage> {
        self.usage.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Close the connection if it is idle at `now`, answering None; otherwise answer when to look again.
    fn close_if_idle(&self, now: Instant) -> Option<Instant> {
        let mut usage = self.usage();
        // Never while a request is being handled, however long it takes and however quiet its client is: a close would drop its handler part-way.
        if usage.handling > 0 {
            return Some(now + self.idle);
        }
        // Counted from its last answer, or from its handshake if it has had none: what a client sends short of a request moves neither.
        let idle_at = usage.answered.map_or(self.first_request_by, |answered| answered + self.idle);
        if idle_at > now {
            // Never later than one idle limit from now, which is the soonest a request answered meanwhile leaves the connection idle.
            return Some(idle_at.min(now + self.idle));
        }
        usage.closed = true;
        None
    }
}

/// One request being handled on a connection, which is not idle until it is answered or dropped.
struct Handling(Arc<Watch>);

impl Handling {
    /// None once the connection is closed for idleness.
    fn begin(watch: &Arc<Watch>) -> Option<Self> {
        let mut usage = watch.usage();
        if usage.closed {
            return None;
        }
        usage.handling += 1;
        Some(Self(Arc::clone(watch)))
    }
}

impl Drop for Handling {
    fn drop(&mut self) {
        let mut usage = self.0.usage();
        usage.handling -= 1;
        usage.answered = Some(Instant::now());
    }
}

/// `service` for one connection, with each request counted on `watch` while it is handled; as a fallback it still answers every request itself, so no answer changes.
fn handled_on(watch: &Arc<Watch>, service: Router) -> Router {
    Router::new().fallback_service(service).layer(axum::middleware::from_fn_with_state(Arc::clone(watch), handled))
}

/// Count a request on its connection until it is answered; one that arrives as the connection is closed for idleness is refused before its handler.
async fn handled(State(watch): State<Arc<Watch>>, request: Request, next: Next) -> Response {
    let Some(_handling) = Handling::begin(&watch) else {
        return (StatusCode::SERVICE_UNAVAILABLE, [(CONNECTION, "close")], "connection closing").into_response();
    };
    next.run(request).await
}

/// A connection's stream, closed once the connection is idle; it holds the connection's slot until it is dropped.
pub(crate) struct Watched<S> {
    inner: S,
    watch: Arc<Watch>,
    /// Set no later than the connection could next be idle, and set again only when it fires.
    timer: Pin<Box<Sleep>>,
    closed: bool,
    _slot: OwnedSemaphorePermit,
}

impl<S> Watched<S> {
    /// Ready once the connection is idle past its limit, and from then on.
    fn poll_idle(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        while !self.closed {
            ready!(self.timer.as_mut().poll(cx));
            match self.watch.close_if_idle(Instant::now()) {
                Some(later) => self.timer.as_mut().reset(later),
                None => self.closed = true,
            }
        }
        Poll::Ready(())
    }

    /// What the socket said to a write; one that would wait on an idle connection fails instead, so a client that reads nothing can't hold the close up.
    fn unless_idle<T>(&mut self, cx: &mut Context<'_>, wrote: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
        match wrote {
            Poll::Pending => self.poll_idle(cx).map(|()| Err(io::ErrorKind::TimedOut.into())),
            done => done,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Watched<S> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        // An idle connection reads as ended by its client, so hyper ends it as it would then: it sends what it owes, and TLS says goodbye.
        if this.closed {
            return Poll::Ready(Ok(()));
        }
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Pending => this.poll_idle(cx).map(Ok),
            read => read,
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Watched<S> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let wrote = Pin::new(&mut this.inner).poll_write(cx, buf);
        this.unless_idle(cx, wrote)
    }

    fn poll_write_vectored(self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[io::IoSlice<'_>]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let wrote = Pin::new(&mut this.inner).poll_write_vectored(cx, bufs);
        this.unless_idle(cx, wrote)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let flushed = Pin::new(&mut this.inner).poll_flush(cx);
        this.unless_idle(cx, flushed)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let shut = Pin::new(&mut this.inner).poll_shutdown(cx);
        this.unless_idle(cx, shut)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    use axum::routing::{any, get, post, MethodRouter};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::mpsc;

    use crate::shutdown::tests::within_real_time;
    use crate::shutdown::{self, Shutdown, Stop};
    use crate::tests::tls_connect;

    type Tls = tokio_rustls::client::TlsStream<TcpStream>;

    /// The most real time anything a test waits for may take: an upper bound far above what is needed, never a time to finish by.
    const LIMIT: Duration = Duration::from_secs(30);

    /// Limits no test reaches by accident; each test lowers the one it is about.
    const ROOMY: Limits = Limits { connections: 64, first_request: Duration::from_secs(60), idle: Duration::from_secs(60), streams: 32 };

    /// The TLS handshake time the daemon serves with.
    const HANDSHAKE: Duration = Duration::from_secs(10);

    /// Hyper's own time for an HTTP/1 request's headers, far beyond every wait here so that only the listener's limits close a connection.
    const HEADER_READ: Duration = Duration::from_secs(600);

    /// What an HTTP/2 client sends first, and an empty SETTINGS frame to follow it.
    const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
    const H2_SETTINGS: &[u8] = b"\x00\x00\x00\x04\x00\x00\x00\x00\x00";

    /// An HTTP/2 PING frame, which asks for nothing but its echo.
    const H2_PING: &[u8] = b"\x00\x00\x08\x06\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";

    /// A listener under test, with its acceptor to see how many connections it holds open.
    struct Served {
        http: axum_server::Handle,
        server: tokio::task::JoinHandle<io::Result<()>>,
        address: SocketAddr,
        acceptor: Limited,
        stop: Shutdown,
        _certs: tempfile::TempDir,
    }

    impl Served {
        fn open(&self) -> usize {
            self.acceptor.open()
        }

        /// Stop as the daemon does at a signal; how the stop ended, how long it took, and the acceptor to count what is left open.
        async fn stop(self) -> (Stop, Duration, Limited) {
            let manager = tokio::sync::Mutex::new(());
            let started = Instant::now();
            self.stop.begin();
            let server = crate::served_cleanly(self.server);
            let (outcome, _held) = shutdown::drain(started + shutdown::SHUTDOWN_BUDGET, &self.http, &self.stop, server, &mut tokio::task::JoinSet::new(), &manager).await;
            (outcome, started.elapsed(), self.acceptor)
        }

        async fn end(self) {
            self.http.shutdown();
            let _ = self.server.await;
        }
    }

    /// Serve `router` over TLS as the daemon does, under `limits` and with `handshake` for a TLS handshake.
    async fn serve_with(router: Router, stop: &Shutdown, limits: Limits, handshake: Duration) -> Served {
        let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
        let certs = tempfile::tempdir().unwrap();
        let tls = crate::tls::get_or_generate_tls_config(None, certs.path().to_str().unwrap()).unwrap();
        let config = axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(tls));
        let server = axum_server::bind_rustls("127.0.0.1:0".parse().unwrap(), config).map(|tls| tls.handshake_timeout(handshake));
        let server = limit(server, limits);
        let acceptor = server.get_ref().clone();
        let (http, server) = crate::serve_rest(server, router, stop, HEADER_READ);
        let address = tokio::time::timeout(LIMIT, http.listening()).await.unwrap().unwrap();
        Served { http, server, address, acceptor, stop: stop.clone(), _certs: certs }
    }

    async fn serve(router: Router, limits: Limits) -> Served {
        serve_with(router, &Shutdown::default(), limits, HANDSHAKE).await
    }

    fn ok() -> Router {
        Router::new().route("/ok", get(|| async { "ok" }))
    }

    async fn panics() -> &'static str {
        panic!("a bug in a handler")
    }

    /// Handlers that say when they begin, then wait to be released before they answer "held".
    #[derive(Clone)]
    struct Hold {
        began: mpsc::UnboundedSender<()>,
        release: Arc<Semaphore>,
    }

    impl Hold {
        fn new() -> (Self, mpsc::UnboundedReceiver<()>) {
            let (began, beginning) = mpsc::unbounded_channel();
            (Self { began, release: Arc::new(Semaphore::new(0)) }, beginning)
        }

        fn route(&self) -> MethodRouter {
            let hold = self.clone();
            any(move || async move {
                hold.began.send(()).unwrap();
                hold.release.acquire().await.unwrap().forget();
                "held"
            })
        }

        fn release(&self, handlers: usize) {
            self.release.add_permits(handlers);
        }
    }

    /// Wait for one more held handler to begin.
    async fn begun(beginning: &mut mpsc::UnboundedReceiver<()>) {
        within("a handler begins", beginning.recv()).await.unwrap();
    }

    /// Wait until `met`, failing with `what` if it still isn't at the limit.
    async fn eventually(what: &str, met: impl Fn() -> bool) {
        let waiting = async {
            while !met() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        within(what, waiting).await
    }

    /// `wait`, failing with `what` if it is still going at the limit.
    async fn within<T>(what: &str, wait: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(LIMIT, wait).await.unwrap_or_else(|_| panic!("still waiting after {LIMIT:?}: {what}"))
    }

    /// A new connection's TLS handshake with the listener; an error when the listener closed it unanswered.
    async fn try_connect(address: SocketAddr) -> io::Result<Tls> {
        within("the listener answers a new connection or closes it", async { tls_connect(TcpStream::connect(address).await?).await }).await
    }

    async fn connect(address: SocketAddr) -> Tls {
        try_connect(address).await.expect("a connection under the cap is let in")
    }

    async fn send(stream: &mut Tls, bytes: &[u8]) {
        stream.write_all(bytes).await.unwrap();
        stream.flush().await.unwrap();
    }

    fn get_request(path: &str) -> String {
        format!("GET {path} HTTP/1.1\r\nHost: lsp\r\n\r\n")
    }

    /// One whole HTTP/1.1 answer from `stream`, which stays open; only what came, if the listener closed it first.
    async fn answer(stream: &mut Tls) -> String {
        let reading = async {
            let mut read = Vec::new();
            loop {
                if let Some(head) = read.windows(4).position(|window| window == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&read[..head]).to_ascii_lowercase();
                    let length = headers.lines().find_map(|line| line.strip_prefix("content-length: ")).map_or(0, |length| length.trim().parse::<usize>().unwrap());
                    if read.len() >= head + 4 + length {
                        break;
                    }
                }
                let mut more = [0u8; 4096];
                match stream.read(&mut more).await {
                    Ok(0) | Err(_) => break,
                    Ok(count) => read.extend_from_slice(&more[..count]),
                }
            }
            String::from_utf8_lossy(&read).into_owned()
        };
        within("an answer, or a close", reading).await
    }

    async fn ask(stream: &mut Tls, request: &str) -> String {
        send(stream, request.as_bytes()).await;
        answer(stream).await
    }

    /// Everything the listener sends on `stream` until it closes it, whether it closed with TLS's goodbye, and when the close was seen.
    async fn close_of(stream: &mut (impl AsyncReadExt + Unpin)) -> (String, bool, Instant) {
        let mut sent = Vec::new();
        let ended = within("the listener closes the connection", stream.read_to_end(&mut sent)).await;
        (String::from_utf8_lossy(&sent).into_owned(), ended.is_ok(), Instant::now())
    }

    /// Everything the listener sends on `stream` until it closes it, and when that was seen; a close without TLS's goodbye counts too.
    async fn until_closed(stream: &mut Tls) -> (String, Instant) {
        let (sent, _, closed) = close_of(stream).await;
        (sent, closed)
    }

    type H2Client = h2::client::SendRequest<bytes::Bytes>;

    /// An HTTP/2 client on a new connection, and the task that drives the connection and ends when it does.
    async fn h2_connect(address: SocketAddr) -> (H2Client, tokio::task::JoinHandle<Result<(), h2::Error>>) {
        let (client, connection) = h2::client::handshake(connect(address).await).await.unwrap();
        (client, tokio::spawn(connection))
    }

    /// Ask for `path` over HTTP/2; the status and body of the answer.
    async fn h2_get(client: &H2Client, path: &str) -> Result<(StatusCode, Vec<u8>), h2::Error> {
        let mut client = client.clone().ready().await?;
        let (answer, _) = client.send_request(axum::http::Request::get(format!("https://lsp{path}")).body(()).unwrap(), true)?;
        let answer = answer.await?;
        let status = answer.status();
        let mut body = answer.into_body();
        let mut sent = Vec::new();
        while let Some(chunk) = body.data().await {
            sent.extend_from_slice(&chunk?);
        }
        Ok((status, sent))
    }

    /// An HTTP/2 HEADERS frame that asks for `path` on `stream` and ends the request.
    fn h2_headers(stream: u32, path: &str) -> Vec<u8> {
        // GET and https from the static table, then the path and the authority as plain text.
        let mut fields = vec![0x82, 0x87, 0x04, path.len() as u8];
        fields.extend_from_slice(path.as_bytes());
        fields.extend_from_slice(b"\x01\x03lsp");
        // END_STREAM and END_HEADERS.
        let mut frame = vec![0, 0, fields.len() as u8, 0x1, 0x5];
        frame.extend_from_slice(&stream.to_be_bytes());
        frame.extend_from_slice(&fields);
        frame
    }

    /// The next HTTP/2 frame the listener sends: its type, its stream and its payload.
    async fn h2_frame(stream: &mut Tls) -> (u8, u32, Vec<u8>) {
        let reading = async {
            let mut head = [0u8; 9];
            stream.read_exact(&mut head).await.expect("a frame");
            let mut payload = vec![0u8; u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize];
            stream.read_exact(&mut payload).await.expect("a whole frame");
            (head[3], u32::from_be_bytes([head[5] & 0x7f, head[6], head[7], head[8]]), payload)
        };
        within("the listener sends a frame", reading).await
    }

    /// One slot came back and only one: a new connection is let in, and with the cap full again the next is refused.
    async fn one_slot_back(served: &Served, held: &mut Vec<Tls>, way: &str) {
        let cap = held.len() + 1;
        eventually(&format!("{way}: its slot comes back"), || served.open() == cap - 1).await;
        held.push(connect(served.address).await);
        assert_eq!(served.open(), cap, "{way}");
        assert!(try_connect(served.address).await.is_err(), "{way}: the cap is full again, so one slot came back and no more");
    }

    #[tokio::test]
    async fn a_connection_over_the_cap_is_closed_before_its_handshake_and_each_way_one_ends_frees_its_slot() {
        let cap = 3;
        let served = serve(ok().route("/panic", get(panics)), Limits { connections: cap, ..ROOMY }).await;
        let address = served.address;
        let mut held = Vec::new();
        for _ in 0..cap {
            held.push(connect(address).await);
        }
        assert_eq!(served.open(), cap);
        // The accept loop keeps taking connections while the cap is full: each is closed at once, before any TLS answer.
        for _ in 0..8 {
            assert!(try_connect(address).await.is_err(), "a connection over the cap is closed before its handshake");
        }
        assert_eq!(served.open(), cap, "a refused connection takes no slot");
        let answered = ask(&mut held[0], &get_request("/ok")).await;
        assert!(answered.starts_with("HTTP/1.1 200") && answered.ends_with("ok"), "those under the cap are served meanwhile: {answered}");

        let mut closing = held.pop().unwrap();
        closing.shutdown().await.unwrap();
        drop(closing);
        one_slot_back(&served, &mut held, "closed by its client").await;

        let mut answered = held.pop().unwrap();
        let last = ask(&mut answered, "GET /ok HTTP/1.1\r\nHost: lsp\r\nConnection: close\r\n\r\n").await;
        assert!(last.ends_with("ok"), "{last}");
        until_closed(&mut answered).await;
        one_slot_back(&served, &mut held, "closed by the listener after its answer").await;

        let mut cut = held.pop().unwrap();
        send(&mut cut, b"GET /ok HT").await;
        drop(cut);
        one_slot_back(&served, &mut held, "cut off part-way through a request").await;

        let mut panicking = held.pop().unwrap();
        send(&mut panicking, get_request("/panic").as_bytes()).await;
        let (nothing, _) = until_closed(&mut panicking).await;
        assert!(nothing.is_empty(), "{nothing}");
        one_slot_back(&served, &mut held, "its handler panicked, and its connection's task with it").await;

        // A handshake that fails: the slot it took for the handshake comes back.
        drop(held.pop().unwrap());
        eventually("room for one more", || served.open() == cap - 1).await;
        let mut not_tls = TcpStream::connect(address).await.unwrap();
        not_tls.write_all(b"this is not a TLS hello\r\n\r\n").await.unwrap();
        let mut rest = Vec::new();
        let _ = within("the listener gives the handshake up", not_tls.read_to_end(&mut rest)).await;
        one_slot_back(&served, &mut held, "its handshake failed").await;
        served.end().await;
    }

    #[tokio::test]
    async fn a_handshake_that_runs_out_of_time_gives_its_slot_back() {
        let served = serve_with(ok(), &Shutdown::default(), Limits { connections: 1, ..ROOMY }, Duration::from_secs(3)).await;
        // A connection that never starts its handshake holds the only slot while the listener waits for it.
        let mut silent = TcpStream::connect(served.address).await.unwrap();
        eventually("the handshake holds the slot", || served.open() == 1).await;
        assert!(try_connect(served.address).await.is_err(), "the cap counts a connection still in its handshake");
        let mut rest = Vec::new();
        let _ = within("the listener gives the handshake up", silent.read_to_end(&mut rest)).await;
        eventually("its slot comes back", || served.open() == 0).await;
        // The slot is there to take again.
        let _again = TcpStream::connect(served.address).await.unwrap();
        eventually("the next handshake holds the slot", || served.open() == 1).await;
        assert!(try_connect(served.address).await.is_err());
        served.end().await;
    }

    #[tokio::test]
    async fn a_connection_that_sends_no_request_is_closed_at_the_first_request_limit() {
        let first_request = Duration::from_secs(1);
        let served = serve(ok(), Limits { first_request, ..ROOMY }).await;
        // Taken before the handshakes, so no close may come sooner than the limit after it.
        let opened = Instant::now();
        // Nothing after the handshake.
        let mut silent = connect(served.address).await;
        // Two thirds of what an HTTP/2 client sends first; a send is not checked, as on a slow run the limit may come before it.
        let mut part_preface = connect(served.address).await;
        let _ = part_preface.write_all(&H2_PREFACE[..16]).await;
        // An HTTP/2 connection that opens no stream.
        let mut no_stream = connect(served.address).await;
        let _ = no_stream.write_all(&[H2_PREFACE, H2_SETTINGS].concat()).await;
        // Half an HTTP/1 request head, which is under hyper's own limit as well; the first-request limit comes sooner here.
        let mut half_head = connect(served.address).await;
        let _ = half_head.write_all(b"GET /ok HTTP/1.1\r\nHost: lsp\r\n").await;
        for (name, stream) in [("silent", &mut silent), ("part of a preface", &mut part_preface), ("no stream", &mut no_stream), ("half a head", &mut half_head)] {
            let (sent, cleanly, closed) = close_of(stream).await;
            // Hyper drops a connection cut off part-way through a head; the others it ends in order, so TLS says goodbye.
            assert!(cleanly || name == "half a head", "{name}: closed without TLS's goodbye");
            assert!(closed.duration_since(opened) >= first_request, "{name}: closed before the limit, after {:?}", closed.duration_since(opened));
            assert!(!sent.contains("200 OK"), "{name}: {sent}");
        }
        eventually("every slot comes back", || served.open() == 0).await;
        served.end().await;
    }

    /// Send each of `pieces` on `writing`, one every 100 ms, until they run out or the listener has closed the connection.
    fn trickle(mut writing: tokio::io::WriteHalf<Tls>, pieces: impl Iterator<Item = &'static [u8]> + Send + 'static) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            for piece in pieces {
                if writing.write_all(piece).await.is_err() || writing.flush().await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
    }

    #[tokio::test]
    async fn what_a_connection_sends_short_of_a_request_does_not_put_its_first_request_limit_off() {
        let first_request = Duration::from_secs(1);
        let served = serve(ok(), Limits { first_request, ..ROOMY }).await;
        // Taken before the handshakes, so no close may come sooner than the limit after it.
        let opened = Instant::now();
        // An HTTP/1 request head that grows by a byte at a time and never ends.
        let (mut head, growing) = tokio::io::split(connect(served.address).await);
        let growing = trickle(growing, [&b"GET /ok HTTP/1.1\r\nX-Long: "[..]].into_iter().chain(std::iter::repeat(&b"a"[..])));
        // What an HTTP/2 client sends first, a byte at a time: too slow to be whole by the limit.
        let (mut preface, spelling) = tokio::io::split(connect(served.address).await);
        let spelling = trickle(spelling, H2_PREFACE.chunks(1));
        // An HTTP/2 connection that sends PING frames without end and opens no stream.
        let (mut frames, pinging) = tokio::io::split(connect(served.address).await);
        let pinging = trickle(pinging, [H2_PREFACE, H2_SETTINGS].into_iter().chain(std::iter::repeat(H2_PING)));
        assert_eq!(served.open(), 3);
        // Each is closed while it is still sending, which is the limit holding; the head and the pings would go on for good.
        let (head, preface, frames) = tokio::join!(close_of(&mut head), close_of(&mut preface), close_of(&mut frames));
        for (name, (sent, _, closed)) in [("a head that grows", head), ("a preface a byte at a time", preface), ("pings", frames)] {
            assert!(closed.duration_since(opened) >= first_request, "{name}: closed before the limit, after {:?}", closed.duration_since(opened));
            assert!(!sent.contains("200 OK"), "{name}: {sent}");
        }
        for sending in [growing, spelling, pinging] {
            within("it stops sending once closed", sending).await.unwrap();
        }
        eventually("every slot comes back", || served.open() == 0).await;
        served.end().await;
    }

    #[tokio::test]
    async fn a_connection_with_no_request_since_its_last_is_closed_at_the_idle_limit() {
        let idle = Duration::from_millis(600);
        let served = serve(ok(), Limits { idle, ..ROOMY }).await;
        let mut kept_alive = connect(served.address).await;
        let (client, connection) = h2_connect(served.address).await;
        // Taken before the requests, so no close may come sooner than the limit after it.
        let asked = Instant::now();
        let answered = ask(&mut kept_alive, &get_request("/ok")).await;
        assert!(answered.starts_with("HTTP/1.1 200") && answered.ends_with("ok"), "{answered}");
        assert_eq!(h2_get(&client, "/ok").await.unwrap(), (StatusCode::OK, b"ok".to_vec()));
        let (rest, cleanly, closed) = close_of(&mut kept_alive).await;
        assert!(rest.is_empty() && cleanly, "HTTP/1: closed with TLS's goodbye and nothing else: {rest:?}");
        assert!(closed.duration_since(asked) >= idle, "HTTP/1: closed before the limit, after {:?}", closed.duration_since(asked));
        // The HTTP/2 connection has no stream open; its client still holds it.
        let ended = within("the HTTP/2 connection ends", connection).await;
        assert!(matches!(ended, Ok(Ok(()))), "HTTP/2: closed in order, which its client takes as no error: {ended:?}");
        assert!(asked.elapsed() >= idle, "HTTP/2: closed before the limit, after {:?}", asked.elapsed());
        eventually("both slots come back", || served.open() == 0).await;
        served.end().await;
    }

    #[tokio::test]
    async fn what_a_connection_sends_after_its_last_answer_does_not_put_its_idle_limit_off() {
        let idle = Duration::from_secs(1);
        let served = serve(ok(), Limits { idle, ..ROOMY }).await;
        // Taken before the requests, so no close may come sooner than the limit after it.
        let asked = Instant::now();
        // An HTTP/1 request is answered, then the head of a next one grows by a byte at a time and never ends.
        let mut over_http1 = connect(served.address).await;
        let answered = ask(&mut over_http1, &get_request("/ok")).await;
        assert!(answered.starts_with("HTTP/1.1 200") && answered.ends_with("ok"), "{answered}");
        let (mut head, growing) = tokio::io::split(over_http1);
        let growing = trickle(growing, [&b"GET /ok HTTP/1.1\r\nX-Long: "[..]].into_iter().chain(std::iter::repeat(&b"a"[..])));
        // An HTTP/2 request is answered, the DATA frame on its stream being the answer's end, then PING frames come without end.
        let mut over_http2 = connect(served.address).await;
        send(&mut over_http2, &[H2_PREFACE, H2_SETTINGS, &h2_headers(1, "/ok")].concat()).await;
        while !matches!(h2_frame(&mut over_http2).await, (0x0, 1, _)) {}
        let (mut frames, pinging) = tokio::io::split(over_http2);
        let pinging = trickle(pinging, std::iter::repeat(H2_PING));
        // Each is closed while it is still sending: only a request being handled or answered counts.
        let (head, frames) = tokio::join!(close_of(&mut head), close_of(&mut frames));
        for (name, (_, _, closed)) in [("a head that grows", head), ("pings", frames)] {
            assert!(closed.duration_since(asked) >= idle, "{name}: closed before the limit, after {:?}", closed.duration_since(asked));
        }
        for sending in [growing, pinging] {
            within("it stops sending once closed", sending).await.unwrap();
        }
        eventually("both slots come back", || served.open() == 0).await;
        served.end().await;
    }

    #[tokio::test]
    async fn a_request_that_panics_or_is_given_up_on_no_longer_keeps_its_connection_open() {
        let idle = Duration::from_millis(600);
        let (hold, mut beginning) = Hold::new();
        let served = serve(Router::new().route("/hold", hold.route()).route("/panic", get(panics)), Limits { idle, ..ROOMY }).await;
        // On HTTP/2 a panic takes the request's own task, and its connection goes on.
        let (panicking, panicked) = h2_connect(served.address).await;
        assert!(h2_get(&panicking, "/panic").await.is_err(), "a panic gives no answer");
        // A request its client gives up on while it is being handled: dropping it resets its stream.
        let (giving_up, given_up) = h2_connect(served.address).await;
        let asked = giving_up.clone().ready().await.unwrap().send_request(axum::http::Request::get("https://lsp/hold").body(()).unwrap(), true).unwrap();
        begun(&mut beginning).await;
        drop(asked);
        // Neither request is counted any longer, so each connection is closed once idle though its client still holds it.
        for (name, connection) in [("panicked", panicked), ("given up on", given_up)] {
            let ended = within(name, connection).await;
            assert!(matches!(ended, Ok(Ok(()))), "{name}: closed in order for idleness: {ended:?}");
        }
        eventually("both slots come back", || served.open() == 0).await;
        drop((panicking, giving_up));
        served.end().await;
    }

    #[tokio::test]
    async fn a_client_that_stops_reading_its_answer_does_not_hold_its_connection_open() {
        let idle = Duration::from_millis(600);
        // More than the sockets between the two hold, so the listener is left waiting for room to write.
        let big = get(|| async { vec![0u8; 64 << 20] });
        let served = serve(Router::new().route("/big", big), Limits { idle, ..ROOMY }).await;
        let mut over_http1 = connect(served.address).await;
        send(&mut over_http1, get_request("/big").as_bytes()).await;
        // An HTTP/2 client that lets the whole answer be sent at once: the largest window for its streams, and for its connection.
        let windows = b"\x00\x00\x06\x04\x00\x00\x00\x00\x00\x00\x04\x7f\xff\xff\xff\x00\x00\x04\x08\x00\x00\x00\x00\x00\x7f\xff\x00\x00";
        let mut over_http2 = connect(served.address).await;
        send(&mut over_http2, &[H2_PREFACE, windows, &h2_headers(1, "/big")].concat()).await;
        assert_eq!(served.open(), 2);
        // Neither reads a byte, and neither request is being handled any more: both are closed once idle.
        eventually("both slots come back", || served.open() == 0).await;
        drop((over_http1, over_http2));
        served.end().await;
    }

    /// A route that takes `takes` to answer, and answers how long after `since` it was done, in microseconds.
    fn slow(takes: Duration, since: Instant) -> MethodRouter {
        get(move || async move {
            tokio::time::sleep(takes).await;
            since.elapsed().as_micros().to_string()
        })
    }

    /// When the slow route says it was done; a panic if `answered` is not its whole answer.
    fn done_at(answered: &str, since: Instant) -> Instant {
        since + Duration::from_micros(answered.parse().unwrap_or_else(|_| panic!("answered in full, not cut off: {answered:?}")))
    }

    /// A slow request over HTTP/1 on a quiet connection, `after_another` that was answered at once or as the connection's first.
    async fn slow_over_http1(address: SocketAddr, since: Instant, idle: Duration, after_another: bool) {
        let mut stream = connect(address).await;
        if after_another {
            let answered = ask(&mut stream, &get_request("/ok")).await;
            assert!(answered.starts_with("HTTP/1.1 200") && answered.ends_with("ok"), "{answered}");
        }
        let answered = ask(&mut stream, &get_request("/slow")).await;
        assert!(answered.starts_with("HTTP/1.1 200"), "HTTP/1, after another {after_another}: answered, not cut off: {answered:?}");
        let done = done_at(answered.rsplit("\r\n").next().unwrap(), since);
        let (_, closed) = until_closed(&mut stream).await;
        assert!(closed.duration_since(done) >= idle, "HTTP/1, after another {after_another}: the idle limit runs from the answer: {:?}", closed.duration_since(done));
    }

    /// A slow request over HTTP/2 on a quiet connection, alone or `beside_another` that is answered while it is handled.
    async fn slow_over_http2(address: SocketAddr, since: Instant, idle: Duration, beside_another: bool) {
        let (client, connection) = h2_connect(address).await;
        let another = async {
            if beside_another {
                tokio::time::sleep(idle).await;
                assert_eq!(h2_get(&client, "/ok").await.expect("HTTP/2: the other request is answered").0, StatusCode::OK);
            }
        };
        let (answered, ()) = tokio::join!(h2_get(&client, "/slow"), another);
        let (status, body) = answered.unwrap_or_else(|error| panic!("HTTP/2, beside another {beside_another}: answered, not cut off: {error}"));
        assert_eq!(status, StatusCode::OK);
        let done = done_at(std::str::from_utf8(&body).unwrap(), since);
        let _ = within("the HTTP/2 connection ends", connection).await;
        assert!(done.elapsed() >= idle, "HTTP/2, beside another {beside_another}: the idle limit runs from the answer: {:?}", done.elapsed());
    }

    #[tokio::test]
    async fn a_request_being_handled_keeps_its_quiet_connection_open_however_long_it_takes() {
        let (idle, first_request) = (Duration::from_secs(1), Duration::from_secs(3));
        // Several times the idle limit and well past the first-request limit, with each client sending nothing meanwhile.
        let (takes, since) = (idle * 5, Instant::now());
        let served = serve(ok().route("/slow", slow(takes, since)), Limits { first_request, idle, ..ROOMY }).await;
        let address = served.address;
        tokio::join!(
            slow_over_http1(address, since, idle, false),
            slow_over_http1(address, since, idle, true),
            slow_over_http2(address, since, idle, false),
            slow_over_http2(address, since, idle, true),
        );
        eventually("every slot comes back", || served.open() == 0).await;
        served.end().await;
    }

    /// A connection's shared state for a test of it alone, with its first request due one idle limit after `opened`.
    fn watch(opened: Instant, idle: Duration) -> Arc<Watch> {
        Arc::new(Watch { usage: Mutex::default(), first_request_by: opened + idle, idle })
    }

    #[tokio::test]
    async fn a_connection_is_never_closed_for_idleness_while_a_request_is_handled_and_none_is_handled_once_it_is() {
        use tower::ServiceExt;
        let (opened, idle) = (Instant::now(), Duration::from_secs(1));
        let (began, mut beginning) = mpsc::unbounded_channel();
        let router = Router::new().route("/ok", get(move || async move { began.send(()).map(|()| "ok").unwrap() }));
        let request = || axum::http::Request::get("/ok").body(axum::body::Body::empty()).unwrap();

        // With a request being handled the connection is not idle however late it is, by either limit.
        let busy = watch(opened, idle);
        let handling = Handling::begin(&busy).expect("a request on an open connection is handled");
        for late in [idle * 2, idle * 1000] {
            assert_eq!(busy.close_if_idle(opened + late), Some(opened + late + idle), "looked at again one idle limit on");
        }
        assert!(!busy.usage().closed);
        assert!(busy.usage().answered.is_none(), "its idle limit does not run from when a request began");
        // Once it is answered the idle limit runs from then, and a second request beside it would have kept it open as well.
        let second = Handling::begin(&busy).unwrap();
        drop(handling);
        assert!(busy.close_if_idle(Instant::now() + idle * 2).is_some(), "the second is still being handled");
        drop(second);
        let answered = busy.usage().answered.expect("noted when the last request was answered");
        assert_eq!(busy.close_if_idle(answered + idle / 2), Some(answered + idle));
        assert_eq!(busy.close_if_idle(answered + idle), None, "idle for the whole limit since its last answer");
        assert!(Handling::begin(&busy).is_none(), "no request is handled on a connection closed for idleness");

        // A request that reaches the service as its connection is closed is refused, and its handler never starts.
        let closing = watch(opened, idle);
        let answer = handled_on(&closing, router.clone()).oneshot(request()).await.unwrap();
        assert_eq!(answer.status(), StatusCode::OK, "handled while the connection is open");
        beginning.try_recv().expect("the handler ran");
        assert_eq!(closing.close_if_idle(Instant::now() + idle), None);
        let answer = handled_on(&closing, router).oneshot(request()).await.unwrap();
        assert_eq!(answer.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(answer.headers().get(CONNECTION).unwrap(), "close");
        assert!(beginning.try_recv().is_err(), "its handler never started");

        // A connection that never sent a request is looked at no later than one idle limit on, and closed at its first-request limit.
        let silent = Arc::new(Watch { usage: Mutex::default(), first_request_by: opened + idle * 10, idle });
        assert_eq!(silent.close_if_idle(opened), Some(opened + idle));
        assert_eq!(silent.close_if_idle(opened + idle * 19 / 2), Some(opened + idle * 10));
        assert_eq!(silent.close_if_idle(opened + idle * 10), None, "closed at its first-request limit");
    }

    #[tokio::test]
    async fn counting_a_connections_requests_changes_no_answer() {
        use tower::ServiceExt;
        let router = Router::new().route("/ok", get(|| async { "ok" })).route("/echo", post(|body: String| async move { body }));
        let watch = watch(Instant::now(), Duration::from_secs(60));
        // A route's answer, its answer to a HEAD, a wrong method with the methods allowed, no such route, a request for no path, and a body passed on.
        for (method, path, body) in [("GET", "/ok", ""), ("HEAD", "/ok", ""), ("POST", "/ok", ""), ("OPTIONS", "/echo", ""), ("GET", "/none", ""), ("HEAD", "/none", ""), ("OPTIONS", "*", ""), ("POST", "/echo", "a body")] {
            let request = || axum::http::Request::builder().method(method).uri(path).body(axum::body::Body::from(body)).unwrap();
            let plain = router.clone().oneshot(request()).await.unwrap();
            let counted = handled_on(&watch, router.clone()).oneshot(request()).await.unwrap();
            assert_eq!((counted.status(), counted.headers()), (plain.status(), plain.headers()), "{method} {path}");
            let plain = axum::body::to_bytes(plain.into_body(), usize::MAX).await.unwrap();
            assert_eq!(axum::body::to_bytes(counted.into_body(), usize::MAX).await.unwrap(), plain, "{method} {path}");
        }
        assert_eq!(watch.usage().handling, 0, "each request stopped being counted once answered");
    }

    #[tokio::test]
    async fn a_connection_that_keeps_making_requests_is_not_closed() {
        let idle = Duration::from_secs(2);
        let served = serve(ok(), Limits { idle, ..ROOMY }).await;
        let mut kept_alive = connect(served.address).await;
        let (client, _connection) = h2_connect(served.address).await;
        let started = Instant::now();
        // Well past the idle limit in all, with far less than it between one request and the next.
        while started.elapsed() < idle * 5 / 2 {
            let answered = ask(&mut kept_alive, &get_request("/ok")).await;
            assert!(answered.starts_with("HTTP/1.1 200") && answered.ends_with("ok"), "HTTP/1 after {:?}: {answered}", started.elapsed());
            let answered = h2_get(&client, "/ok").await;
            assert!(matches!(answered, Ok((StatusCode::OK, _))), "HTTP/2 after {:?}: {answered:?}", started.elapsed());
            tokio::time::sleep(idle / 8).await;
        }
        assert_eq!(served.open(), 2);
        served.end().await;
    }

    #[tokio::test]
    async fn an_http2_client_has_as_many_requests_handled_at_once_as_the_limit_and_the_rest_wait_their_turn() {
        let streams = 4;
        let (hold, mut beginning) = Hold::new();
        let served = serve(ok().route("/hold", hold.route()), Limits { streams: streams as u32, ..ROOMY }).await;
        let (client, _connection) = h2_connect(served.address).await;
        // One answer first, so the client has heard the limit before it asks for more at once.
        assert_eq!(h2_get(&client, "/ok").await.unwrap().0, StatusCode::OK);
        let asking: Vec<_> = (0..streams + 3)
            .map(|_| {
                let client = client.clone();
                tokio::spawn(async move { h2_get(&client, "/hold").await })
            })
            .collect();
        for _ in 0..streams {
            begun(&mut beginning).await;
        }
        // Time for any other to reach its handler, had the client been free to send it.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(beginning.try_recv().is_err(), "no more than the limit are handled at once");
        hold.release(streams + 3);
        for asked in asking {
            let answered = within("every request is answered", asked).await.unwrap().expect("every request is answered in its turn");
            assert_eq!(answered, (StatusCode::OK, b"held".to_vec()));
        }
        served.end().await;
    }

    #[tokio::test]
    async fn an_http2_client_that_opens_more_streams_than_the_limit_has_the_extra_ones_refused() {
        let streams = 4;
        let (hold, mut beginning) = Hold::new();
        let served = serve(Router::new().route("/hold", hold.route()), Limits { streams, ..ROOMY }).await;
        let mut client = connect(served.address).await;
        // Six requests at once on streams 1 to 11, without waiting to hear the limit.
        let mut hello = [H2_PREFACE, H2_SETTINGS].concat();
        for request in 0..streams + 2 {
            hello.extend_from_slice(&h2_headers(2 * request + 1, "/hold"));
        }
        send(&mut client, &hello).await;
        for _ in 0..streams {
            begun(&mut beginning).await;
        }
        // RST_STREAM frames with REFUSED_STREAM, which tells a client the request was not handled and may be sent again.
        let mut refused = Vec::new();
        while refused.len() < 2 {
            let (kind, stream, payload) = h2_frame(&mut client).await;
            if kind == 0x3 {
                assert_eq!(payload, [0, 0, 0, 0x7], "stream {stream} was reset for another reason");
                refused.push(stream);
            }
        }
        assert_eq!(refused, [9, 11]);
        assert!(beginning.try_recv().is_err(), "a refused request reaches no handler");
        hold.release(streams as usize);
        // The four within the limit are answered: a HEADERS frame on each.
        let mut answered = Vec::new();
        while answered.len() < streams as usize {
            let (kind, stream, _) = h2_frame(&mut client).await;
            if kind == 0x1 {
                answered.push(stream);
            }
        }
        answered.sort_unstable();
        assert_eq!(answered, [1, 3, 5, 7]);
        served.end().await;
    }

    #[tokio::test]
    async fn a_stop_with_the_cap_full_of_idle_connections_is_clean_and_every_slot_comes_back() {
        let cap = 5;
        let stop = Shutdown::default();
        // Behind the daemon's own request layer, which refuses a request that comes once a stop is asked for.
        let router = ok().layer(axum::middleware::from_fn_with_state(stop.clone(), shutdown::refuse_once_stopping));
        let served = serve_with(router, &stop, Limits { connections: cap, ..ROOMY }, HANDSHAKE).await;
        let address = served.address;
        // Nothing after the handshake; part of an HTTP/2 preface; HTTP/2 with no stream; HTTP/1 kept alive after an answer.
        let mut silent = connect(address).await;
        let mut part_preface = connect(address).await;
        send(&mut part_preface, &H2_PREFACE[..16]).await;
        let mut no_stream = connect(address).await;
        send(&mut no_stream, &[H2_PREFACE, H2_SETTINGS].concat()).await;
        let mut kept_alive = connect(address).await;
        let answered = ask(&mut kept_alive, &get_request("/ok")).await;
        assert!(answered.ends_with("ok"), "{answered}");
        // And one still in its TLS handshake.
        let in_handshake = TcpStream::connect(address).await.unwrap();
        eventually("the cap is full", || served.open() == cap).await;
        assert!(try_connect(address).await.is_err(), "one more is refused");
        // Time for the listener to read what each sent.
        tokio::time::sleep(Duration::from_millis(200)).await;

        // The handshake ends once the stop has begun, and a request comes on that connection.
        let late = async {
            stop.stopped().await;
            match tls_connect(in_handshake).await {
                Ok(mut late) => {
                    let _ = late.write_all(get_request("/ok").as_bytes()).await;
                    until_closed(&mut late).await.0
                },
                Err(_) => String::new(),
            }
        };
        let ((outcome, took, acceptor), late) = within_real_time(LIMIT, async { tokio::join!(served.stop(), late) }).await;
        assert_eq!(outcome, Stop::Clean);
        assert!(took < Duration::from_secs(15), "none of them held the stop: {took:?}");
        assert!(late.is_empty() || late.starts_with("HTTP/1.1 503"), "nothing is served on a connection whose handshake ended after the stop: {late}");
        for (name, stream) in [("silent", &mut silent), ("part of a preface", &mut part_preface), ("no stream", &mut no_stream), ("kept alive", &mut kept_alive)] {
            let (sent, _) = until_closed(stream).await;
            assert!(!sent.contains("200 OK"), "{name}: {sent}");
        }
        eventually("every slot comes back after the stop", || acceptor.open() == 0).await;
    }
}
