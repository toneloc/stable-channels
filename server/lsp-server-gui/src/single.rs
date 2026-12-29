//! One copy of the app: a second start shows the window of the first.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::thread::sleep;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Ends the copy that runs. The exit code is 0 when nothing runs any more.
pub const QUIT: &str = "--quit";
const LOCK: &str = "app.lock";
/// Written by a second start, removed by the first copy when it takes the request.
const SHOW: &str = "show";
/// Written by an installer, which replaces the program.
const END: &str = "end";

/// What another start wants from the copy that runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Asked {
	Show,
	End,
}

/// Held for as long as the app runs; the system frees it if the app dies.
pub struct AppLock {
	_file: File,
}

pub enum Start {
	First(AppLock),
	/// The copy that runs shows its window.
	AlreadyRunning,
}

/// A copy that is just closing never takes the request, so this waits for it and starts instead.
pub fn start(dir: &Path, patience: Duration) -> io::Result<Start> {
	fs::create_dir_all(dir)?;
	let file = OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(LOCK))?;
	let show = dir.join(SHOW);
	let deadline = Instant::now() + patience;
	let mut asked = false;
	loop {
		match file.try_lock() {
			Ok(()) => {
				// Whoever wrote it, this copy is about to open its window anyway.
				let _ = fs::remove_file(&show);
				let _ = fs::remove_file(dir.join(END));
				return Ok(Start::First(AppLock { _file: file }));
			},
			Err(TryLockError::WouldBlock) if !asked => {
				fs::write(&show, "")?;
				asked = true;
			},
			Err(TryLockError::WouldBlock) => {
				if !show.exists() || Instant::now() >= deadline {
					let _ = fs::remove_file(&show);
					return Ok(Start::AlreadyRunning);
				}
			},
			Err(TryLockError::Error(e)) => return Err(e),
		}
		sleep(Duration::from_millis(50));
	}
}

/// For a start without a window: a copy that runs is left alone.
pub fn start_quietly(dir: &Path) -> io::Result<Start> {
	fs::create_dir_all(dir)?;
	let file = OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(LOCK))?;
	match file.try_lock() {
		Ok(()) => Ok(Start::First(AppLock { _file: file })),
		Err(TryLockError::WouldBlock) => Ok(Start::AlreadyRunning),
		Err(TryLockError::Error(e)) => Err(e),
	}
}

/// Asks the copy that runs to end, and waits. True when nothing runs any more.
pub fn end_running(dir: &Path, patience: Duration) -> io::Result<bool> {
	let Ok(file) = OpenOptions::new().write(true).open(dir.join(LOCK)) else { return Ok(true) };
	let (end, deadline) = (dir.join(END), Instant::now() + patience);
	let mut asked = false;
	loop {
		match file.try_lock() {
			Ok(()) => return Ok(true),
			Err(TryLockError::WouldBlock) if !asked => {
				fs::write(&end, "")?;
				asked = true;
			},
			Err(TryLockError::WouldBlock) if Instant::now() >= deadline => {
				let _ = fs::remove_file(&end);
				return Ok(false);
			},
			Err(TryLockError::WouldBlock) => sleep(Duration::from_millis(50)),
			Err(TryLockError::Error(e)) => return Err(e),
		}
	}
}

/// Passes on what later starts ask for, until the app is `ending`: from then on a new copy may start.
pub fn answer(dir: &Path, every: Duration, ending: &AtomicBool, asked: impl Fn(Asked)) {
	loop {
		sleep(every);
		if ending.load(Ordering::SeqCst) {
			return;
		}
		if fs::remove_file(dir.join(END)).is_ok() {
			asked(Asked::End);
		}
		if asked_to_show(dir) {
			asked(Asked::Show);
		}
	}
}

/// Whether another start asked for the window since the last call.
fn asked_to_show(dir: &Path) -> bool {
	fs::remove_file(dir.join(SHOW)).is_ok()
}

#[cfg(test)]
mod tests {
	use super::*;

	const SHORT: Duration = Duration::from_millis(300);
	const LONG: Duration = Duration::from_secs(20);

	fn first(dir: &Path) -> AppLock {
		match start(dir, SHORT).unwrap() {
			Start::First(lock) => lock,
			Start::AlreadyRunning => panic!("nothing else runs"),
		}
	}

	#[test]
	fn a_second_start_calls_the_first() {
		let dir = tempfile::tempdir().unwrap();
		let _lock = first(dir.path());
		assert!(!asked_to_show(dir.path()));
		let folder = dir.path().to_path_buf();
		let second = std::thread::spawn(move || matches!(start(&folder, LONG), Ok(Start::AlreadyRunning)));
		let begun = Instant::now();
		while !asked_to_show(dir.path()) {
			assert!(begun.elapsed() < LONG, "the first copy is never asked");
			sleep(Duration::from_millis(10));
		}
		assert!(second.join().unwrap());
		assert!(!asked_to_show(dir.path()), "one start asks once");
	}

	#[test]
	fn second_starts_are_answered_until_the_app_ends() {
		static ENDING: AtomicBool = AtomicBool::new(false);
		let dir = tempfile::tempdir().unwrap();
		let _lock = first(dir.path());
		let (shown, shows) = std::sync::mpsc::channel();
		let folder = dir.path().to_path_buf();
		let answers = std::thread::spawn(move || answer(&folder, Duration::from_millis(10), &ENDING, |asked| shown.send(asked).unwrap()));
		for _ in 0..2 {
			assert!(matches!(start(dir.path(), LONG), Ok(Start::AlreadyRunning)));
			assert_eq!(shows.recv_timeout(LONG), Ok(Asked::Show));
		}
		ENDING.store(true, Ordering::SeqCst);
		answers.join().unwrap();
		fs::write(dir.path().join(SHOW), "").unwrap();
		sleep(Duration::from_millis(50));
		assert!(dir.path().join(SHOW).exists(), "an app that ends leaves the request to the new copy");
	}

	#[test]
	fn a_start_while_the_first_one_ends_waits_for_it() {
		let dir = tempfile::tempdir().unwrap();
		let lock = first(dir.path());
		let folder = dir.path().to_path_buf();
		let second = std::thread::spawn(move || matches!(start(&folder, LONG), Ok(Start::First(_))));
		sleep(SHORT);
		assert!(!second.is_finished());
		drop(lock);
		assert!(second.join().unwrap(), "the new copy takes over");
		assert!(!dir.path().join(SHOW).exists(), "and does not call itself");
	}

	#[test]
	fn an_installer_ends_the_copy_that_runs() {
		static ENDING: AtomicBool = AtomicBool::new(false);
		let dir = tempfile::tempdir().unwrap();
		assert!(end_running(&dir.path().join("never used"), SHORT).unwrap(), "nothing runs");
		let lock = first(dir.path());
		assert!(!end_running(dir.path(), SHORT).unwrap(), "it does not end");
		assert!(!dir.path().join(END).exists(), "a later start is not ended by an old request");
		let folder = dir.path().to_path_buf();
		let runs = std::thread::spawn(move || {
			let (ends, end) = std::sync::mpsc::channel();
			std::thread::spawn(move || answer(&folder, Duration::from_millis(10), &ENDING, |asked| ends.send(asked).unwrap()));
			let asked = end.recv_timeout(LONG);
			ENDING.store(true, Ordering::SeqCst);
			drop(lock);
			asked
		});
		assert!(end_running(dir.path(), LONG).unwrap());
		assert_eq!(runs.join().unwrap(), Ok(Asked::End));
	}

	#[test]
	fn a_quiet_start_never_asks_for_the_window() {
		let dir = tempfile::tempdir().unwrap();
		let folder = dir.path().join("new");
		let Ok(Start::First(lock)) = start_quietly(&folder) else { panic!("nothing else runs") };
		assert!(matches!(start_quietly(&folder), Ok(Start::AlreadyRunning)));
		assert!(!asked_to_show(&folder));
		drop(lock);
		fs::write(folder.join(SHOW), "").unwrap();
		assert!(matches!(start_quietly(&folder), Ok(Start::First(_))));
		assert!(folder.join(SHOW).exists(), "a normal start that waits is answered by this copy");
	}

	#[test]
	fn a_copy_that_never_answers_is_not_started_twice() {
		let dir = tempfile::tempdir().unwrap();
		let _lock = first(dir.path());
		assert!(matches!(start(dir.path(), SHORT), Ok(Start::AlreadyRunning)));
	}

	#[test]
	fn a_request_from_before_is_ignored() {
		let dir = tempfile::tempdir().unwrap();
		fs::write(dir.path().join(SHOW), "").unwrap();
		let _lock = first(dir.path());
		assert!(!asked_to_show(dir.path()));
	}
}
