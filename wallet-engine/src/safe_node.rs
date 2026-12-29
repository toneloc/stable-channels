//! A Lightning node that says when it broke, and that can always be stopped.
//!
//! When a save fails the node ends its background work or stops moving a channel on, and still answers every question.

use crate::node::{Broken, Cause};
use ldk_node::entropy::NodeEntropy;
use ldk_node::io::sqlite_store::{SqliteStore, KV_TABLE_NAME, SQLITE_DB_FILE_NAME};
use ldk_node::lightning::io;
use ldk_node::lightning::util::persist::{KVStore, KVStoreSync};
use ldk_node::tokio::runtime::{self, Runtime};
use ldk_node::{BuildError, Builder, Node};
use std::cell::RefCell;
use std::future::Future;
use std::ops::Deref;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

/// How long saves that are under way may take when the node stops.
const LAST_SAVES: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Faults {
    not_saved: AtomicBool,
    crashed: AtomicBool,
    not_read: AtomicBool,
}

impl Faults {
    fn note<T>(&self, saved: &Result<T, io::Error>) {
        if saved.is_err() {
            self.not_saved.store(true, Ordering::SeqCst);
        }
    }

    /// Data that is not there yet is no fault.
    fn note_read<T>(&self, read: &Result<T, io::Error>) {
        if read
            .as_ref()
            .is_err_and(|error| error.kind() != io::ErrorKind::NotFound)
        {
            self.not_read.store(true, Ordering::SeqCst);
        }
    }

    /// Why the node could not be made. Only when the disk did its part the data itself is wrong.
    fn cause(&self, error: &BuildError) -> Cause {
        let read_it = matches!(
            error,
            BuildError::ReadFailed
                | BuildError::InvalidChannelMonitor
                | BuildError::WalletSetupFailed
        );
        let disk = &[&self.not_saved, &self.not_read];
        if read_it && !disk.iter().any(|fault| fault.load(Ordering::SeqCst)) {
            Cause::Data
        } else {
            Cause::Computer
        }
    }

    /// A failed save makes the node crash too, so it is the better answer.
    fn worst(&self) -> Option<Broken> {
        if self.not_saved.load(Ordering::SeqCst) {
            return Some(Broken::NotSaved);
        }
        let crashed = self.crashed.load(Ordering::SeqCst);
        crashed.then_some(Broken::Crashed)
    }
}

thread_local! {
    /// The node that this thread works for.
    static WORKS_FOR: RefCell<Option<Arc<Faults>>> = const { RefCell::new(None) };
}

/// The runtime catches a panic of the node's work and tells nobody.
fn notice_panics() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = WORKS_FOR.try_with(|node| {
                if let Some(faults) = node.try_borrow().ok().and_then(|node| node.clone()) {
                    faults.crashed.store(true, Ordering::SeqCst);
                }
            });
            previous(info);
        }));
    });
}

fn runtime_for(faults: &Arc<Faults>) -> std::io::Result<Runtime> {
    notice_panics();
    let faults = faults.clone();
    runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("wallet-node")
        .on_thread_start(move || WORKS_FOR.with(|node| *node.borrow_mut() = Some(faults.clone())))
        .build()
}

pub(crate) struct SafeNode {
    /// None only while it is dropped.
    node: Option<Node>,
    /// None once it was shut down.
    runtime: Mutex<Option<Runtime>>,
    faults: Arc<Faults>,
}

impl SafeNode {
    pub fn build(
        builder: &mut Builder,
        entropy: NodeEntropy,
        folder: PathBuf,
    ) -> Result<Self, (BuildError, Cause)> {
        let faults = Arc::<Faults>::default();
        let runtime =
            runtime_for(&faults).map_err(|_| (BuildError::RuntimeSetupFailed, Cause::Computer))?;
        let (file, table) = (SQLITE_DB_FILE_NAME.to_string(), KV_TABLE_NAME.to_string());
        let inner = SqliteStore::new(folder, Some(file), Some(table))
            .map_err(|_| (BuildError::KVStoreSetupFailed, Cause::Computer))?;
        let store = WatchedStore {
            inner,
            faults: faults.clone(),
        };
        builder.set_runtime(runtime.handle().clone());
        let node = builder.build_with_store(entropy, store).map_err(|error| {
            let cause = faults.cause(&error);
            (error, cause)
        })?;
        let built = Self {
            node: Some(node),
            runtime: Mutex::new(Some(runtime)),
            faults,
        };
        // The node starts over with an empty list of channels when it can't read the old one.
        if built.faults.not_read.load(Ordering::SeqCst) {
            return Err((BuildError::ReadFailed, Cause::Computer));
        }
        Ok(built)
    }

    pub fn broken(&self) -> Option<Broken> {
        self.faults.worst()
    }

    /// Ends everything the node does, also when it broke. Blocks.
    pub fn stop(&self) {
        let ended = self.end();
        if !ended || self.broken().is_some() {
            // Some of its work may still run, and the next node must be alone.
            if let Some(runtime) = self.take_runtime() {
                runtime.shutdown_timeout(LAST_SAVES);
            }
        }
    }

    /// False when the node broke so badly that it panics here. One that does not run only says so.
    fn end(&self) -> bool {
        let stop = || self.node.as_ref().map(Node::stop);
        catch_unwind(AssertUnwindSafe(stop)).is_ok()
    }

    fn take_runtime(&self) -> Option<Runtime> {
        let mut runtime = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        runtime.take()
    }
}

impl Deref for SafeNode {
    type Target = Node;

    fn deref(&self) -> &Node {
        self.node.as_ref().expect("only its drop takes the node")
    }
}

impl Drop for SafeNode {
    fn drop(&mut self) {
        // After a shutdown nothing is left to stop.
        if let Some(runtime) = self.take_runtime() {
            self.end();
            // Waiting is not allowed everywhere a node can be dropped.
            runtime.shutdown_background();
        }
        let node = self.node.take();
        // It stops itself once more, which panics when that panicked before.
        let _ = catch_unwind(AssertUnwindSafe(|| drop(node)));
    }
}

/// The node's own store, which remembers that a save failed.
struct WatchedStore {
    inner: SqliteStore,
    faults: Arc<Faults>,
}

impl WatchedStore {
    fn watched(
        &self,
        save: impl Future<Output = Result<(), io::Error>> + Send + 'static,
    ) -> impl Future<Output = Result<(), io::Error>> + Send + 'static {
        let faults = self.faults.clone();
        async move {
            let saved = save.await;
            faults.note(&saved);
            saved
        }
    }
}

impl KVStore for WatchedStore {
    fn read(
        &self,
        primary: &str,
        secondary: &str,
        key: &str,
    ) -> impl Future<Output = Result<Vec<u8>, io::Error>> + Send + 'static {
        let faults = self.faults.clone();
        let read = KVStore::read(&self.inner, primary, secondary, key);
        async move {
            let read = read.await;
            faults.note_read(&read);
            read
        }
    }

    fn write(
        &self,
        primary: &str,
        secondary: &str,
        key: &str,
        value: Vec<u8>,
    ) -> impl Future<Output = Result<(), io::Error>> + Send + 'static {
        self.watched(KVStore::write(&self.inner, primary, secondary, key, value))
    }

    fn remove(
        &self,
        primary: &str,
        secondary: &str,
        key: &str,
        lazy: bool,
    ) -> impl Future<Output = Result<(), io::Error>> + Send + 'static {
        self.watched(KVStore::remove(&self.inner, primary, secondary, key, lazy))
    }

    fn list(
        &self,
        primary: &str,
        secondary: &str,
    ) -> impl Future<Output = Result<Vec<String>, io::Error>> + Send + 'static {
        let faults = self.faults.clone();
        let list = KVStore::list(&self.inner, primary, secondary);
        async move {
            let list = list.await;
            faults.note_read(&list);
            list
        }
    }
}

impl KVStoreSync for WatchedStore {
    fn read(&self, primary: &str, secondary: &str, key: &str) -> Result<Vec<u8>, io::Error> {
        let read = KVStoreSync::read(&self.inner, primary, secondary, key);
        self.faults.note_read(&read);
        read
    }

    fn write(
        &self,
        primary: &str,
        secondary: &str,
        key: &str,
        value: Vec<u8>,
    ) -> Result<(), io::Error> {
        let saved = KVStoreSync::write(&self.inner, primary, secondary, key, value);
        self.faults.note(&saved);
        saved
    }

    fn remove(
        &self,
        primary: &str,
        secondary: &str,
        key: &str,
        lazy: bool,
    ) -> Result<(), io::Error> {
        let removed = KVStoreSync::remove(&self.inner, primary, secondary, key, lazy);
        self.faults.note(&removed);
        removed
    }

    fn list(&self, primary: &str, secondary: &str) -> Result<Vec<String>, io::Error> {
        let list = KVStoreSync::list(&self.inner, primary, secondary);
        self.faults.note_read(&list);
        list
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(folder: &std::path::Path) -> (WatchedStore, Arc<Faults>) {
        let faults = Arc::<Faults>::default();
        let inner = SqliteStore::new(folder.to_path_buf(), None, None).unwrap();
        let store = WatchedStore {
            inner,
            faults: faults.clone(),
        };
        (store, faults)
    }

    /// Without its table every write fails at once, as on a full disk.
    fn break_file(folder: &std::path::Path) {
        let file = folder.join("ldk_data.sqlite");
        let other = rusqlite::Connection::open(file).unwrap();
        other.execute_batch("DROP TABLE ldk_data").unwrap();
    }

    #[test]
    fn a_save_that_fails_is_noticed() {
        let own = runtime_for(&Arc::default()).unwrap();
        for case in 0..4 {
            let folder = tempfile::tempdir().unwrap();
            let (store, faults) = store(folder.path());
            let save = || match case {
                0 => KVStoreSync::write(&store, "a", "b", "c", vec![1]),
                1 => KVStoreSync::remove(&store, "a", "b", "c", false),
                2 => own.block_on(async { KVStore::write(&store, "a", "b", "c", vec![1]).await }),
                _ => own.block_on(async { KVStore::remove(&store, "a", "b", "c", false).await }),
            };
            save().unwrap();
            assert!(KVStoreSync::read(&store, "a", "b", "missing").is_err());
            assert_eq!(faults.worst(), None, "only saves count");
            break_file(folder.path());
            save().unwrap_err();
            assert_eq!(faults.worst(), Some(Broken::NotSaved), "case {case}");
        }
    }

    #[test]
    fn data_that_could_not_be_read_is_not_called_wrong() {
        let own = runtime_for(&Arc::default()).unwrap();
        for case in 0..4 {
            let folder = tempfile::tempdir().unwrap();
            let (store, faults) = store(folder.path());
            let read = || match case {
                0 => KVStoreSync::read(&store, "a", "b", "c").map(drop),
                1 => KVStoreSync::list(&store, "a", "b").map(drop),
                2 => own.block_on(async { KVStore::read(&store, "a", "b", "c").await.map(drop) }),
                _ => own.block_on(async { KVStore::list(&store, "a", "b").await.map(drop) }),
            };
            let _ = read();
            assert_eq!(faults.cause(&BuildError::ReadFailed), Cause::Data);
            let folder_gone = BuildError::StoragePathAccessFailed;
            assert_eq!(faults.cause(&folder_gone), Cause::Computer);
            break_file(folder.path());
            read().unwrap_err();
            let cause = faults.cause(&BuildError::ReadFailed);
            assert_eq!(cause, Cause::Computer, "case {case}");
            assert_eq!(faults.worst(), None, "only saves break a running node");
        }
    }

    #[test]
    fn a_crash_is_noticed_for_the_right_node() {
        let (mine, other) = (Arc::<Faults>::default(), Arc::<Faults>::default());
        let (own, _others) = (runtime_for(&mine).unwrap(), runtime_for(&other).unwrap());
        let _ = catch_unwind(|| panic!("not a node"));
        assert_eq!(mine.worst(), None);
        own.block_on(async { own.spawn(async { panic!("a test") }).await })
            .unwrap_err();
        assert_eq!((mine.worst(), other.worst()), (Some(Broken::Crashed), None));
        mine.not_saved.store(true, Ordering::SeqCst);
        assert_eq!(mine.worst(), Some(Broken::NotSaved));
    }
}
