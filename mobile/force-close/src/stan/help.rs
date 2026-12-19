use super::*;

pub(super) fn explain_action(topic: &str) -> Option<&'static str> {
    match topic {
        "receive" => Some("In Receive, check the amount and create a Lightning invoice. Share the invoice or its QR code with the person paying you. Once they pay, check History for the receipt."),
        "address" => Some("Share your Bitcoin address or its QR code with the sender. You can track the deposit and its confirmations in History."),
        "send" => Some("In Send, scan or paste the recipient’s invoice or Bitcoin address. Check the recipient, amount and fees before you confirm the payment."),
        "buy" | "sell" => Some("Converting BTC to USD increases your dollar target. Converting USD to BTC reduces it. Review the quote, fee and new balance before confirming."),
        _ => None,
    }
}

fn connectivity(req: &Request, q: &str) -> &'static str {
    let tokens = words(q);
    let any = |options: &[&str]| tokens.iter().any(|w| options.contains(w));
    if any(&["history"])
        || q.contains("use stan")
        || q.contains("does stan")
        || q.contains("can stan")
    {
        return "I work on this device. While offline, I can answer questions and summarize saved history. Open the wallet online to sync the latest payments.";
    }
    if any(&[
        "receive",
        "receiving",
        "paid",
        "address",
        "deposit",
        "incoming",
    ]) || q.contains("pay my invoice")
    {
        return "Someone can send bitcoin to your on-chain address while you’re offline. You’ll see the deposit after syncing. For a Lightning invoice, keep your wallet online until you see the payment in History.";
    }
    if any(&["send", "sending", "pay", "spend", "transfer"]) || q.contains("make a payment") {
        return "You need internet to send a payment. If you went offline during a payment, reconnect and check History before trying again.";
    }
    if !req.stability_enabled {
        return "You can leave the app closed between payments. While offline, you can still ask me questions and view saved history. Reconnect and let the wallet sync to send or receive over Lightning.";
    }
    if any(&["notifications", "notification", "push", "background"]) {
        return "Push notifications can wake the wallet for stability payments in the background. Without push support or permission, keep the app open for those updates. If your phone goes offline, reopen the app once you reconnect.";
    }
    "Your phone needs internet for stability payments. With push notifications enabled on supported devices, you can leave the app in the background. While offline, payments pause and your dollar balance can drift. Reopen the app to sync when you reconnect."
}

// These checks describe the current wallet snapshot. A past failure can have
// a different cause, so leave the final status and retry decision to History.
fn troubleshoot(req: &Request, q: &str) -> Reply {
    let onchain = q.contains("onchain") || q.contains("on-chain") || q.contains("on chain");
    let receiving = q.contains("receiv") || q.contains("request");
    let pending = q.contains("pending") || q.contains("stuck");
    let trading =
        q.contains("stabil") || q.contains("trade") || q.contains("buy") || q.contains("sell");

    if !req.online {
        return Reply::new("history", "Your wallet is offline. Reconnect and let it sync, then check History before trying another payment. Saved activity may be out of date.");
    }
    if !req.synced {
        return Reply::new("history", "The wallet hasn’t finished syncing. Wait for it to finish, then check the payment in History before retrying.");
    }
    if q.contains("channel") && q.contains("opening") {
        return Reply::new("history", "Check the channel funding transaction in History. A new channel can take time to confirm. Keep the wallet connected while it syncs, then check the channel status on Home.");
    }
    if q.contains("connected")
        || q.contains("online")
        || q.contains("offline")
        || q.contains("connection")
        || q.contains("status")
        || q.contains("sync")
        || q.contains("ready")
    {
        let channel = if req.ready {
            "Your Lightning channel is ready."
        } else {
            "No Lightning channel is ready."
        };
        return Reply::new(
            "none",
            format!("Your wallet is online and synced. {channel}"),
        );
    }
    if pending {
        return Reply::new("history", "Check the payment in History. An on-chain payment may be waiting for confirmations. A Lightning payment can still settle while pending. Wait for a final status before trying again.");
    }
    if trading {
        if !req.stability_enabled {
            return Reply::new("none", "Trading is unavailable in this build.");
        }
        if !req.ready {
            return Reply::new(
                "none",
                "Trading needs an open Lightning channel. Check the account status on Home.",
            );
        }
        if req.price <= 0.0 {
            return Reply::new(
                "none",
                "Trading needs a current BTC price. Wait for the quote to refresh on Home.",
            );
        }
        return Reply::new("history", "Check History for a trade awaiting a result. The amount also needs to leave room for the trade fee and channel reserve. Review the available amount on the trade screen.");
    }
    if q.contains("expir") {
        return Reply::new("history", "A Lightning invoice has a time limit. Check History for any payment already in progress. Once you know it went unpaid, ask for a fresh invoice.");
    }
    if receiving {
        if onchain {
            return Reply::new("history", "Ask the sender for the transaction ID. Check the address and confirmations in History. Your wallet can show a deposit before it becomes spendable.");
        }
        if !req.ready {
            return Reply::new("none", "Any Amount needs an open account. For your first Lightning payment, enter an amount in Receive and check the funding instructions there.");
        }
        return Reply::new("history", "Check History for the receipt. If the sender reports a failure, check the invoice expiry and amount. Lightning also needs enough capacity in your direction.");
    }
    if !onchain && !req.ready {
        return Reply::new("none", "Your Lightning channel isn’t ready yet. Check the account status on Home. If a funding transaction is pending, wait for it to confirm.");
    }
    let (network, sats) = if onchain {
        ("On-chain wallet", req.onchain_sats)
    } else {
        ("Lightning", req.spendable_sats)
    };
    if let Ok(Some(usd)) = super::actions::dollars(&req.question) {
        if req.price <= 0.0 {
            return Reply::new("history", "I need a current BTC price to compare a dollar amount. Wait for the price to refresh and check History before retrying.");
        }
        let available = sats as f64 / 100_000_000.0 * req.price;
        if usd.parse::<f64>().is_ok_and(|amount| amount > available) {
            return Reply::new("history", format!("{network} funds available now are about ${available:.2} before fees. That’s below ${usd}. Check History for pending payments."));
        }
    }
    let detail = if onchain {
        "Check the network fee in Send and the confirmation count in History."
    } else {
        "A Lightning route may lack capacity, or the invoice may have expired. Check History before retrying."
    };
    Reply::new(
        "history",
        format!("{network} funds available now total {sats} sats before fees. {detail}"),
    )
}

pub(super) fn explain(req: &Request, topic: &str) -> Reply {
    let q = req.question.to_lowercase();
    // Product topics follow https://stablechannels.com/#faq. Use the wallet’s
    // actual funding, pricing, settlement and close policies for operational details.
    let text = match topic {
        "stablecoin" => "You hold bitcoin. The dollar amount is a target tracked by adjusting how many sats you hold in a Lightning channel. There’s no separate token, bank balance or cash withdrawal to a bank.",
        "custody" => "You control your wallet keys on this device. The Lightning channel uses two signatures to update the balance, one from each side. Either side can close the channel to settle on Bitcoin.",
        "funding" if q.contains("minimum") || q.contains("smallest") || q.contains("least") => "For your first Lightning payment, enter an amount in Receive. The wallet shows the current funding limits before you share the invoice. Opening a channel from on-chain funds has a separate minimum.",
        "funding" if q.contains("friend") || q.contains("someone") => "Someone else can pay your first Lightning invoice. Create it in Receive, share its QR code or invoice text, and stay connected until the wallet confirms the payment.",
        "funding" if req.ready && !["first", "start", "new account", "initial"].iter().any(|term| q.contains(term)) => "You already have a Lightning channel. Open Receive to request a Lightning payment or show a Bitcoin address for an on-chain deposit. You can move confirmed on-chain funds into the channel from Home.",
        "funding" => "Start with bitcoin. In Receive, create a Lightning invoice for up to $100. Paying that first invoice opens a channel. You can also receive bitcoin at an on-chain address and move confirmed funds into a channel from Home.",
        "productCost" if !req.stability_enabled => "Lightning routing and on-chain network fees may apply. Check the fee in the wallet before confirming a payment.",
        "productCost" => "Each conversion between BTC and your dollar target costs 1%. Converting $100 costs $1. Automatic stability payments have no separate service fee. Lightning routing and on-chain network fees may still apply.",
        "counterparty" => "The Stable Channels node currently takes the other side. It gets more exposure to bitcoin’s price. When bitcoin rises, your stabilized portion sends it sats. When bitcoin falls, it sends you sats.",
        "settlementTiming" | "risk" if !req.stability_enabled => "This build supports Lightning and on-chain payments. Dollar stabilization is unavailable here.",
        "settlementTiming" => "The wallet checks about once a minute. To trigger a payment, the gap must reach both $0.25 and 0.1% of your target. Payments are at least two minutes apart and need a fresh price, a synced wallet and a connection.",
        "pricing" => "The wallet checks several exchanges about every 15 seconds. It looks for at least three prices that agree and uses their median. A stale or unreliable quote can’t trigger a stability payment.",
        "risk" if ["limit", "all my", "whole", "how much", "everything", "maximum", "ceiling", "caps", "capped", "the most"].iter().any(|term| q.contains(term)) => "The wallet can target up to 99% of the balance. Channel reserves, available funds and provider limits can lower that amount. Check the maximum shown on the trade screen.",
        "risk" => "The dollar target isn’t guaranteed. A sharp drop can leave the channel short of bitcoin. If either side is offline or the provider stops settling, the value can drift. Restoring the target may require more channel funds or a smaller target.",
        "exit" if q.contains("close") || q.contains("provider") || !req.stability_enabled => "In Settings, open Channel to review closing options. A normal close needs both parties and returns bitcoin on-chain after confirmation. An emergency force close can work without the provider and takes longer. Keep the wallet and its data until the funds arrive.",
        "exit" => "To end stabilization, convert the dollar target back to BTC and review the fee. You can spend over Lightning or withdraw on-chain. To close the channel, review the options in Settings under Channel.",
        "resources" => "Start with the FAQ and community links at https://stablechannels.com/ or read the open-source code at https://github.com/toneloc/stable-channels.",
        "connectivity" => connectivity(req, &q),
        "trouble" => return troubleshoot(req, &q),
        "bitcoin" if q.contains("satoshi") || q.contains("creat") => {
            "Satoshi Nakamoto is the name used by Bitcoin’s creator or creators. Their identity remains unknown."
        }
        "bitcoin" if q.contains("halv") || q.contains("supply") => {
            "Bitcoin’s supply is capped at 21 million BTC. A halving cuts the new bitcoin miners earn per block in half, roughly every four years."
        }
        "bitcoin" if q.contains("mining") || q.contains("block") || q.contains("proof of work") => {
            "Bitcoin’s blockchain is a shared record of transactions. Miners compete to add the next block of transactions. Other computers check that each block follows Bitcoin’s rules."
        }
        "bitcoin" => "Bitcoin is money you can send directly to another person. A network of computers checks transactions against a shared public record. BTC is the unit and sats are fractions of one BTC.",
        "sats" => "A sat is short for satoshi.\n1 BTC = 100,000,000 sats\n1 sat = 1,000 millisatoshis (msats) on Lightning.",
        "lightning" if q.contains("reserve") => {
            "A channel reserve is the small balance each side must keep in the channel. This gives both sides a reason to use the latest balance when closing. It reduces how much you can send."
        }
        "lightning" if q.contains("liquid") || q.contains("inbound") => {
            "Outbound liquidity is how much your side of the channel can send. Inbound liquidity is how much can come your way. The rest of the route also needs enough capacity."
        }
        "lightning" if q.contains("lsp") || q.contains("provider") => {
            "A Lightning service provider (LSP) helps open a payment channel to your wallet and connect it to the wider network. It can supply capacity for incoming payments."
        }
        "lightning" => "Lightning lets you send bitcoin through payment channels. Each channel lets two wallets update their balances repeatedly. Payments can travel through several channels, usually in seconds.",
        "onchain" if q.contains("address") => {
            "A Bitcoin address tells a sender where to send an on-chain payment. Ask me for your receive address to see it as text and a QR code."
        }
        "onchain" if q.contains("fee") => {
            "On-chain fees pay miners to include transactions in blocks. The fee depends on how much block space the transaction uses and how many other people want that space. Check the estimate in Send."
        }
        "onchain" if q.contains("lightning") => {
            "On-chain payments go to a Bitcoin address and confirm in blocks. Lightning payments travel through channels and usually settle faster. Ask the recipient which kind of payment they accept."
        }
        "onchain" => "An on-chain payment gets its first confirmation when a miner includes it in a Bitcoin block. Each new block adds another confirmation. Blocks arrive about ten minutes apart on average, but timing varies.",
        "invoices" if q.contains("bolt12") || q.contains("bolt 12") => {
            "A BOLT 12 offer can be shared repeatedly. A compatible wallet uses the offer to request a fresh Lightning invoice for each payment."
        }
        "invoices" if q.contains("address") => {
            "A Lightning address looks like an email address. A compatible wallet can use it to fetch an invoice from the recipient’s service. You can also ask the recipient for a Lightning invoice directly."
        }
        "invoices" => "A Lightning invoice (BOLT 11) is a single-use payment request. It can specify an amount or let the payer choose. It expires so the recipient can limit how long the request stays open.",
        "stableInfo" if !req.stability_enabled => "Stable Channels is a Bitcoin wallet for Lightning and on-chain payments. Try asking for an invoice or a receive address.",
        "stableInfo" if q.contains("trade") || q.contains("buy") || q.contains("sell") => {
            "BTC → USD increases the part of your bitcoin that targets a dollar value. USD → BTC reduces it. You can review the new balance and the 1% trade fee before confirming."
        }
        "stableInfo" => "You choose a dollar target for part of your bitcoin. If the price rises, your wallet sends sats to the provider. If it falls, the provider sends sats back. That part gives up potential gains to limit losses. The rest still follows bitcoin’s price.",
        _ if q.contains("thank") => "You’re welcome.",
        _ if req.stability_enabled => "I’m Stan. Try “Send $20”, “Show my receive address”, “Stabilize $50” or “What did I spend this month?” You review and confirm any payment or trade.",
        _ => "I’m Stan. Try “Send $20”, “Request $10”, “Show my receive address” or “What did I spend this month?” You review and confirm each payment.",
    };
    let mut reply = Reply::new("none", text);
    // Save only a topic identifier for “explain that more simply”.
    if topic != "help" {
        Conversation {
            topic: format!("learn/{topic}"),
            ..Default::default()
        }
        .save(&mut reply);
    }
    reply
}
