//! REST proxies for LDK Server channel-management endpoints (open/close/splice/config).

use axum::body::Bytes;
use axum::extract::State;
use axum::Extension;
use axum::response::Response;

use ldk_server_client::ldk_server_grpc::api::{
    CloseChannelRequest, ForceCloseChannelRequest, OpenChannelRequest, SpliceInRequest,
    SpliceOutRequest, UpdateChannelConfigRequest,
};

use ldk_server_client::ldk_server_grpc::error::ErrorCode;

use crate::access::sessions::Caller;
use crate::handlers::{decode_body, error_response, map_grpc_error, ok_response};
use crate::state::AppState;

pub async fn open_channel(Extension(caller): Extension<Caller>, body: Bytes) -> Response {
    let req: OpenChannelRequest = match decode_body(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    match caller.ldk.open_channel(req).await {
        Ok(resp) => ok_response(resp),
        Err(e) => map_grpc_error(e),
    }
}

pub async fn close_channel(Extension(caller): Extension<Caller>, body: Bytes) -> Response {
    let req: CloseChannelRequest = match decode_body(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    match caller.ldk.close_channel(req).await {
        Ok(resp) => ok_response(resp),
        Err(e) => map_grpc_error(e),
    }
}

pub async fn force_close_channel(Extension(caller): Extension<Caller>, body: Bytes) -> Response {
    let req: ForceCloseChannelRequest = match decode_body(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    match caller.ldk.force_close_channel(req).await {
        Ok(resp) => ok_response(resp),
        Err(e) => map_grpc_error(e),
    }
}

pub async fn splice_in(State(state): State<AppState>, body: Bytes) -> Response {
    let req: SpliceInRequest = match decode_body(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    splice_in_noted(&state.db, state.ldk_server.as_ref(), req, crate::revenue::now_secs()).await
}

/// The operator's splice-in, noted as one before it is made.
pub(crate) async fn splice_in_noted(
    db: &stable_channels::db::Database,
    ldk: &dyn crate::stable_manager::LdkServerCalls,
    req: SpliceInRequest,
    now: i64,
) -> Response {
    // A queued splice-in the job is working on, or whose last call may still be pending on the node, owns the channel: a manual one now would splice twice, or be taken for the queued one's lock. Otherwise the call is noted before it is made, in the same transaction as that check, so a queued request waits until the channel shows this splice through, locked or gone.
    let user_channel_id = req.user_channel_id.clone();
    // All the wallet's funds names no amount, so its press fits a splice-in of any size.
    let amount_sats = match req.amount {
        Some(ldk_server_client::ldk_server_grpc::api::splice_in_request::Amount::SpliceAmountSats(sats)) => Some(sats),
        _ => None,
    };
    let press = match crate::queued_splice::before_manual_splice(db, ldk, &user_channel_id, stable_channels::db::SpliceDirection::In, amount_sats, now).await {
        Ok(press) => press,
        Err(message) => return error_response(ErrorCode::InvalidRequestError, format!("the splice-in was not made: {message}")),
    };
    match ldk.splice_in(req).await {
        Ok(resp) => ok_response(resp),
        Err(e) => {
            crate::queued_splice::after_manual_splice_failed(db, &user_channel_id, &press, &e);
            map_grpc_error(e)
        }
    }
}

pub async fn splice_out(State(state): State<AppState>, Extension(caller): Extension<Caller>, body: Bytes) -> Response {
    let req: SpliceOutRequest = match decode_body(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    splice_out_noted(&state.db, state.ldk_server.as_ref(), caller.ldk.as_ref(), req, crate::revenue::now_secs()).await
}

/// The operator's splice-out, noted before it is made as a splice-in by hand is, so its lock is taken for the LSP's whatever events reach the daemon; a queued splice-in that holds the channel refuses it. The daemon's `ldk` reads the channel; the splice goes out with the `caller`'s token.
pub(crate) async fn splice_out_noted(
    db: &stable_channels::db::Database,
    ldk: &dyn crate::stable_manager::LdkServerCalls,
    caller: &dyn crate::stable_manager::LdkServerCalls,
    req: SpliceOutRequest,
    now: i64,
) -> Response {
    let user_channel_id = req.user_channel_id.clone();
    let press = match crate::queued_splice::before_manual_splice(db, ldk, &user_channel_id, stable_channels::db::SpliceDirection::Out, Some(req.splice_amount_sats), now).await {
        Ok(press) => press,
        Err(message) => return error_response(ErrorCode::InvalidRequestError, format!("the splice-out was not made: {message}")),
    };
    match caller.splice_out(req).await {
        Ok(resp) => ok_response(resp),
        Err(e) => {
            crate::queued_splice::after_manual_splice_failed(db, &user_channel_id, &press, &e);
            map_grpc_error(e)
        }
    }
}

pub async fn update_channel_config(Extension(caller): Extension<Caller>, body: Bytes) -> Response {
    let req: UpdateChannelConfigRequest = match decode_body(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    match caller.ldk.update_channel_config(req).await {
        Ok(resp) => ok_response(resp),
        Err(e) => map_grpc_error(e),
    }
}
