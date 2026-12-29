//! The wallet's own database. Every change of the books is one transaction.

pub mod closes;
pub mod lost;
pub mod moves;
pub mod openings;
pub mod payments;
pub mod settle;
pub mod trades;

use crate::node::Outpoint;
use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};
use serde_json::Value;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

const DB_FILE: &str = "wallet.db";
const SCHEMA_VERSION: i64 = 1;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("The wallet database failed: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("The wallet's records are damaged.")]
    Damaged,
    #[error("The wallet folder can't be used: {0}")]
    Io(#[from] std::io::Error),
    #[error(
        "This wallet was opened by a newer version of Stable Channels. Update the app to open it."
    )]
    NewerVersion,
    #[error("These wallet records belong to another recovery phrase.")]
    OtherWallet,
    #[error("The LSP saved in this wallet can't be read.")]
    BadLsp,
    #[error("There is no open channel.")]
    NoChannel,
    #[error("The books were not changed: {0}")]
    Invalid(String),
}

pub type Result<T, E = StoreError> = std::result::Result<T, E>;

/// What this wallet knows about its open channel. `expected_usd` is the USD side in dollars, `backing_sats` the sats that hold it.
#[derive(Clone, Debug, PartialEq)]
pub struct Books {
    pub user_channel_id: String,
    pub channel_id: String,
    pub lsp_node_id: String,
    pub expected_usd: f64,
    pub backing_sats: u64,
    pub sync_version: u64,
    /// Last balance seen on the channel, shown until the node is up.
    pub receiver_sats: u64,
    pub last_price: f64,
    /// When the last stability payment or target cut happened, for the cooldown.
    pub last_payment_at: i64,
}

/// What a change of the books ends with.
pub enum Change<T> {
    /// Store the row and one log line with this detail.
    Write(T, Value),
    /// Leave the row as it was; whatever else the transaction saved stays.
    Leave(T),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opened {
    New,
    /// This channel already has books, open or closed.
    Known,
    /// Another channel is open and keeps the books.
    AnotherIsOpen,
}

pub struct WalletDb {
    conn: Mutex<Connection>,
}

/// Whether SQLite finds this file broken. False for any other trouble, like a full disk or a missing file.
pub(crate) fn is_damaged(file: &Path) -> bool {
    let check = || -> rusqlite::Result<bool> {
        let conn = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        whole(&conn)
    };
    check().map_or_else(|error| says_damaged(&error), |whole| !whole)
}

fn whole(conn: &Connection) -> rusqlite::Result<bool> {
    let answer: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
    Ok(answer == "ok")
}

fn says_damaged(error: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
    matches!(
        error.sqlite_error_code(),
        Some(DatabaseCorrupt | NotADatabase)
    )
}

impl WalletDb {
    pub fn open(data_dir: &Path) -> Result<Self> {
        Self::open_or_make(data_dir, &[])
    }

    /// Records that are made here start with these marks, so nothing can come between the two.
    pub(crate) fn open_or_make(data_dir: &Path, marks: &[(&str, &str)]) -> Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let open = || Self::prepare(Connection::open(data_dir.join(DB_FILE))?, marks);
        open().map_err(|error| match error {
            StoreError::Sqlite(error) if says_damaged(&error) => StoreError::Damaged,
            other => other,
        })
    }

    /// Moves records that can't be read out of the way. The main file goes last, so a repair that is cut short is done again.
    pub(crate) fn set_damaged_aside(data_dir: &Path, at: i64) -> Result<()> {
        if !is_damaged(&data_dir.join(DB_FILE)) {
            return Ok(());
        }
        for end in ["-wal", "-shm", ""] {
            let file = data_dir.join(format!("{DB_FILE}{end}"));
            if file.exists() {
                let aside = data_dir.join(format!("{DB_FILE}.damaged-{at}{end}"));
                std::fs::rename(file, aside)?;
            }
        }
        Ok(())
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::prepare(Connection::open_in_memory()?, &[])
    }

    fn prepare(mut conn: Connection, marks: &[(&str, &str)]) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // Money records must survive a power cut, not only a crash.
        conn.pragma_update(None, "synchronous", "FULL")?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(StoreError::NewerVersion);
        }
        if !whole(&conn)? {
            return Err(StoreError::Damaged);
        }
        if version < SCHEMA_VERSION {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(include_str!("schema.sql"))?;
            for (key, value) in marks {
                tx.execute(
                    "INSERT INTO meta (key, value) VALUES (?1, ?2)",
                    [key, value],
                )?;
            }
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
        }
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        // A panic mid-transaction rolls it back, so the connection stays usable.
        self.conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        f(&self.conn())
    }

    /// Everything `f` writes is kept, or none of it.
    pub fn write<T>(&self, f: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = f(&tx)?;
        tx.commit()?;
        Ok(value)
    }

    /// The books of the open channel.
    pub fn books(&self) -> Result<Option<Books>> {
        self.read(|conn| {
            Ok(conn
                .query_row(
                    &format!("{SELECT_BOOKS} WHERE closed_at IS NULL"),
                    [],
                    books_row,
                )
                .optional()?)
        })
    }

    /// Starts books for a channel; a channel that already has a row keeps it.
    pub fn open_books(&self, books: &Books, now: i64) -> Result<Opened> {
        self.write(|tx| {
            check(books)?;
            let known = "SELECT EXISTS (SELECT 1 FROM books WHERE user_channel_id = ?1)";
            if tx.query_row(known, [&books.user_channel_id], |row| row.get(0))? {
                return Ok(Opened::Known);
            }
            if tx.query_row("SELECT EXISTS (SELECT 1 FROM books WHERE closed_at IS NULL)", [], |row| row.get(0))? {
                return Ok(Opened::AnotherIsOpen);
            }
            tx.execute(
                "INSERT INTO books (user_channel_id, channel_id, lsp_node_id, expected_usd, backing_sats, sync_version, receiver_sats, last_price, last_payment_at, opened_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![books.user_channel_id, books.channel_id, books.lsp_node_id, books.expected_usd, books.backing_sats, books.sync_version, books.receiver_sats, books.last_price, books.last_payment_at, now],
            )?;
            log(tx, books, "CHANNEL_OPENED", now, &Value::Null)?;
            Ok(Opened::New)
        })
    }

    /// False when the channel was not open.
    pub fn close_books(&self, user_channel_id: &str, now: i64) -> Result<bool> {
        self.write(|tx| Ok(close_row(tx, user_channel_id, now)?.is_some()))
    }

    /// The output that last held the channel's money.
    pub fn last_funding(&self, user_channel_id: &str) -> Result<Option<Outpoint>> {
        let sql = "SELECT funding FROM books WHERE user_channel_id = ?1";
        let saved: Option<String> = self.read(|conn| {
            let row = conn.query_row(sql, [user_channel_id], |row| row.get(0));
            Ok(row.optional()?.flatten())
        })?;
        Ok(saved.and_then(|text| serde_json::from_str(&text).ok()))
    }

    /// The only way to change the USD side: read the row, change it, store it with one log line, all or nothing.
    pub fn change_books<T>(
        &self,
        user_channel_id: &str,
        event: &str,
        now: i64,
        f: impl FnOnce(&Transaction, &mut Books) -> Result<Change<T>>,
    ) -> Result<T> {
        self.write(|tx| {
            let mut books = open_row(tx, user_channel_id)?.ok_or(StoreError::NoChannel)?;
            match f(tx, &mut books)? {
                Change::Leave(value) => Ok(value),
                Change::Write(value, detail) => {
                    check(&books)?;
                    tx.execute(
                        "UPDATE books SET channel_id = ?2, expected_usd = ?3, backing_sats = ?4, sync_version = ?5, last_payment_at = ?6 WHERE user_channel_id = ?1",
                        params![user_channel_id, books.channel_id, books.expected_usd, books.backing_sats, books.sync_version, books.last_payment_at],
                    )?;
                    log(tx, &books, event, now, &detail)?;
                    Ok(value)
                }
            }
        })
    }

    /// Keeps what the screen shows before the node is up; not part of the books.
    pub fn remember_seen(
        &self,
        user_channel_id: &str,
        receiver_sats: u64,
        price: Option<f64>,
        funding: Option<&Outpoint>,
    ) -> Result<()> {
        let funding = funding.map(|funding| serde_json::json!(funding).to_string());
        self.read(|conn| {
            conn.execute(
                "UPDATE books SET receiver_sats = ?2, last_price = COALESCE(?3, last_price), funding = COALESCE(?4, funding) WHERE user_channel_id = ?1",
                params![user_channel_id, receiver_sats, price, funding],
            )?;
            Ok(())
        })
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        self.read(|conn| {
            Ok(conn
                .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
                    row.get(0)
                })
                .optional()?)
        })
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.read(|conn| {
            conn.execute("INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = ?2", [key, value])?;
            Ok(())
        })
    }

    /// Ties the database to the wallet's own node, so other words never run on these books.
    pub fn bind_node(&self, node_id: &str) -> Result<()> {
        match self.meta("node_id")? {
            None => self.set_meta("node_id", node_id),
            Some(known) if known == node_id => Ok(()),
            Some(_) => Err(StoreError::OtherWallet),
        }
    }
}

const SELECT_BOOKS: &str = "SELECT user_channel_id, channel_id, lsp_node_id, expected_usd, backing_sats, sync_version, receiver_sats, last_price, last_payment_at FROM books";

fn books_row(row: &rusqlite::Row) -> rusqlite::Result<Books> {
    Ok(Books {
        user_channel_id: row.get(0)?,
        channel_id: row.get(1)?,
        lsp_node_id: row.get(2)?,
        expected_usd: row.get(3)?,
        backing_sats: row.get(4)?,
        sync_version: row.get(5)?,
        receiver_sats: row.get(6)?,
        last_price: row.get(7)?,
        last_payment_at: row.get(8)?,
    })
}

/// Closes the books of a channel and returns how they stood; None when they were not open.
pub fn close_row(tx: &Transaction, user_channel_id: &str, now: i64) -> Result<Option<Books>> {
    let Some(books) = open_row(tx, user_channel_id)? else {
        return Ok(None);
    };
    tx.execute(
        "UPDATE books SET closed_at = ?2 WHERE user_channel_id = ?1",
        params![user_channel_id, now],
    )?;
    log(tx, &books, "CHANNEL_CLOSED", now, &Value::Null)?;
    Ok(Some(books))
}

fn invalid_json(column: usize, error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Text, Box::new(error))
}

fn open_row(conn: &Connection, user_channel_id: &str) -> Result<Option<Books>> {
    let sql = format!("{SELECT_BOOKS} WHERE user_channel_id = ?1 AND closed_at IS NULL");
    Ok(conn
        .query_row(&sql, [user_channel_id], books_row)
        .optional()?)
}

fn check(books: &Books) -> Result<()> {
    if !books.expected_usd.is_finite() || books.expected_usd < 0.0 {
        return Err(StoreError::Invalid(format!(
            "a USD target of {}",
            books.expected_usd
        )));
    }
    Ok(())
}

fn log(conn: &Connection, books: &Books, event: &str, now: i64, detail: &Value) -> Result<()> {
    conn.execute(
        "INSERT INTO books_log (at, user_channel_id, event, expected_usd, backing_sats, sync_version, detail) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![now, books.user_channel_id, event, books.expected_usd, books.backing_sats, books.sync_version, detail.to_string()],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::outpoint;
    use serde_json::json;

    fn books() -> Books {
        Books {
            user_channel_id: "7".to_string(),
            channel_id: "aa".repeat(32),
            lsp_node_id: "02lsp".to_string(),
            expected_usd: 50.0,
            backing_sats: 50_000,
            sync_version: 3,
            receiver_sats: 100_000,
            last_price: 100_000.0,
            last_payment_at: 0,
        }
    }

    fn opened() -> WalletDb {
        let db = WalletDb::open_in_memory().unwrap();
        db.open_books(&books(), 100).unwrap();
        db
    }

    fn log_lines(db: &WalletDb) -> Vec<(String, f64, u64, String)> {
        db.read(|conn| {
            let mut rows = conn.prepare(
                "SELECT event, expected_usd, backing_sats, detail FROM books_log ORDER BY id",
            )?;
            let lines = rows.query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
            Ok(lines.collect::<rusqlite::Result<_>>()?)
        })
        .unwrap()
    }

    #[test]
    fn a_change_writes_the_row_and_one_log_line_together() {
        let db = opened();
        let answer = db
            .change_books("7", "TEST_CHANGE", 200, |tx, books| {
                books.expected_usd = 40.0;
                books.backing_sats = 41_000;
                tx.execute("INSERT INTO meta (key, value) VALUES ('beside', 'yes')", [])?;
                Ok(Change::Write("done", json!({"why": "test"})))
            })
            .unwrap();
        assert_eq!(answer, "done");
        let now = db.books().unwrap().unwrap();
        assert_eq!(
            (now.expected_usd, now.backing_sats, now.sync_version),
            (40.0, 41_000, 3)
        );
        let log = log_lines(&db);
        assert_eq!(log.len(), 2, "the opening and the change");
        assert_eq!(log[0].0, "CHANNEL_OPENED");
        assert_eq!(
            (log[1].0.as_str(), log[1].1, log[1].2, log[1].3.as_str()),
            ("TEST_CHANGE", 40.0, 41_000, r#"{"why":"test"}"#)
        );
        assert_eq!(db.meta("beside").unwrap().as_deref(), Some("yes"));
    }

    #[test]
    fn a_failed_change_leaves_nothing() {
        let db = opened();
        let failed: Result<(), _> = db.change_books("7", "TEST_CHANGE", 200, |tx, books| {
            books.expected_usd = 1.0;
            tx.execute("INSERT INTO meta (key, value) VALUES ('beside', 'yes')", [])?;
            Err(StoreError::Invalid("stop".to_string()))
        });
        assert!(failed.is_err());
        assert_eq!(db.books().unwrap().unwrap(), books());
        assert_eq!(db.meta("beside").unwrap(), None);
        assert_eq!(log_lines(&db).len(), 1);
    }

    #[test]
    fn leaving_the_books_alone_writes_no_log_line_but_keeps_what_was_saved_beside_them() {
        let db = opened();
        db.change_books("7", "TEST_CHANGE", 200, |tx, books| {
            books.expected_usd = 1.0;
            tx.execute("INSERT INTO meta (key, value) VALUES ('beside', 'yes')", [])?;
            Ok(Change::Leave(()))
        })
        .unwrap();
        assert_eq!(db.books().unwrap().unwrap(), books());
        assert_eq!(db.meta("beside").unwrap().as_deref(), Some("yes"));
        assert_eq!(log_lines(&db).len(), 1);
    }

    #[test]
    fn an_invalid_target_is_never_stored() {
        let db = opened();
        for bad in [f64::NAN, f64::INFINITY, -0.01] {
            let refused = db.change_books("7", "TEST_CHANGE", 200, |_, books| {
                books.expected_usd = bad;
                Ok(Change::Write((), json!({})))
            });
            assert!(refused.is_err(), "{bad} was stored");
        }
        assert_eq!(db.books().unwrap().unwrap(), books());
    }

    #[test]
    fn the_log_cannot_be_edited() {
        let db = opened();
        assert!(db
            .write(|tx| Ok(tx.execute("UPDATE books_log SET backing_sats = 1", [])?))
            .is_err());
        assert!(db
            .write(|tx| Ok(tx.execute("DELETE FROM books_log", [])?))
            .is_err());
        assert_eq!(log_lines(&db).len(), 1);
    }

    #[test]
    fn a_closed_channel_is_no_longer_the_open_one() {
        let db = opened();
        assert!(db.close_books("7", 300).unwrap());
        assert!(
            !db.close_books("7", 301).unwrap(),
            "closing twice changes nothing"
        );
        assert_eq!(db.books().unwrap(), None);
        let late: Result<(), _> =
            db.change_books("7", "TEST_CHANGE", 302, |_, _| Ok(Change::Leave(())));
        assert!(matches!(late, Err(StoreError::NoChannel)));
        db.open_books(
            &Books {
                user_channel_id: "8".to_string(),
                ..books()
            },
            400,
        )
        .unwrap();
        assert_eq!(db.books().unwrap().unwrap().user_channel_id, "8");
        assert_eq!(
            log_lines(&db)
                .iter()
                .map(|line| line.0.as_str())
                .collect::<Vec<_>>(),
            ["CHANNEL_OPENED", "CHANNEL_CLOSED", "CHANNEL_OPENED"]
        );
    }

    #[test]
    fn opening_the_same_channel_again_keeps_its_books() {
        let db = opened();
        db.open_books(
            &Books {
                expected_usd: 0.0,
                backing_sats: 0,
                ..books()
            },
            500,
        )
        .unwrap();
        assert_eq!(db.books().unwrap().unwrap(), books());
        assert_eq!(log_lines(&db).len(), 1);
    }

    #[test]
    fn a_second_channel_never_replaces_the_open_one() {
        let db = opened();
        let second = Books {
            user_channel_id: "8".to_string(),
            ..books()
        };
        assert_eq!(db.open_books(&second, 500).unwrap(), Opened::AnotherIsOpen);
        assert_eq!(db.open_books(&books(), 501).unwrap(), Opened::Known);
        assert_eq!(db.books().unwrap().unwrap(), books());
        db.close_books("7", 502).unwrap();
        assert_eq!(db.open_books(&second, 503).unwrap(), Opened::New);
        assert_eq!(
            db.open_books(&books(), 504).unwrap(),
            Opened::Known,
            "a closed channel stays closed"
        );
        assert_eq!(db.books().unwrap().unwrap().user_channel_id, "8");
    }

    #[test]
    fn the_last_seen_balance_is_kept_without_a_log_line() {
        let db = opened();
        db.remember_seen("7", 90_000, Some(101_000.0), Some(&outpoint("f0", 1)))
            .unwrap();
        db.remember_seen("7", 91_000, None, None).unwrap();
        assert_eq!(db.last_funding("7").unwrap(), Some(outpoint("f0", 1)));
        let now = db.books().unwrap().unwrap();
        assert_eq!((now.receiver_sats, now.last_price), (91_000, 101_000.0));
        assert_eq!(log_lines(&db).len(), 1);
    }

    #[test]
    fn a_wallet_reopens_with_its_books_and_a_newer_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("wallet");
        WalletDb::open(&folder)
            .unwrap()
            .open_books(&books(), 100)
            .unwrap();
        let db = WalletDb::open(&folder).unwrap();
        assert_eq!(db.books().unwrap().unwrap(), books());
        db.read(|conn| Ok(conn.pragma_update(None, "user_version", 99)?))
            .unwrap();
        drop(db);
        assert!(matches!(
            WalletDb::open(&folder),
            Err(StoreError::NewerVersion)
        ));
    }

    #[test]
    fn books_of_another_seed_are_refused() {
        let db = opened();
        db.bind_node("02me").unwrap();
        db.bind_node("02me").unwrap();
        assert!(matches!(
            db.bind_node("02other"),
            Err(StoreError::OtherWallet)
        ));
    }
}
