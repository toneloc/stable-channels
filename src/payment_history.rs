//! Complete payment-history reads. Partial history must never authorize accounting changes.

use ldk_node::payment::{
    PageToken, PaymentDetails, PaymentDetailsPage, PaymentDirection, PaymentKind,
};
use ldk_node::Node;
use std::collections::HashSet;

const MAX_HISTORY_PAGES: usize = 10_000;

pub fn list_all_payments(node: &Node) -> Result<Vec<PaymentDetails>, String> {
    collect_payment_pages(|token| node.list_payments(token).map_err(|e| e.to_string()))
}

fn collect_payment_pages(
    mut fetch: impl FnMut(Option<PageToken>) -> Result<PaymentDetailsPage, String>,
) -> Result<Vec<PaymentDetails>, String> {
    let mut payments = Vec::new();
    let mut token = None;
    let mut seen_tokens = HashSet::new();
    for _ in 0..MAX_HISTORY_PAGES {
        let page = fetch(token)?;
        payments.extend(page.payments);
        match page.next_page_token {
            None => return Ok(payments),
            Some(next) => {
                if !seen_tokens.insert(next.as_str().to_owned()) {
                    return Err("payment history repeated a page token".into());
                }
                token = Some(next);
            }
        }
    }
    Err("payment history exceeded the page limit".into())
}

/// Node 0.8 returns newest-created payments first, independently of update timestamps.
pub fn latest_inbound_onchain_txid(payments: &[PaymentDetails]) -> Option<String> {
    payments.iter().find_map(|payment| match &payment.kind {
        PaymentKind::Onchain { txid, .. } if payment.direction == PaymentDirection::Inbound => {
            Some(txid.to_string())
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ldk_node::bitcoin::{hashes::Hash, Txid};
    use ldk_node::lightning::ln::channelmanager::PaymentId;
    use ldk_node::payment::{ConfirmationStatus, PaymentStatus};

    fn payment(byte: u8) -> PaymentDetails {
        PaymentDetails {
            id: PaymentId([byte; 32]),
            kind: PaymentKind::Onchain {
                txid: Txid::from_byte_array([byte; 32]),
                status: ConfirmationStatus::Unconfirmed,
                tx_type: None,
            },
            amount_msat: Some(1000),
            fee_paid_msat: None,
            direction: PaymentDirection::Inbound,
            status: PaymentStatus::Pending,
            latest_update_timestamp: 100,
        }
    }

    #[test]
    fn follows_short_and_empty_pages_until_no_token() {
        let mut calls = 0;
        let payments = collect_payment_pages(|token| {
            let expected = (calls > 0).then(|| PageToken::new(calls.to_string()));
            assert_eq!(token, expected);
            calls += 1;
            Ok(PaymentDetailsPage {
                payments: if calls == 2 {
                    vec![]
                } else {
                    vec![payment(calls as u8)]
                },
                next_page_token: (calls < 3).then(|| PageToken::new(calls.to_string())),
            })
        })
        .unwrap();
        assert_eq!(calls, 3);
        assert_eq!(payments.len(), 2);
        assert_eq!(payments[1].id, PaymentId([3; 32]));
    }

    #[test]
    fn later_failure_never_returns_partial_history() {
        let result = collect_payment_pages(|token| match token {
            None => Ok(PaymentDetailsPage {
                payments: vec![payment(1)],
                next_page_token: Some(PageToken::new("next".into())),
            }),
            Some(_) => Err("storage unavailable".into()),
        });
        assert_eq!(result.unwrap_err(), "storage unavailable");
    }

    #[test]
    fn pending_lightning_payment_on_later_page_is_retained() {
        let mut pending = payment(2);
        pending.direction = PaymentDirection::Outbound;
        pending.kind = PaymentKind::Spontaneous {
            hash: ldk_node::lightning::types::payment::PaymentHash([2; 32]),
            preimage: None,
        };
        let payments = collect_payment_pages(|token| {
            Ok(match token {
                None => PaymentDetailsPage {
                    payments: vec![payment(1)],
                    next_page_token: Some(PageToken::new("older".into())),
                },
                Some(_) => PaymentDetailsPage {
                    payments: vec![pending.clone()],
                    next_page_token: None,
                },
            })
        })
        .unwrap();
        assert!(payments
            .iter()
            .any(|p| p.direction == PaymentDirection::Outbound
                && p.status == PaymentStatus::Pending
                && !matches!(p.kind, PaymentKind::Onchain { .. })));
    }

    #[test]
    fn repeated_token_and_unbounded_history_fail_closed() {
        let repeated = collect_payment_pages(|_| {
            Ok(PaymentDetailsPage {
                payments: vec![],
                next_page_token: Some(PageToken::new("same".into())),
            })
        });
        assert!(repeated.unwrap_err().contains("repeated"));
        let mut calls = 0;
        let unbounded = collect_payment_pages(|_| {
            calls += 1;
            Ok(PaymentDetailsPage {
                payments: vec![],
                next_page_token: Some(PageToken::new(calls.to_string())),
            })
        });
        assert!(unbounded.unwrap_err().contains("limit"));
        assert_eq!(calls, MAX_HISTORY_PAGES);
    }

    #[test]
    fn explorer_uses_newest_created_inbound_not_oldest_or_last_updated() {
        let newest = payment(3);
        let mut older = payment(2);
        older.latest_update_timestamp = 1000;
        let mut outbound = payment(4);
        outbound.direction = PaymentDirection::Outbound;
        assert_eq!(
            latest_inbound_onchain_txid(&[outbound, newest.clone(), older]),
            latest_inbound_onchain_txid(&[newest]),
        );
    }
}
