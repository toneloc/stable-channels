//! Periodic stability tick: every STABILITY_CHECK_INTERVAL_SECS, run_tick_plan detects USD drift and either sends a stability payment or wakes the offline peer.
//! A peer woken for an `lsp_to_user` top-up is then watched so the payment goes out as soon as it reconnects.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ldk_server_client::ldk_server_grpc::api::ListChannelsRequest;
use ldk_server_client::ldk_server_grpc::types::Channel;
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinSet;
use tokio::time::{timeout, MissedTickBehavior};
use tracing::{info, warn};

use crate::push::PushService;
use crate::stable_manager::{
    parse_user_channel_id, price_is_usable, LdkServerCalls, TickScope, WakeNotificationRequest,
    WakeSettlementRequest,
};
use crate::state::AppState;

// Allow time for FCM/APNs delivery, mobile service startup, LDK startup, and channel
// reconnection before giving up on the wake-triggered settlement attempt.
const WAKE_WATCH_TIMEOUT_SECS: u64 = 60;
const WAKE_WATCH_INTERVAL_SECS: u64 = 1;
/// Bound on one list_channels poll, so a stalled call costs one attempt and not the whole watch.
const WAKE_WATCH_RPC_TIMEOUT_SECS: u64 = 5;
/// Bound on the tick's own list_channels for opening records, so a stalled call can't hold up the tick.
const OPENINGS_RPC_TIMEOUT_SECS: u64 = 10;

pub fn spawn(state: AppState, workers: &mut JoinSet<()>) {
    let (wakes, plans) = mpsc::unbounded_channel();
    workers.spawn(watch_wakes(state.clone(), plans));
    workers.spawn(async move {
        ticks(&state, state.ldk_server.as_ref(), stable_channels::price_feeds::get_fresh_cached_price_no_fetch, wakes).await
    });
}

/// Record openings the daily record limit held back once their funding confirms; it needs no price or loaded list, so it runs every tick.
pub(crate) async fn record_confirmed_openings(ldk: &dyn LdkServerCalls, manager: &Mutex<crate::stable_manager::StableChannelManager>) {
    match timeout(Duration::from_secs(OPENINGS_RPC_TIMEOUT_SECS), ldk.list_channels(ListChannelsRequest {})).await {
        Ok(Ok(listed)) => manager.lock().await.record_confirmed_openings(&listed.channels),
        Ok(Err(e)) => warn!("[stability_tick] list_channels for opening records failed: {}", e),
        Err(_) => warn!("[stability_tick] list_channels for opening records timed out"),
    }
}

/// One stability round per interval until the daemon stops; a round in progress finishes, so a top-up it records is also sent.
pub(crate) async fn ticks(
    state: &AppState,
    ldk: &dyn LdkServerCalls,
    price: fn() -> f64,
    wakes: mpsc::UnboundedSender<Vec<WakeNotificationRequest>>,
) {
    let interval_secs = stable_channels::constants::STABILITY_CHECK_INTERVAL_SECS;
    let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    info!("[stability_tick] running every {}s", interval_secs);
    let stop = &state.shutdown;
    loop {
        if stop.idle(ticker.tick()).await.is_none() {
            return;
        }
        // Before the price is read: recording a confirmed opening needs no price.
        record_confirmed_openings(ldk, &state.stable_manager).await;
        regular_tick(ldk, &state.stable_manager, &state.push, &state.push_registrations, &wakes, price, stop).await;
    }
}

/// A regular tick, priced once it holds the manager lock: the plan under the lock and its wakes handed to the watcher, then the books under the lock again, so neither the lock's release nor a wake waits on the books' reads; without a price it only resolves top-ups in flight.
pub(crate) async fn regular_tick(
    ldk: &dyn LdkServerCalls,
    manager: &Mutex<crate::stable_manager::StableChannelManager>,
    push: &Arc<Mutex<PushService>>,
    registrations: &Arc<crate::push::registrations::Registrations>,
    wakes: &mpsc::UnboundedSender<Vec<WakeNotificationRequest>>,
    price: impl Fn() -> f64,
    stop: &crate::shutdown::Shutdown,
) {
    let (plan, peers) = {
        let mut mgr = manager.lock().await;
        // A tick that waited for the lock while a stop came starts no round, so no new top-up or SYNC goes out.
        if stop.is_stopping() {
            return;
        }
        // Read here, with the lock held: a reading taken before the wait for it may be older than the one a trade or cut review ahead of this tick used, or one the feed has since withdrawn.
        let btc_price = price();
        let plan = if price_is_usable(btc_price) {
            mgr.reconcile_unless_hydrated(ldk, btc_price).await;
            Some(mgr.run_tick_plan(ldk, btc_price, TickScope::All).await)
        } else {
            warn!("[stability_tick] price cache cold; skipping");
            // Top-up outcomes need no price, so a cold cache must not leave a claimed one unbooked.
            mgr.resolve_top_ups_in_flight(ldk).await;
            None
        };
        (plan, mgr.channel_peer_ids())
    };
    share_channel_peers(registrations, peers);
    let Some(plan) = plan else {
        // No plan this tick, so no stability wake is due: the previous tick's set must not keep other pushes waiting.
        share_wakes_due(push, &[]).await;
        return;
    };
    share_wakes_due(push, &plan.notifications).await;
    // Pushes go out on the watcher task so a slow provider never delays the next tick.
    if !plan.notifications.is_empty() && wakes.send(plan.notifications).is_err() {
        warn!("[stability_tick] wake watcher stopped; notifications dropped");
    }
    manager.lock().await.run_books_tick(ldk).await;
}

/// Tell the push service which nodes this tick wants to wake, before their pushes go out, so a queued splice's push yields to a stability wake instead of taking the node's one push slot.
pub(crate) async fn share_wakes_due(push: &Arc<Mutex<PushService>>, notifications: &[WakeNotificationRequest]) {
    push.lock()
        .await
        .set_stability_wakes_due(notifications.iter().map(|wake| wake.node_id.clone()));
}

/// Tell the push registrations which nodes have a channel; what was held for them is stored on its own task, so the tick never waits on a registration (a wake in the tick a channel first appears may miss that token; the next tick's finds it). An unloaded list leaves the last set in place.
pub(crate) fn share_channel_peers(
    registrations: &Arc<crate::push::registrations::Registrations>,
    peers: Option<std::collections::HashSet<String>>,
) -> Option<tokio::task::JoinHandle<()>> {
    peers.map(|peers| registrations.set_channel_peers(peers))
}

/// One peer's wake for a tick: a single push, plus the channels owed an `lsp_to_user` top-up.
#[derive(Debug, PartialEq)]
pub(crate) struct PeerWake {
    pub node_id: String,
    pub direction: String,
    pub channels: Vec<WakeSettlementRequest>,
}

/// Collapse a tick's notifications to one wake per peer. The push cooldown is node-scoped, so a
/// wallet-driven `user_to_lsp` wake takes the single push and `lsp_to_user` siblings ride on it.
fn group_by_peer(notifications: Vec<WakeNotificationRequest>) -> Vec<PeerWake> {
    let mut wakes: Vec<PeerWake> = Vec::new();
    for notification in notifications {
        let position = wakes.iter().position(|wake| wake.node_id == notification.node_id);
        let wake = match position {
            Some(index) => &mut wakes[index],
            None => {
                wakes.push(PeerWake {
                    node_id: notification.node_id,
                    direction: notification.direction.clone(),
                    channels: Vec::new(),
                });
                wakes.last_mut().expect("just pushed")
            }
        };
        if notification.direction == "user_to_lsp" {
            wake.direction = notification.direction;
        }
        wake.channels.extend(notification.settlement);
    }
    wakes
}

/// Push the peer. Returns the wake to watch only when the provider accepted this push and a
/// channel is owed a top-up; a peer that was not woken now is left to the regular tick.
async fn dispatch_peer_wake(push: &Arc<Mutex<PushService>>, wake: PeerWake) -> Option<PeerWake> {
    let sent = crate::push::notify(push, &wake.node_id, &wake.direction).await;
    (sent && !wake.channels.is_empty()).then_some(wake)
}

/// Push every peer in a tick plan and return the wakes a watcher would follow.
#[cfg(test)]
pub(crate) async fn dispatch_wakes(
    push: &Arc<Mutex<PushService>>,
    notifications: Vec<WakeNotificationRequest>,
) -> Vec<PeerWake> {
    let mut watched = Vec::new();
    for wake in group_by_peer(notifications) {
        watched.extend(dispatch_peer_wake(push, wake).await);
    }
    watched
}

struct WakeWatch {
    started: Instant,
    deadline: Instant,
    channels: Vec<WakeSettlementRequest>,
}

enum WakeOutcome {
    Online(WakeWatch),
    TimedOut(WakeWatch),
}

/// Peers with a push in progress and peers being watched for a reconnect, keyed by node id.
#[derive(Default)]
struct WakeWatcher {
    dispatching: HashSet<String>,
    watching: HashMap<String, WakeWatch>,
}

impl WakeWatcher {
    /// The wakes to push now. A peer already being pushed or watched is skipped.
    fn accept(&mut self, notifications: Vec<WakeNotificationRequest>) -> Vec<PeerWake> {
        let mut accepted = Vec::new();
        for wake in group_by_peer(notifications) {
            if self.watching.contains_key(&wake.node_id) {
                // No wake is lost, whatever its direction: the push that started the watch holds the peer's push cooldown.
                info!("[stability_tick] {} is already being watched; wake skipped", wake.node_id);
                continue;
            }
            if self.dispatching.insert(wake.node_id.clone()) {
                accepted.push(wake);
            }
        }
        accepted
    }

    /// A push finished. Start watching the peer when there is a top-up to deliver.
    fn dispatched(&mut self, node_id: &str, watch: Option<PeerWake>, now: Instant) {
        self.dispatching.remove(node_id);
        let Some(wake) = watch else {
            return;
        };
        for request in &wake.channels {
            stable_channels::audit::audit_event("STABILITY_WAKE_POLL_STARTED", wake_detail(request, "timeout_secs", WAKE_WATCH_TIMEOUT_SECS));
        }
        self.watching.insert(
            wake.node_id,
            WakeWatch {
                started: now,
                deadline: now + Duration::from_secs(WAKE_WATCH_TIMEOUT_SECS),
                channels: wake.channels,
            },
        );
    }

    /// Stop watching every peer that has a watched channel usable or has run out of time.
    fn poll(&mut self, channels: &[Channel], now: Instant) -> Vec<WakeOutcome> {
        let finished: Vec<(String, bool)> = self
            .watching
            .iter()
            .filter_map(|(node_id, watch)| {
                let online = watch
                    .channels
                    .iter()
                    .any(|request| channels.iter().any(|c| wake_channel_is_usable(c, request)));
                (online || now >= watch.deadline).then(|| (node_id.clone(), online))
            })
            .collect();
        finished
            .into_iter()
            .filter_map(|(node_id, online)| {
                let watch = self.watching.remove(&node_id)?;
                Some(if online { WakeOutcome::Online(watch) } else { WakeOutcome::TimedOut(watch) })
            })
            .collect()
    }
}

/// Match on the logical channel: a splice can change the physical channel id while a peer is away.
fn wake_channel_is_usable(channel: &Channel, request: &WakeSettlementRequest) -> bool {
    parse_user_channel_id(&channel.user_channel_id) == Some(request.user_channel_id)
        && channel.counterparty_node_id == request.counterparty
        && channel.is_usable
}

fn wake_detail(request: &WakeSettlementRequest, field: &str, value: u64) -> serde_json::Value {
    serde_json::json!({
        "user_channel_id": request.user_channel_id.to_string(),
        "channel_id": request.channel_id.as_str(),
        "node_id": request.counterparty.as_str(),
        field: value,
    })
}

/// Owns every wake: sends the pushes off the tick's task, then polls LDK Server once a second,
/// only while a woken peer is outstanding, and settles each peer the moment it is usable.
async fn watch_wakes(
    state: AppState,
    mut plans: mpsc::UnboundedReceiver<Vec<WakeNotificationRequest>>,
) {
    let mut watcher = WakeWatcher::default();
    let mut pushes: JoinSet<(String, Option<PeerWake>)> = JoinSet::new();
    let mut pushing: HashMap<tokio::task::Id, String> = HashMap::new();
    let mut poll = tokio::time::interval(Duration::from_secs(WAKE_WATCH_INTERVAL_SECS));
    poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let notifications = tokio::select! {
            biased;
            // Checked first, so no push starts once a stop is asked for; wakes still being watched are left to the regular tick after the restart.
            () = state.shutdown.stopped() => return,
            received = plans.recv() => match received {
                Some(notifications) => notifications,
                None => return,
            },
            Some(joined) = pushes.join_next_with_id(), if !pushes.is_empty() => {
                match joined {
                    Ok((id, (node_id, watch))) => {
                        pushing.remove(&id);
                        watcher.dispatched(&node_id, watch, Instant::now());
                    }
                    Err(error) => {
                        warn!("[stability_tick] wake push task failed: {}", error);
                        if let Some(node_id) = pushing.remove(&error.id()) {
                            watcher.dispatched(&node_id, None, Instant::now());
                        }
                    }
                }
                continue;
            }
            _ = poll.tick(), if !watcher.watching.is_empty() => {
                settle_reconnected(&state, state.ldk_server.as_ref(), stable_channels::price_feeds::get_fresh_cached_price_no_fetch, &mut watcher).await;
                continue;
            }
        };
        for wake in watcher.accept(notifications) {
            let push = state.push.clone();
            let node_id = wake.node_id.clone();
            let task = pushes.spawn(async move {
                let node_id = wake.node_id.clone();
                (node_id, dispatch_peer_wake(&push, wake).await)
            });
            pushing.insert(task.id(), node_id);
        }
    }
}

/// One poll of the watched peers. Each peer found usable gets one settlement pass over its channels.
async fn settle_reconnected(state: &AppState, ldk: &dyn LdkServerCalls, price: impl Fn() -> f64, watcher: &mut WakeWatcher) {
    let rpc_timeout = Duration::from_secs(WAKE_WATCH_RPC_TIMEOUT_SECS);
    let channels = match timeout(rpc_timeout, ldk.list_channels(ListChannelsRequest {})).await {
        Ok(Ok(response)) => response.channels,
        Ok(Err(error)) => {
            warn!("[stability_tick] wake watch list_channels failed: {}", error);
            Vec::new()
        }
        Err(_) => {
            warn!("[stability_tick] wake watch list_channels timed out");
            Vec::new()
        }
    };
    for outcome in watcher.poll(&channels, Instant::now()) {
        let watch = match outcome {
            WakeOutcome::TimedOut(watch) => {
                for request in &watch.channels {
                    stable_channels::audit::audit_event("STABILITY_WAKE_POLL_TIMEOUT", wake_detail(request, "timeout_secs", WAKE_WATCH_TIMEOUT_SECS));
                }
                continue;
            }
            WakeOutcome::Online(watch) => watch,
        };
        let elapsed_ms = watch.started.elapsed().as_millis() as u64;
        for request in &watch.channels {
            stable_channels::audit::audit_event("STABILITY_WAKE_POLL_ONLINE", wake_detail(request, "elapsed_ms", elapsed_ms));
        }
        let Some(peer) = watch.channels.first().map(|request| request.counterparty.as_str()) else {
            continue;
        };
        let mut mgr = state.stable_manager.lock().await;
        if state.shutdown.is_stopping() {
            return;
        }
        // Read here, with the lock held, as the regular tick's is: a reading taken before the wait for it may be older than the one the work ahead of this pass used.
        let btc_price = price();
        if !price_is_usable(btc_price) {
            warn!("[stability_tick] {} reconnected but the price cache is cold", peer);
            continue;
        }
        // Wakes this pass asks for are dropped: the push that started the watch holds the peer's cooldown, and the regular tick asks again.
        mgr.run_tick_plan(ldk, btc_price, TickScope::WokenPeer(peer)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::push::testing::{service, FakeSender};

    /// An LDK Server whose channel list never answers.
    struct HungChannelList;

    #[async_trait::async_trait]
    impl LdkServerCalls for HungChannelList {
        async fn list_channels(&self, _req: ListChannelsRequest) -> Result<ldk_server_client::ldk_server_grpc::api::ListChannelsResponse, ldk_server_client::error::LdkServerError> {
            std::future::pending().await
        }
        async fn spontaneous_send(&self, _req: ldk_server_client::ldk_server_grpc::api::SpontaneousSendRequest) -> Result<ldk_server_client::ldk_server_grpc::api::SpontaneousSendResponse, ldk_server_client::error::LdkServerError> {
            unreachable!()
        }
        async fn sign_message(&self, _req: ldk_server_client::ldk_server_grpc::api::SignMessageRequest) -> Result<ldk_server_client::ldk_server_grpc::api::SignMessageResponse, ldk_server_client::error::LdkServerError> {
            unreachable!()
        }
        async fn verify_signature(&self, _req: ldk_server_client::ldk_server_grpc::api::VerifySignatureRequest) -> Result<ldk_server_client::ldk_server_grpc::api::VerifySignatureResponse, ldk_server_client::error::LdkServerError> {
            unreachable!()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_hung_channel_list_for_opening_records_does_not_hold_up_the_tick() {
        let manager = Mutex::new(crate::stable_manager::tests::make_manager());
        let bound = Duration::from_secs(OPENINGS_RPC_TIMEOUT_SECS + 1);
        timeout(bound, record_confirmed_openings(&HungChannelList, &manager)).await.expect("gives up after its own timeout");
    }

    fn request(user_channel_id: u128, peer: &str) -> WakeSettlementRequest {
        WakeSettlementRequest {
            user_channel_id,
            channel_id: format!("channel-{user_channel_id}"),
            counterparty: peer.into(),
        }
    }

    fn lsp_to_user(user_channel_id: u128, peer: &str) -> WakeNotificationRequest {
        WakeNotificationRequest {
            node_id: peer.into(),
            direction: "lsp_to_user".into(),
            settlement: Some(request(user_channel_id, peer)),
        }
    }

    fn user_to_lsp(peer: &str) -> WakeNotificationRequest {
        WakeNotificationRequest {
            node_id: peer.into(),
            direction: "user_to_lsp".into(),
            settlement: None,
        }
    }

    fn channel(user_channel_id: u128, peer: &str, usable: bool) -> Channel {
        Channel {
            user_channel_id: user_channel_id.to_string(),
            channel_id: "current-funding-channel".into(),
            counterparty_node_id: peer.into(),
            is_usable: usable,
            ..Default::default()
        }
    }

    fn watching(watcher: &mut WakeWatcher, notifications: Vec<WakeNotificationRequest>, now: Instant) {
        for wake in watcher.accept(notifications) {
            let node_id = wake.node_id.clone();
            watcher.dispatched(&node_id, Some(wake), now);
        }
    }

    #[test]
    fn wake_follows_logical_channel_after_physical_id_changes() {
        let request = request(42, "peer");
        assert!(wake_channel_is_usable(&channel(42, "peer", true), &request));
        assert!(!wake_channel_is_usable(&channel(42, "other-peer", true), &request));
        assert!(!wake_channel_is_usable(&channel(43, "peer", true), &request));
        assert!(!wake_channel_is_usable(&channel(42, "peer", false), &request));
    }

    #[test]
    fn one_wake_per_peer_prefers_the_wallet_direction_in_either_order() {
        for notifications in [
            vec![lsp_to_user(2, "peer"), user_to_lsp("peer"), lsp_to_user(3, "other")],
            vec![user_to_lsp("peer"), lsp_to_user(3, "other"), lsp_to_user(2, "peer")],
        ] {
            let mut wakes = group_by_peer(notifications);
            wakes.sort_by(|a, b| b.node_id.cmp(&a.node_id));
            assert_eq!(
                wakes,
                vec![
                    PeerWake {
                        node_id: "peer".into(),
                        direction: "user_to_lsp".into(),
                        channels: vec![request(2, "peer")],
                    },
                    PeerWake {
                        node_id: "other".into(),
                        direction: "lsp_to_user".into(),
                        channels: vec![request(3, "other")],
                    },
                ]
            );
        }
    }

    #[tokio::test]
    async fn a_tick_tells_the_push_service_which_nodes_it_wants_to_wake() {
        let dir = tempfile::tempdir().unwrap();
        let push = service(FakeSender::new(true), dir.path(), &[]);
        share_wakes_due(&push, &[lsp_to_user(1, "peer"), user_to_lsp("wallet")]).await;
        assert!(push.lock().await.stability_wake_due("peer"));
        assert!(push.lock().await.stability_wake_due("wallet"));
        // A tick with nothing to wake clears the previous one.
        share_wakes_due(&push, &[]).await;
        assert!(!push.lock().await.stability_wake_due("peer"));
    }

    #[tokio::test]
    async fn only_a_push_accepted_now_starts_a_watch() {
        let dir = tempfile::tempdir().unwrap();
        let sender = FakeSender::new(true);
        let push = service(sender.clone(), dir.path(), &["peer"]);

        let first = dispatch_wakes(&push, vec![lsp_to_user(1, "peer")]).await;
        assert_eq!(first.len(), 1);
        // The next tick finds the peer still offline: the cooldown suppresses the push, and a
        // push sent minutes ago is no reason to start polling again.
        let second = dispatch_wakes(&push, vec![lsp_to_user(1, "peer")]).await;
        assert!(second.is_empty());
        // A wallet-driven wake has nothing for the LSP to deliver on reconnect.
        let wallet = dispatch_wakes(&push, vec![user_to_lsp("unregistered")]).await;
        assert!(wallet.is_empty());
        assert_eq!(sender.sent(), vec![("peer".to_string(), "lsp_to_user".to_string())]);
    }

    #[tokio::test]
    async fn rejected_push_starts_no_watch() {
        let dir = tempfile::tempdir().unwrap();
        let push = service(FakeSender::new(false), dir.path(), &["peer"]);

        assert!(dispatch_wakes(&push, vec![lsp_to_user(1, "peer")]).await.is_empty());
    }

    #[test]
    fn watcher_skips_a_peer_already_being_pushed_or_watched() {
        let mut watcher = WakeWatcher::default();
        let now = Instant::now();

        assert_eq!(watcher.accept(vec![lsp_to_user(1, "peer")]).len(), 1);
        assert!(watcher.accept(vec![lsp_to_user(1, "peer")]).is_empty(), "push in progress");

        watcher.dispatched("peer", Some(group_by_peer(vec![lsp_to_user(1, "peer")]).remove(0)), now);
        assert!(watcher.accept(vec![user_to_lsp("peer")]).is_empty(), "already watched");

        // A push that was not accepted frees the peer for the next tick.
        assert_eq!(watcher.accept(vec![lsp_to_user(2, "other")]).len(), 1);
        watcher.dispatched("other", None, now);
        assert!(!watcher.watching.contains_key("other"));
        assert_eq!(watcher.accept(vec![lsp_to_user(2, "other")]).len(), 1);
    }

    #[test]
    fn reconnect_ends_the_watch_once_for_the_whole_peer() {
        let mut watcher = WakeWatcher::default();
        let now = Instant::now();
        watching(&mut watcher, vec![lsp_to_user(1, "peer"), lsp_to_user(2, "peer")], now);
        watching(&mut watcher, vec![lsp_to_user(3, "other")], now);

        let offline = [channel(1, "peer", false), channel(2, "peer", false), channel(3, "other", false)];
        assert!(watcher.poll(&offline, now).is_empty());

        let online = [channel(1, "peer", false), channel(2, "peer", true), channel(3, "other", false)];
        let outcomes = watcher.poll(&online, now);
        assert_eq!(outcomes.len(), 1, "two watched channels of one peer are one settlement pass");
        assert!(matches!(&outcomes[0], WakeOutcome::Online(watch) if watch.channels.len() == 2));
        assert!(!watcher.watching.contains_key("peer"));
        assert!(watcher.watching.contains_key("other"));
        assert!(watcher.poll(&online, now).is_empty());
    }

    #[test]
    fn watch_times_out_and_frees_the_peer() {
        let mut watcher = WakeWatcher::default();
        let now = Instant::now();
        watching(&mut watcher, vec![lsp_to_user(1, "peer")], now);
        let offline = [channel(1, "peer", false)];

        let before = now + Duration::from_secs(WAKE_WATCH_TIMEOUT_SECS - 1);
        assert!(watcher.poll(&offline, before).is_empty());
        // A failed list_channels poll is an empty snapshot; the deadline still applies.
        let after = now + Duration::from_secs(WAKE_WATCH_TIMEOUT_SECS);
        let outcomes = watcher.poll(&[], after);
        assert!(matches!(outcomes.as_slice(), [WakeOutcome::TimedOut(_)]));
        assert!(watcher.watching.is_empty());
        assert_eq!(watcher.accept(vec![lsp_to_user(1, "peer")]).len(), 1);
    }

    /// A daemon state around this manager, for running the tick loop.
    fn tick_state(mgr: crate::stable_manager::StableChannelManager, dir: &std::path::Path) -> AppState {
        let mut state = crate::access::testing::offline_state_before_logins(dir, &crate::access::testing::FakeLdk::new());
        state.stable_manager = Arc::new(Mutex::new(mgr));
        state
    }

    #[tokio::test(start_paused = true)]
    async fn a_round_running_when_the_stop_comes_sends_its_top_up_and_no_other_round_starts() {
        use crate::stable_manager::tests::{settled_forwards_fixture, top_ups_sent, AUDIT_TEST_GUARD};
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // $50 on 50,000 sats is short at $90,000, so the first round sends a top-up.
        let (mgr, ldk) = settled_forwards_fixture(0, 50_000);
        let dir = tempfile::tempdir().unwrap();
        let state = tick_state(mgr, dir.path());
        // The stop comes while the top-up is on its way.
        let stopping = state.shutdown.clone();
        *ldk.send_hook.lock().unwrap() = Some(Box::new(move || stopping.begin()));
        *ldk.send_delay.lock().unwrap() = Some(Duration::from_secs(2));
        let (wakes, plans) = mpsc::unbounded_channel();
        let started = tokio::time::Instant::now();
        timeout(Duration::from_secs(3_600), ticks(&state, &ldk, || 90_000.0, wakes)).await.expect("the loop ends at its next wait");
        assert_eq!(started.elapsed(), Duration::from_secs(2), "the top-up in hand finished and no later round ran");
        assert_eq!(top_ups_sent(&ldk), 1);
        let books = stable_channels::db::Database::open(state.stable_manager.lock().await.data_dir()).unwrap();
        assert_eq!(books.stability_top_ups_in_flight().unwrap().readable.len(), 1, "booked as on its way");
        timeout(Duration::from_secs(1), watch_wakes(state.clone(), plans)).await.expect("the wake watcher ends too");
    }

    /// Run the tick loop for one round, with `as_it_waits` run after the tick has recorded confirmed openings, while its round waits for the lock; the loop is stopped before a second round.
    async fn tick_once_as_its_round_waits_for_the_lock(state: &AppState, ldk: &crate::stable_manager::tests::FakeLdkServer, price: fn() -> f64, as_it_waits: impl FnOnce()) {
        let (wakes, _plans) = mpsc::unbounded_channel();
        let manager = Arc::clone(&state.stable_manager);
        let stopping = state.shutdown.clone();
        // An event handler holds the lock, so the tick waits for it to record confirmed openings.
        let handler = state.stable_manager.lock().await;
        let (ended, ()) = tokio::join!(timeout(Duration::from_secs(3_600), ticks(state, ldk, price, wakes)), async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            // The lock is first come, first served, so this takes it between the openings record and the tick's next wait for it.
            let mut next = std::pin::pin!(manager.lock());
            tokio::select! {
                biased;
                _ = &mut next => panic!("the handler still holds the lock"),
                () = std::future::ready(()) => {},
            }
            drop(handler);
            let held = next.await;
            as_it_waits();
            drop(held);
            // The round runs before the paused clock moves on, so this stop comes after it and before the next one.
            tokio::time::sleep(Duration::from_secs(1)).await;
            stopping.begin();
        });
        ended.expect("the loop ends");
    }

    /// Run the tick loop with the stop coming after the tick has recorded confirmed openings, while its round waits for the lock.
    async fn tick_while_the_stop_comes_as_its_round_waits_for_the_lock(state: &AppState, ldk: &crate::stable_manager::tests::FakeLdkServer, price: fn() -> f64) {
        let stopping = state.shutdown.clone();
        tick_once_as_its_round_waits_for_the_lock(state, ldk, price, move || stopping.begin()).await;
    }

    /// Run one regular tick that waits for the lock behind an event's handler, which runs `ahead` before it lets go.
    async fn regular_tick_behind_a_handler(state: &AppState, ldk: &crate::stable_manager::tests::FakeLdkServer, price: impl Fn() -> f64, ahead: impl FnOnce()) {
        let (wakes, _plans) = mpsc::unbounded_channel();
        let handler = state.stable_manager.lock().await;
        let tick = regular_tick(ldk, &state.stable_manager, &state.push, &state.push_registrations, &wakes, price, &state.shutdown);
        tokio::join!(crate::shutdown::tests::within_real_time(Duration::from_secs(30), tick), async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            ahead();
            drop(handler);
        });
    }

    /// Sats of every stability top-up the node was asked to send; a SYNC carries 1 msat.
    fn top_up_sats(ldk: &crate::stable_manager::tests::FakeLdkServer) -> Vec<u64> {
        ldk.sends.lock().unwrap().iter().filter(|send| send.amount_msat > 1).map(|send| send.amount_msat / 1000).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_tick_that_waited_for_the_lock_plans_at_the_price_read_once_it_holds_it() {
        use crate::stable_manager::tests::{settled_forwards_fixture, AUDIT_TEST_GUARD};
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // $50 on 50,000 sats is at par at $100,000 and 5,555 sats short at $90,000.
        let cases: [(f64, f64, &[u64]); 3] = [(90_000.0, 100_000.0, &[]), (100_000.0, 90_000.0, &[5_555]), (0.0, 90_000.0, &[5_555])];
        for (early, late, due) in cases {
            let (mgr, ldk) = settled_forwards_fixture(0, 50_000);
            let dir = tempfile::tempdir().unwrap();
            let state = tick_state(mgr, dir.path());
            let feed = std::cell::Cell::new(early);
            regular_tick_behind_a_handler(&state, &ldk, || feed.get(), || feed.set(late)).await;
            assert_eq!(top_up_sats(&ldk), due, "a tick started at ${early} that got the lock at ${late}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_tick_loop_prices_its_round_once_the_round_holds_the_lock() {
        use crate::stable_manager::tests::{settled_forwards_fixture, AUDIT_TEST_GUARD};
        use std::sync::atomic::{AtomicU64, Ordering};
        // This test's own feed: the loop takes a plain function.
        static FEED: AtomicU64 = AtomicU64::new(0);
        fn feed() -> f64 {
            f64::from_bits(FEED.load(Ordering::SeqCst))
        }
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // $50 on 50,000 sats is at par at $100,000 and 5,555 sats short at $90,000.
        let cases: [(f64, f64, &[u64]); 2] = [(90_000.0, 100_000.0, &[]), (100_000.0, 90_000.0, &[5_555])];
        for (early, late, due) in cases {
            let (mgr, ldk) = settled_forwards_fixture(0, 50_000);
            let dir = tempfile::tempdir().unwrap();
            let state = tick_state(mgr, dir.path());
            FEED.store(early.to_bits(), Ordering::SeqCst);
            tick_once_as_its_round_waits_for_the_lock(&state, &ldk, feed, || FEED.store(late.to_bits(), Ordering::SeqCst)).await;
            assert!(ldk.list_channels_calls.load(Ordering::SeqCst) > 1, "the round ran: the openings record was not the only one to ask LDK Server");
            assert_eq!(top_up_sats(&ldk), due, "a round the loop started at ${early} that got the lock at ${late}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_price_withdrawn_while_the_tick_waits_for_the_lock_leaves_what_a_cold_price_does() {
        use crate::stable_manager::tests::{saved_target_and_backing, top_up_in_flight, AUDIT_TEST_GUARD, COUNTERPARTY_HEX, USER_CHANNEL_ID_DECIMAL};
        use ldk_server_client::ldk_server_grpc::types::{Payment, PaymentStatus};
        use std::sync::atomic::Ordering;
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        for withdrawn in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            // A $50 channel with a 12,500-sat top-up on its way, which the node now reports claimed.
            let (mgr, ldk, _push) = top_up_in_flight().await;
            let books = stable_channels::db::Database::open(mgr.data_dir()).unwrap();
            let in_flight = books.stability_top_ups_in_flight().unwrap().readable;
            assert_eq!(in_flight.len(), 1);
            *ldk.payments.lock().unwrap() = vec![Payment {
                payment_id: in_flight[0].payment_id.clone(), amount_msat: Some(12_500_000), direction: 1, status: PaymentStatus::Succeeded as i32, ..Default::default()
            }];
            let dir = tempfile::tempdir().unwrap();
            let state = tick_state(mgr, dir.path());
            // The tick before this one left a wake due, and the peer's channel has not been shared yet.
            share_wakes_due(&state.push, &[lsp_to_user(1, "peer")]).await;
            let peer = COUNTERPARTY_HEX.to_ascii_lowercase();
            assert!(!state.push_registrations.has_channel(&peer));
            let (listed, sent) = (ldk.list_channels_calls.load(Ordering::SeqCst), ldk.send_calls.load(Ordering::SeqCst));
            // $80,000 when the tick starts, and no price by the time it holds the lock.
            let feed = std::cell::Cell::new(80_000.0);
            regular_tick_behind_a_handler(&state, &ldk, || feed.get(), || feed.set(withdrawn)).await;
            let mgr = state.stable_manager.lock().await;
            assert!(books.stability_top_ups_in_flight().unwrap().readable.is_empty(), "the claimed top-up is booked without a price ({withdrawn})");
            assert_eq!(saved_target_and_backing(&mgr, USER_CHANNEL_ID_DECIMAL), (50.0, 62_500));
            assert!(state.push_registrations.has_channel(&peer), "the peers are shared ({withdrawn})");
            assert!(!state.push.lock().await.stability_wake_due("peer"), "no wake is due after a tick without a plan ({withdrawn})");
            assert_eq!(ldk.list_channels_calls.load(Ordering::SeqCst), listed, "no plan and no books pass asked the node for its channels ({withdrawn})");
            assert_eq!(ldk.send_calls.load(Ordering::SeqCst), sent, "nothing is sent ({withdrawn})");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_price_withdrawn_while_the_tick_waits_for_the_lock_sends_no_top_up_and_loads_nothing() {
        use crate::stable_manager::tests::{fifty_dollars_then_restart, settled_forwards_fixture, AUDIT_TEST_GUARD};
        use std::sync::atomic::Ordering;
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // $50 on 50,000 sats is short at the $90,000 the tick started at.
        let (mgr, ldk) = settled_forwards_fixture(0, 50_000);
        let dir = tempfile::tempdir().unwrap();
        let state = tick_state(mgr, dir.path());
        let feed = std::cell::Cell::new(90_000.0);
        regular_tick_behind_a_handler(&state, &ldk, || feed.get(), || feed.set(0.0)).await;
        assert_eq!(top_up_sats(&ldk), Vec::<u64>::new(), "no top-up goes out at a price the feed has withdrawn");

        // A restarted daemon whose list isn't loaded: a round would load it first, and a tick without a price does not.
        let (mgr, ldk) = fifty_dollars_then_restart().await;
        let dir = tempfile::tempdir().unwrap();
        let state = tick_state(mgr, dir.path());
        let listed = ldk.list_channels_calls.load(Ordering::SeqCst);
        let feed = std::cell::Cell::new(90_000.0);
        regular_tick_behind_a_handler(&state, &ldk, || feed.get(), || feed.set(0.0)).await;
        assert_eq!(ldk.list_channels_calls.load(Ordering::SeqCst), listed, "the node is not asked for its channels");
        assert!(!state.stable_manager.lock().await.is_hydrated(), "no load starts without a price");
        assert!(ldk.sends.lock().unwrap().is_empty());
    }

    /// One poll of a watched peer found usable, with its pass waiting for the lock behind an event's handler, which runs `ahead` before it lets go.
    async fn woken_peer_pass_behind_a_handler(state: &AppState, ldk: &crate::stable_manager::tests::FakeLdkServer, price: impl Fn() -> f64, ahead: impl FnOnce()) {
        use crate::stable_manager::tests::{COUNTERPARTY_HEX, USER_CHANNEL_ID_DECIMAL};
        let mut watcher = WakeWatcher::default();
        watching(&mut watcher, vec![lsp_to_user(USER_CHANNEL_ID_DECIMAL.parse().unwrap(), COUNTERPARTY_HEX)], Instant::now());
        let handler = state.stable_manager.lock().await;
        tokio::join!(crate::shutdown::tests::within_real_time(Duration::from_secs(30), settle_reconnected(state, ldk, price, &mut watcher)), async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            ahead();
            drop(handler);
        });
        assert!(watcher.watching.is_empty(), "the peer was found usable");
    }

    #[tokio::test(start_paused = true)]
    async fn a_woken_peers_pass_that_waited_for_the_lock_plans_at_the_price_read_once_it_holds_it() {
        use crate::stable_manager::tests::{settled_forwards_fixture, AUDIT_TEST_GUARD};
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // $50 on 50,000 sats is at par at $100,000 and 5,555 sats short at $90,000; a price withdrawn or not a number is no price.
        let cases: [(f64, f64, &[u64]); 5] =
            [(90_000.0, 100_000.0, &[]), (100_000.0, 90_000.0, &[5_555]), (0.0, 90_000.0, &[5_555]), (90_000.0, 0.0, &[]), (90_000.0, f64::NAN, &[])];
        for (early, late, due) in cases {
            let (mgr, ldk) = settled_forwards_fixture(0, 50_000);
            let dir = tempfile::tempdir().unwrap();
            let state = tick_state(mgr, dir.path());
            let feed = std::cell::Cell::new(early);
            woken_peer_pass_behind_a_handler(&state, &ldk, || feed.get(), || feed.set(late)).await;
            assert_eq!(top_up_sats(&ldk), due, "a pass started at ${early} that got the lock at ${late}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_woken_peers_pass_whose_price_is_withdrawn_while_it_waits_for_the_lock_asks_the_node_nothing() {
        use crate::stable_manager::tests::{top_up_in_flight, AUDIT_TEST_GUARD};
        use std::sync::atomic::Ordering;
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        for withdrawn in [0.0, f64::NAN] {
            // A top-up is on its way, which a pass with a price would look up before it plans.
            let (mgr, ldk, _push) = top_up_in_flight().await;
            let dir = tempfile::tempdir().unwrap();
            let state = tick_state(mgr, dir.path());
            let (listed, asked, sent) = (ldk.list_channels_calls.load(Ordering::SeqCst), ldk.payment_lookups.load(Ordering::SeqCst), ldk.send_calls.load(Ordering::SeqCst));
            let feed = std::cell::Cell::new(80_000.0);
            woken_peer_pass_behind_a_handler(&state, &ldk, || feed.get(), || feed.set(withdrawn)).await;
            assert_eq!(ldk.list_channels_calls.load(Ordering::SeqCst), listed + 1, "only the poll itself asked for the channels ({withdrawn})");
            assert_eq!(ldk.payment_lookups.load(Ordering::SeqCst), asked, "no top-up is looked up without a price ({withdrawn})");
            assert_eq!(ldk.send_calls.load(Ordering::SeqCst), sent, "nothing is sent ({withdrawn})");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_tick_waiting_for_the_lock_when_the_stop_comes_starts_no_round() {
        use crate::stable_manager::tests::{settled_forwards_fixture, top_ups_sent, AUDIT_TEST_GUARD};
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mgr, ldk) = settled_forwards_fixture(0, 50_000);
        let dir = tempfile::tempdir().unwrap();
        let state = tick_state(mgr, dir.path());
        tick_while_the_stop_comes_as_its_round_waits_for_the_lock(&state, &ldk, || 90_000.0).await;
        assert_eq!(top_ups_sent(&ldk), 0, "no round starts once a stop is asked for");
    }

    #[tokio::test(start_paused = true)]
    async fn a_tick_waiting_for_the_lock_when_the_stop_comes_loads_nothing() {
        use crate::stable_manager::tests::{fifty_dollars_then_restart, AUDIT_TEST_GUARD};
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // A restarted daemon whose list isn't loaded, so a round would load it first, and a load can send a startup SYNC.
        let (mgr, ldk) = fifty_dollars_then_restart().await;
        let dir = tempfile::tempdir().unwrap();
        let state = tick_state(mgr, dir.path());
        let listed = ldk.list_channels_calls.load(std::sync::atomic::Ordering::SeqCst);
        tick_while_the_stop_comes_as_its_round_waits_for_the_lock(&state, &ldk, || 90_000.0).await;
        assert_eq!(ldk.list_channels_calls.load(std::sync::atomic::Ordering::SeqCst), listed + 1, "only the openings record asked LDK Server");
        assert!(!state.stable_manager.lock().await.is_hydrated(), "no load starts once a stop is asked for");
        assert!(ldk.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_peer_that_comes_back_after_the_stop_gets_no_round() {
        use crate::stable_manager::tests::{settled_forwards_fixture, top_ups_sent, AUDIT_TEST_GUARD, COUNTERPARTY_HEX, USER_CHANNEL_ID_DECIMAL};
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // $50 on 50,000 sats is short at $90,000, so a round for this peer would send a top-up.
        let (mgr, ldk) = settled_forwards_fixture(0, 50_000);
        let dir = tempfile::tempdir().unwrap();
        let state = tick_state(mgr, dir.path());
        let mut watcher = WakeWatcher::default();
        watching(&mut watcher, vec![lsp_to_user(USER_CHANNEL_ID_DECIMAL.parse().unwrap(), COUNTERPARTY_HEX)], Instant::now());
        // The peer is found usable in the poll that runs as the stop comes.
        let stopping = state.shutdown.clone();
        *ldk.list_channels_hook.lock().unwrap() = Some(Box::new(move || stopping.begin()));
        timeout(Duration::from_secs(10), settle_reconnected(&state, &ldk, || 90_000.0, &mut watcher)).await.expect("the poll ends");
        assert_eq!(ldk.list_channels_calls.load(std::sync::atomic::Ordering::SeqCst), 1, "the poll ran");
        assert!(watcher.watching.is_empty(), "the peer was found usable");
        assert_eq!(top_ups_sent(&ldk), 0, "no round starts once a stop is asked for");
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_poll_waiting_for_the_lock_when_the_stop_comes_starts_no_round() {
        use crate::stable_manager::tests::{settled_forwards_fixture, top_ups_sent, AUDIT_TEST_GUARD, COUNTERPARTY_HEX, USER_CHANNEL_ID_DECIMAL};
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // $50 on 50,000 sats is short at $90,000, so a round for this peer would send a top-up.
        let (mgr, ldk) = settled_forwards_fixture(0, 50_000);
        let dir = tempfile::tempdir().unwrap();
        let state = tick_state(mgr, dir.path());
        let mut watcher = WakeWatcher::default();
        watching(&mut watcher, vec![lsp_to_user(USER_CHANNEL_ID_DECIMAL.parse().unwrap(), COUNTERPARTY_HEX)], Instant::now());
        // An event's handler holds the lock as the stop comes.
        let holder = state.stable_manager.lock().await;
        let stopping = state.shutdown.clone();
        let ((), ()) = tokio::join!(
            crate::shutdown::tests::within_real_time(Duration::from_secs(30), settle_reconnected(&state, &ldk, || 90_000.0, &mut watcher)),
            async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                stopping.begin();
                drop(holder);
            },
        );
        assert!(watcher.watching.is_empty(), "the peer was found usable");
        assert_eq!(top_ups_sent(&ldk), 0, "no round starts once a stop is asked for");
    }

    #[tokio::test(start_paused = true)]
    async fn a_tick_with_a_cold_price_waiting_for_the_lock_when_the_stop_comes_looks_nothing_up() {
        use crate::stable_manager::tests::{top_up_in_flight, AUDIT_TEST_GUARD};
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // A top-up is on its way, which a tick with a cold price would look up and book.
        let (mgr, ldk, _push) = top_up_in_flight().await;
        let dir = tempfile::tempdir().unwrap();
        let state = tick_state(mgr, dir.path());
        let asked = ldk.payment_lookups.load(std::sync::atomic::Ordering::SeqCst);
        tick_while_the_stop_comes_as_its_round_waits_for_the_lock(&state, &ldk, || 0.0).await;
        assert_eq!(ldk.payment_lookups.load(std::sync::atomic::Ordering::SeqCst), asked, "no top-up is looked up once a stop is asked for");
    }

    #[tokio::test]
    async fn the_wake_watcher_ends_at_the_stop_while_the_tick_still_finishes() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let state = crate::access::testing::offline_state_before_logins(dir.path(), &crate::access::testing::FakeLdk::new());
        // An event handler holds the lock, so the tick waits for it and keeps its sender to the watcher open.
        let handler = state.stable_manager.lock().await;
        let mut workers = JoinSet::new();
        spawn(state.clone(), &mut workers);
        tokio::time::sleep(Duration::from_millis(200)).await;
        state.shutdown.begin();
        // Only the watcher can end while the tick waits; one left running could still settle a woken peer after the stop.
        let ended = crate::shutdown::tests::within_real_time(Duration::from_secs(10), workers.join_next()).await;
        assert!(ended.expect("a worker ended").is_ok());
        assert_eq!(workers.len(), 1, "the tick still waits for the lock");
        drop(handler);
        let ended = crate::shutdown::tests::within_real_time(Duration::from_secs(10), workers.join_next()).await;
        assert!(ended.expect("the tick ended").is_ok());
    }

    #[tokio::test]
    async fn the_wake_watcher_starts_no_push_once_a_stop_is_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = crate::access::testing::offline_state_before_logins(dir.path(), &crate::access::testing::FakeLdk::new());
        let sender = FakeSender::new(true);
        state.push = service(sender.clone(), dir.path(), &["peer"]);
        // The tick still holds its sender, and a wake is queued as the stop comes.
        let (wakes, plans) = mpsc::unbounded_channel();
        state.shutdown.begin();
        wakes.send(vec![lsp_to_user(42, "peer")]).unwrap();
        timeout(Duration::from_secs(10), watch_wakes(state.clone(), plans)).await.expect("the watcher ends at the stop while a sender is still open");
        assert!(sender.sent().is_empty(), "no push starts once a stop is asked for");
        drop(wakes);
    }
}
