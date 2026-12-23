CREATE TABLE meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- One row per channel; at most one is open.
CREATE TABLE books (
    user_channel_id TEXT PRIMARY KEY,
    channel_id TEXT NOT NULL,
    lsp_node_id TEXT NOT NULL,
    expected_usd REAL NOT NULL,
    backing_sats INTEGER NOT NULL,
    sync_version INTEGER NOT NULL,
    receiver_sats INTEGER NOT NULL,
    last_price REAL NOT NULL,
    last_payment_at INTEGER NOT NULL,
    -- The output that last held the channel's money.
    funding TEXT,
    opened_at INTEGER NOT NULL,
    closed_at INTEGER
);
CREATE UNIQUE INDEX one_open_channel ON books ((1)) WHERE closed_at IS NULL;

CREATE TABLE books_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at INTEGER NOT NULL,
    user_channel_id TEXT NOT NULL,
    event TEXT NOT NULL,
    expected_usd REAL NOT NULL,
    backing_sats INTEGER NOT NULL,
    sync_version INTEGER NOT NULL,
    detail TEXT NOT NULL
);
CREATE TRIGGER books_log_no_update BEFORE UPDATE ON books_log BEGIN SELECT RAISE(ABORT, 'the books log is append only'); END;
CREATE TRIGGER books_log_no_delete BEFORE DELETE ON books_log BEGIN SELECT RAISE(ABORT, 'the books log is append only'); END;

-- What the History screen shows, trades aside.
CREATE TABLE payments (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    payment_id TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL,
    direction TEXT NOT NULL,
    status TEXT NOT NULL,
    amount_msat INTEGER NOT NULL,
    fee_msat INTEGER NOT NULL DEFAULT 0,
    price REAL,
    usd_deducted REAL,
    destination TEXT,
    txid TEXT,
    -- The block of `txid`, once confirmed.
    height INTEGER,
    created_at INTEGER NOT NULL
);
CREATE INDEX payments_txid ON payments (txid);

-- Transactions that belong to a close, which has its own row in the history.
CREATE TABLE hidden_txs (
    txid TEXT PRIMARY KEY
);

CREATE TABLE trades (
    trade_id TEXT PRIMARY KEY,
    fee_payment_id TEXT NOT NULL UNIQUE,
    request_hash TEXT NOT NULL,
    user_channel_id TEXT NOT NULL,
    side TEXT NOT NULL,
    amount_usd REAL NOT NULL,
    amount_btc REAL NOT NULL,
    fee_usd REAL NOT NULL,
    fee_msat INTEGER NOT NULL,
    price REAL NOT NULL,
    old_expected_usd REAL NOT NULL,
    new_expected_usd REAL NOT NULL,
    old_backing_sats INTEGER NOT NULL,
    new_backing_sats INTEGER NOT NULL,
    status TEXT NOT NULL,
    reason TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

-- Stability payments to the LSP, saved before they are sent.
CREATE TABLE stability_out (
    payment_id TEXT PRIMARY KEY,
    settlement_id TEXT NOT NULL UNIQUE,
    user_channel_id TEXT NOT NULL,
    sats INTEGER NOT NULL,
    price REAL NOT NULL,
    status TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

-- Stability payments from the LSP; `credited_at` is empty until a trusted price is known.
CREATE TABLE stability_in (
    settlement_id TEXT PRIMARY KEY,
    payment_id TEXT NOT NULL UNIQUE,
    user_channel_id TEXT NOT NULL,
    sats INTEGER NOT NULL,
    received_at INTEGER NOT NULL,
    credited_at INTEGER
);

-- Signed LSP messages, applied in this order; `done_at` is empty until then.
CREATE TABLE control_inbox (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    payment_id TEXT NOT NULL UNIQUE,
    user_channel_id TEXT NOT NULL,
    payload TEXT NOT NULL,
    received_at INTEGER NOT NULL,
    done_at INTEGER,
    outcome TEXT
);

-- While one of these is young, the LSP has not yet confirmed its books, so the wallet pays it nothing.
CREATE TABLE lsp_books_waits (
    id TEXT PRIMARY KEY,
    user_channel_id TEXT NOT NULL,
    sync_version INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);

-- Money on its way between the chain and the channel, and the LSP's own changes of the channel's size.
CREATE TABLE moves (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_channel_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    sats INTEGER NOT NULL,
    status TEXT NOT NULL,
    funding_before TEXT NOT NULL,
    receiver_before INTEGER NOT NULL,
    value_before INTEGER NOT NULL,
    txid TEXT,
    vout INTEGER,
    created_at INTEGER NOT NULL
);

-- Accounts opened with on-chain money, saved before the node is asked.
CREATE TABLE openings (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    sats INTEGER NOT NULL,
    status TEXT NOT NULL,
    user_channel_id TEXT,
    channel_id TEXT,
    -- The output that holds the account's money.
    funding TEXT,
    cancel_asked INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    funded_at INTEGER
);

-- One row per close, asked for by the user or not.
CREATE TABLE closes (
    user_channel_id TEXT PRIMARY KEY,
    channel_id TEXT NOT NULL,
    fundings TEXT NOT NULL,
    sats INTEGER NOT NULL,
    alone INTEGER NOT NULL,
    agreed INTEGER NOT NULL,
    asked_at INTEGER,
    closed_at INTEGER,
    reason TEXT,
    spent TEXT,
    txid TEXT,
    height INTEGER,
    own_txid TEXT,
    -- The output that the wallet's own closing transaction spends.
    own_funding TEXT,
    own_hex TEXT,
    bump_hex TEXT,
    tried_at INTEGER,
    sent_at INTEGER,
    own_seen_at INTEGER,
    sweeps TEXT NOT NULL,
    seen_at INTEGER,
    done INTEGER NOT NULL
);

-- Channels whose data the node does not have, until their money is back on-chain.
CREATE TABLE lost (
    funding TEXT PRIMARY KEY,
    channel_id TEXT,
    status TEXT NOT NULL,
    close_txid TEXT,
    vout INTEGER,
    sats INTEGER NOT NULL,
    key_index INTEGER,
    address TEXT,
    sweep_txid TEXT,
    sweep_hex TEXT,
    attempts INTEGER NOT NULL,
    next_at INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);
