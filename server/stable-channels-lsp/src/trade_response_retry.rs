//! Durable accepted/rejected trade-result delivery worker, and the automatic refunds of fees of trades refused for want of a price.

use std::sync::Arc;
use std::time::Duration;

use stable_channels::db::Database;

use crate::revenue::RevenueStore;
use crate::stable_manager::LdkServerCalls;
use crate::state::AppState;

pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            run_pass(&state.db, state.ldk_server.as_ref(), &state.revenue, crate::revenue::now_secs()).await;
        }
    });
}

/// One pass of the worker: deliver due trade results, then send due automatic fee refunds, asking for new revenue figures after a send.
pub(crate) async fn run_pass(db: &Arc<Database>, ldk: &dyn LdkServerCalls, revenue: &RevenueStore, now: i64) {
    crate::stable_manager::StableChannelManager::retry_pending_trade_responses(db.as_ref(), ldk).await;
    if crate::revenue::run_due_trade_fee_auto_refunds(db, ldk, now).await {
        revenue.request_rebuild();
    }
}
