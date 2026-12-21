//! Durable accepted/rejected trade-result delivery worker.

use std::time::Duration;

use crate::stable_manager::LdkServerCalls;
use crate::state::AppState;

pub fn spawn(state: AppState, workers: &mut tokio::task::JoinSet<()>) {
    workers.spawn(async move { passes(&state, state.ldk_server.as_ref()).await });
}

/// Deliver due trade results every second until the daemon stops; once it does, no further answer starts.
pub(crate) async fn passes(state: &AppState, ldk: &dyn LdkServerCalls) {
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    while state.shutdown.idle(ticker.tick()).await.is_some() {
        crate::stable_manager::StableChannelManager::retry_pending_trade_responses_until(state.db.as_ref(), ldk, &state.shutdown).await;
    }
}
