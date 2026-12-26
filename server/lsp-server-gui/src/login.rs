//! Opening the app when the user logs in to the computer.

use std::path::{Path, PathBuf};
use std::{fmt, io};

/// Starts the app without its window.
pub const BACKGROUND: &str = "--background";
/// The app's name for the systems it runs on.
pub const APP_ID: &str = "com.stablechannels.mac";
const NAME: &str = "Stable Channels";

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum LoginError {
	/// It runs from a place that will be gone, such as the disk image.
	NotInstalled,
	NotSaved,
}

impl fmt::Display for LoginError {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		f.write_str(match self {
			Self::NotInstalled => "Move Stable Channels to your Applications folder first.",
			Self::NotSaved => "This could not be changed. Try again.",
		})
	}
}

/// How each system lists what it opens.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Place {
	/// A Mac's launch agent.
	Agent(PathBuf),
	/// A desktop entry on Linux.
	Desktop(PathBuf),
	/// The Run key on Windows.
	Registry,
}

/// The app's line in that list.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Entry {
	at: Place,
	program: PathBuf,
}

/// The app's line on this computer.
pub fn here() -> Result<Entry, LoginError> {
	let program = std::env::current_exe().map_err(|_| LoginError::NotInstalled)?;
	if cfg!(target_os = "macos") && !stays(&program) {
		return Err(LoginError::NotInstalled);
	}
	Ok(Entry { at: place().ok_or(LoginError::NotSaved)?, program })
}

fn place() -> Option<Place> {
	if cfg!(test) {
		// Tests never change what the computer of the person who runs them opens.
		return None;
	}
	if cfg!(windows) {
		Some(Place::Registry)
	} else if cfg!(target_os = "macos") {
		Some(Place::Agent(dirs::home_dir()?.join("Library/LaunchAgents").join(format!("{APP_ID}.plist"))))
	} else {
		Some(Place::Desktop(dirs::config_dir()?.join("autostart/stable-channels.desktop")))
	}
}

/// False on a disk image, in the Mac's hidden copy of a download, and outside an app.
fn stays(program: &Path) -> bool {
	let inside = |name: &str| program.components().any(|part| part.as_os_str() == name);
	let is_app = program.ancestors().any(|folder| folder.extension().is_some_and(|end| end == "app"));
	is_app && !program.starts_with("/Volumes") && !inside("AppTranslocation")
}

impl Entry {
	/// What the system keeps for this program.
	fn text(&self) -> String {
		let program = self.program.to_string_lossy();
		match self.at {
			Place::Agent(_) => {
				let program = program.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
				format!(
					r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{APP_ID}.login</string>
	<key>AssociatedBundleIdentifiers</key>
	<string>{APP_ID}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{program}</string>
		<string>{BACKGROUND}</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>LimitLoadToSessionType</key>
	<string>Aqua</string>
	<key>ProcessType</key>
	<string>Interactive</string>
</dict>
</plist>
"#
				)
			},
			Place::Desktop(_) => {
				let plain = program.replace('\\', r"\\");
				// Quoted for the command line first, then once more for the file.
				let mut quoted = String::new();
				for c in program.chars() {
					if matches!(c, '"' | '`' | '$' | '\\') {
						quoted.push('\\');
					}
					quoted.push(c);
				}
				let quoted = quoted.replace('\\', r"\\").replace('%', "%%");
				format!("[Desktop Entry]\nType=Application\nName={NAME}\nTryExec={plain}\nExec=\"{quoted}\" {BACKGROUND}\nIcon=stable-channels\nTerminal=false\n")
			},
			Place::Registry => format!("\"{program}\" {BACKGROUND}"),
		}
	}

	/// What is there now, unless the system's own settings have switched it off.
	fn found(&self) -> Option<String> {
		match &self.at {
			Place::Agent(path) => std::fs::read_to_string(path).ok(),
			Place::Desktop(path) => std::fs::read_to_string(path).ok().filter(|text| {
				!text.lines().any(|line| matches!(line.trim(), "Hidden=true" | "X-GNOME-Autostart-enabled=false"))
			}),
			Place::Registry => registry::read(),
		}
	}

	pub fn is_on(&self) -> bool {
		self.found().is_some()
	}

	/// It counts from the next login on.
	pub fn set(&self, on: bool) -> Result<(), LoginError> {
		let done = match &self.at {
			Place::Agent(path) | Place::Desktop(path) if on => crate::files::write_private(path, &self.text()),
			Place::Agent(path) | Place::Desktop(path) => std::fs::remove_file(path),
			Place::Registry => registry::write(on.then(|| self.text())),
		};
		match done {
			Err(error) if on || error.kind() != io::ErrorKind::NotFound => {
				tracing::warn!("the login entry can't be changed: {error}");
				Err(LoginError::NotSaved)
			},
			_ => Ok(()),
		}
	}

	/// The app may have moved since the entry was made.
	pub fn refresh(&self) {
		if self.found().is_some_and(|text| text != self.text()) {
			let _ = self.set(true);
		}
	}
}

#[cfg(windows)]
mod registry {
	use std::io;
	use windows_registry::CURRENT_USER;

	const NAME: &str = super::NAME;
	const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
	/// Where Task Manager notes what the user has switched off there.
	const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

	pub fn read() -> Option<String> {
		let line = CURRENT_USER.open(RUN).ok()?.get_string(NAME).ok()?;
		let noted = CURRENT_USER.open(APPROVED).ok().and_then(|key| key.get_value(NAME).ok());
		// An odd first byte means off.
		let off = noted.is_some_and(|value| value.first().is_some_and(|byte| byte % 2 == 1));
		(!off).then_some(line)
	}

	pub fn write(line: Option<String>) -> io::Result<()> {
		if let Ok(key) = CURRENT_USER.options().read().write().open(APPROVED) {
			let _ = key.remove_value(NAME);
		}
		let key = CURRENT_USER.create(RUN).map_err(io::Error::from)?;
		match line {
			Some(line) => key.set_string(NAME, line).map_err(io::Error::from),
			None => {
				let _ = key.remove_value(NAME);
				Ok(())
			},
		}
	}
}

#[cfg(not(windows))]
mod registry {
	pub fn read() -> Option<String> {
		None
	}

	pub fn write(_line: Option<String>) -> std::io::Result<()> {
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::fs;

	fn agent(dir: &Path, program: &str) -> Entry {
		Entry { at: Place::Agent(dir.join("LaunchAgents/app.plist")), program: program.into() }
	}

	fn desktop(dir: &Path, program: &str) -> Entry {
		Entry { at: Place::Desktop(dir.join("autostart/app.desktop")), program: program.into() }
	}

	const MAC: &str = "/Applications/Stable Channels.app/Contents/MacOS/stable-channels";

	#[test]
	fn it_can_be_switched_on_and_off() {
		let dir = tempfile::tempdir().unwrap();
		for entry in [agent(dir.path(), MAC), desktop(dir.path(), "/usr/bin/stable-channels")] {
			assert!(!entry.is_on());
			assert_eq!(entry.set(false), Ok(()), "off already");
			for _ in 0..2 {
				assert_eq!(entry.set(true), Ok(()));
				assert!(entry.is_on());
			}
			assert_eq!(entry.set(false), Ok(()));
			assert!(!entry.is_on());
		}
	}

	#[test]
	fn the_entry_starts_the_program_in_the_background() {
		let text = agent(Path::new(""), "/Apps/Tom & \"Jo\" <1>.app/Contents/MacOS/x").text();
		assert!(text.contains("<string>/Apps/Tom &amp; \"Jo\" &lt;1&gt;.app/Contents/MacOS/x</string>\n\t\t<string>--background</string>"), "{text}");
		assert!(text.contains("<key>RunAtLoad</key>\n\t<true/>") && text.contains("<string>com.stablechannels.mac</string>"));
		let text = desktop(Path::new(""), "/opt/my $app/100% \"a\\b\"/x").text();
		assert!(text.contains("\nExec=\"/opt/my \\\\$app/100%% \\\\\"a\\\\\\\\b\\\\\"/x\" --background\n"), "{text}");
		let run = Entry { at: Place::Registry, program: r"C:\Users\Jo Doe\Stable Channels.exe".into() };
		assert_eq!(run.text(), r#""C:\Users\Jo Doe\Stable Channels.exe" --background"#);
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn the_mac_can_read_its_entry() {
		let dir = tempfile::tempdir().unwrap();
		let entry = agent(dir.path(), "/Apps/Tom & \"Jo\" <1>.app/Contents/MacOS/x");
		entry.set(true).unwrap();
		let Place::Agent(path) = &entry.at else { unreachable!() };
		let read = std::process::Command::new("plutil").args(["-extract", "ProgramArguments.0", "raw", "-o", "-"]).arg(path).output().unwrap();
		assert_eq!(String::from_utf8(read.stdout).unwrap().trim(), "/Apps/Tom & \"Jo\" <1>.app/Contents/MacOS/x");
	}

	#[test]
	fn an_entry_follows_the_app_to_its_new_place() {
		let dir = tempfile::tempdir().unwrap();
		let (old, new) = (agent(dir.path(), "/old/app"), agent(dir.path(), "/new/app"));
		new.refresh();
		assert!(!new.is_on(), "nothing is switched on by itself");
		old.set(true).unwrap();
		new.refresh();
		let Place::Agent(path) = &new.at else { unreachable!() };
		assert_eq!(fs::read_to_string(path).unwrap(), new.text());
	}

	#[test]
	fn an_entry_the_system_has_switched_off_is_off() {
		let dir = tempfile::tempdir().unwrap();
		let entry = desktop(dir.path(), "/usr/bin/stable-channels");
		let Place::Desktop(path) = &entry.at else { unreachable!() };
		for line in ["Hidden=true", "X-GNOME-Autostart-enabled=false"] {
			entry.set(true).unwrap();
			fs::write(path, format!("{}{line}\n", entry.text())).unwrap();
			assert!(!entry.is_on(), "{line}");
			entry.refresh();
			assert!(!entry.is_on(), "{line} stays");
		}
	}

	#[test]
	fn an_entry_that_can_not_be_written_says_so() {
		let dir = tempfile::tempdir().unwrap();
		fs::write(dir.path().join("LaunchAgents"), "a file where the folder should be").unwrap();
		assert_eq!(agent(dir.path(), MAC).set(true), Err(LoginError::NotSaved));
	}

	#[test]
	fn a_mac_app_must_be_in_a_place_that_stays() {
		assert!(stays(Path::new(MAC)));
		for gone in [
			"/Volumes/Stable Channels/Stable Channels.app/Contents/MacOS/stable-channels",
			"/private/var/folders/x/T/AppTranslocation/1/d/Stable Channels.app/Contents/MacOS/stable-channels",
			"/Users/jo/code/target/debug/lsp-server-gui",
		] {
			assert!(!stays(Path::new(gone)), "{gone}");
		}
	}
}
