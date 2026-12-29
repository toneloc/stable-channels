//! What each build of the dashboard crate may contain.

use std::path::Path;
use std::process::Command;

fn tree(args: &[&str]) -> String {
	let output = Command::new(env!("CARGO"))
		.args(["tree", "--locked", "-p", "lsp-server-gui", "-e", "normal", "--prefix", "none"])
		.args(args)
		.current_dir(env!("CARGO_MANIFEST_DIR"))
		.output()
		.expect("cargo runs");
	assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
	String::from_utf8(output.stdout).unwrap()
}

fn has(tree: &str, name: &str) -> bool {
	tree.lines().any(|line| line.split(' ').next() == Some(name))
}

#[test]
fn the_web_build_has_no_wallet() {
	let web = tree(&["--no-default-features", "--features", "web", "--target", "wasm32-unknown-unknown"]);
	assert!(has(&web, "sc-rest-client"));
	for name in ["wallet-engine", "ldk-node", "keyring", "stable-channels"] {
		assert!(!has(&web, name), "{name} is in the web build");
	}
}

#[test]
fn the_app_reaches_the_node_only_through_the_engine() {
	let direct = tree(&["--depth", "1"]);
	assert!(has(&direct, "wallet-engine"));
	assert!(!has(&direct, "ldk-node"));
	let mut folders = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
	while let Some(folder) = folders.pop() {
		for entry in std::fs::read_dir(folder).unwrap() {
			let path = entry.unwrap().path();
			if path.is_dir() {
				folders.push(path);
			} else {
				let text = std::fs::read_to_string(&path).unwrap();
				assert!(!text.contains("ldk_node::"), "{} uses the node itself", path.display());
			}
		}
	}
}

#[cfg(target_os = "macos")]
#[test]
fn the_mac_app_has_the_version_of_the_program() {
	let dir = tempfile::tempdir().unwrap();
	let app = dir.path().join("Stable Channels.app");
	let here = Path::new(env!("CARGO_MANIFEST_DIR"));
	let done = Command::new(here.join("macos/bundle.sh")).arg("/usr/bin/true").arg(&app).status().unwrap();
	assert!(done.success() && app.join("Contents/MacOS/stable-channels").exists());
	let read = |key: &str| {
		let out = Command::new("plutil").args(["-extract", key, "raw", "-o", "-"]).arg(app.join("Contents/Info.plist")).output().unwrap();
		String::from_utf8(out.stdout).unwrap().trim().to_string()
	};
	assert_eq!(read("CFBundleShortVersionString"), env!("CARGO_PKG_VERSION"));
	assert_eq!(read("CFBundleVersion"), env!("CARGO_PKG_VERSION"));
	assert_eq!(read("CFBundleIdentifier"), "com.stablechannels.mac");
	assert_eq!(read("CFBundleExecutable"), "stable-channels");
}

/// The license asks for its text in every copy.
#[test]
fn every_package_has_the_license() {
	let here = Path::new(env!("CARGO_MANIFEST_DIR"));
	assert!(here.join("../../COPYING").exists());
	for script in ["macos/bundle.sh", "linux/package.sh", "windows/installer.iss"] {
		assert!(std::fs::read_to_string(here.join(script)).unwrap().contains("COPYING"), "{script}");
	}
	#[cfg(target_os = "macos")]
	{
		let dir = tempfile::tempdir().unwrap();
		let app = dir.path().join("Stable Channels.app");
		assert!(Command::new(here.join("macos/bundle.sh")).arg("/usr/bin/true").arg(&app).status().unwrap().success());
		assert!(app.join("Contents/Resources/COPYING.txt").exists());
	}
}
