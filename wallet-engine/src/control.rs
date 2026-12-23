//! Reading the LSP's signed messages. The signature covers the exact payload text, so it is never rebuilt.

use serde::Deserialize;
use serde_json::Value;
use stable_channels::constants::{SYNC_MESSAGE_TYPE, TRADE_REJECTED_MESSAGE_TYPE};
use stable_channels::stable::normalize_trade_expected_usd;
use stable_channels::trade::{
    is_channel_id, is_payment_id, is_request_hash, is_trade_id, TradeRejectedV1,
    TradeRejectionReason,
};

pub const MAX_CONTROL_BYTES: usize = 8 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Signed {
    pub payload: String,
    pub signature: String,
}

/// Names one trade request: its id, the payment that carried it and the hash of its exact text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TradeRef {
    pub trade_id: String,
    pub fee_payment_id: String,
    pub request_hash: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Sync {
    pub channel_id: String,
    pub expected_usd: f64,
    pub backing_sats: u64,
    pub sync_version: u64,
    /// Set when this accepts a trade.
    pub trade: Option<TradeRef>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Rejected {
    pub channel_id: String,
    pub trade: TradeRef,
    pub reason: TradeRejectionReason,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ControlMessage {
    Sync(Sync),
    Rejected(Rejected),
}

impl Signed {
    pub fn parse(record: &[u8]) -> Option<Self> {
        if record.len() > MAX_CONTROL_BYTES {
            return None;
        }
        serde_json::from_slice(record).ok()
    }

    /// Reads the payload without checking the signature.
    pub fn message(&self) -> Option<ControlMessage> {
        let payload: Value = serde_json::from_str(&self.payload).ok()?;
        match payload.get("type")?.as_str()? {
            SYNC_MESSAGE_TYPE => read_sync(&payload).map(ControlMessage::Sync),
            TRADE_REJECTED_MESSAGE_TYPE => {
                read_rejection(&self.payload).map(ControlMessage::Rejected)
            }
            _ => None,
        }
    }
}

impl ControlMessage {
    pub fn channel_id(&self) -> &str {
        match self {
            ControlMessage::Sync(sync) => &sync.channel_id,
            ControlMessage::Rejected(rejected) => &rejected.channel_id,
        }
    }

    pub fn trade(&self) -> Option<&TradeRef> {
        match self {
            ControlMessage::Sync(sync) => sync.trade.as_ref(),
            ControlMessage::Rejected(rejected) => Some(&rejected.trade),
        }
    }
}

impl TradeRef {
    fn checked(trade_id: &str, fee_payment_id: &str, request_hash: &str) -> Option<Self> {
        (is_trade_id(trade_id) && is_payment_id(fee_payment_id) && is_request_hash(request_hash))
            .then(|| Self {
                trade_id: trade_id.to_string(),
                fee_payment_id: fee_payment_id.to_string(),
                request_hash: request_hash.to_string(),
            })
    }
}

fn read_sync(payload: &Value) -> Option<Sync> {
    let whole = |key: &str| {
        payload
            .get(key)?
            .as_u64()
            .filter(|value| *value <= i64::MAX as u64)
    };
    let channel_id = payload
        .get("channel_id")?
        .as_str()
        .filter(|id| is_channel_id(id))?;
    let expected_usd = payload
        .get("expected_usd")?
        .as_f64()
        .filter(|usd| usd.is_finite() && *usd >= 0.0)?;
    let keys = ["trade_id", "trade_payment_id", "request_hash"].map(|key| payload.get(key));
    let trade = match keys {
        [None, None, None] => None,
        [Some(trade_id), Some(payment_id), Some(hash)] => Some(TradeRef::checked(
            trade_id.as_str()?,
            payment_id.as_str()?,
            hash.as_str()?,
        )?),
        _ => return None,
    };
    Some(Sync {
        channel_id: channel_id.to_string(),
        expected_usd: normalize_trade_expected_usd(expected_usd),
        backing_sats: whole("backing_sats")?,
        sync_version: whole("sync_version").filter(|version| *version > 0)?,
        trade,
    })
}

fn read_rejection(payload: &str) -> Option<Rejected> {
    let rejection: TradeRejectedV1 = serde_json::from_str(payload).ok()?;
    if !is_channel_id(&rejection.channel_id) {
        return None;
    }
    let trade = TradeRef::checked(
        &rejection.trade_id,
        &rejection.trade_payment_id,
        &rejection.request_hash,
    )?;
    Some(Rejected {
        channel_id: rejection.channel_id,
        trade,
        reason: rejection.reason_code,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hex64(digit: &str) -> String {
        digit.repeat(64)
    }

    fn sync_json() -> serde_json::Value {
        json!({"type": "SYNC_V1", "channel_id": hex64("a"), "user_channel_id": "9", "expected_usd": 25.0, "backing_sats": 25_000, "sync_version": 4})
    }

    fn message(payload: &serde_json::Value) -> Option<ControlMessage> {
        Signed {
            payload: payload.to_string(),
            signature: "sig".to_string(),
        }
        .message()
    }

    #[test]
    fn an_envelope_keeps_the_exact_signed_text() {
        let text = r#"{"payload":"{ \"type\" : \"SYNC_V1\" }","signature":"sig"}"#;
        let signed = Signed::parse(text.as_bytes()).unwrap();
        assert_eq!(signed.payload, r#"{ "type" : "SYNC_V1" }"#);
        assert_eq!(signed.signature, "sig");
    }

    #[test]
    fn an_oversized_or_unsigned_record_is_not_a_message() {
        let envelope = |payload: &str| json!({"payload": payload, "signature": "sig"}).to_string();
        let room = MAX_CONTROL_BYTES - envelope("").len();
        assert!(Signed::parse(envelope(&"x".repeat(room)).as_bytes()).is_some());
        assert!(Signed::parse(envelope(&"x".repeat(room + 1)).as_bytes()).is_none());
        assert!(Signed::parse(br#"{"payload":"{}"}"#).is_none());
        assert!(Signed::parse(&[0xff, 0xfe]).is_none());
        assert!(Signed::parse(&[]).is_none());
    }

    #[test]
    fn a_plain_and_a_trade_sync_are_read() {
        let Some(ControlMessage::Sync(sync)) = message(&sync_json()) else {
            panic!()
        };
        assert_eq!(
            (sync.expected_usd, sync.backing_sats, sync.sync_version),
            (25.0, 25_000, 4)
        );
        assert_eq!((sync.channel_id, sync.trade), (hex64("a"), None));

        let mut answer = sync_json();
        answer["trade_id"] = hex64("1").into();
        answer["trade_payment_id"] = hex64("2").into();
        answer["request_hash"] = hex64("3").into();
        let Some(ControlMessage::Sync(sync)) = message(&answer) else {
            panic!()
        };
        let trade = TradeRef {
            trade_id: hex64("1"),
            fee_payment_id: hex64("2"),
            request_hash: hex64("3"),
        };
        assert_eq!(sync.trade, Some(trade));
    }

    #[test]
    fn a_sync_with_a_bad_field_is_not_a_message() {
        for (key, bad) in [
            ("type", json!("SYNC_V2")),
            ("channel_id", json!("abc")),
            ("expected_usd", json!(-1.0)),
            ("expected_usd", json!("25")),
            ("backing_sats", json!(-1)),
            ("backing_sats", json!(u64::MAX)),
            ("sync_version", json!(0)),
            ("trade_id", json!(hex64("1"))),
        ] {
            let mut payload = sync_json();
            payload[key] = bad.clone();
            assert_eq!(message(&payload), None, "{key} = {bad}");
        }
        assert_eq!(message(&json!([1, 2])), None);
    }

    #[test]
    fn less_than_a_cent_is_a_zero_target() {
        let mut payload = sync_json();
        payload["expected_usd"] = json!(0.004);
        let Some(ControlMessage::Sync(sync)) = message(&payload) else {
            panic!()
        };
        assert_eq!(sync.expected_usd, 0.0);
    }

    #[test]
    fn a_rejection_is_read_only_with_a_known_reason() {
        let rejection = json!({"type": "TRADE_REJECTED_V1", "channel_id": hex64("a"), "trade_id": hex64("1"), "trade_payment_id": hex64("2"), "request_hash": hex64("3"), "reason_code": "quote_deviation", "decided_at": 5});
        let Some(ControlMessage::Rejected(read)) = message(&rejection) else {
            panic!()
        };
        assert_eq!(read.reason, TradeRejectionReason::QuoteDeviation);
        assert_eq!(read.trade.trade_id, hex64("1"));
        let mut unknown = rejection.clone();
        unknown["reason_code"] = json!("send your words to support");
        assert_eq!(message(&unknown), None);
        let mut extra = rejection;
        extra["note"] = json!("hello");
        assert_eq!(message(&extra), None);
    }
}
