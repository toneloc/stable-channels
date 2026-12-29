//! Gives the Windows program its icon, name and version.

fn main() {
	println!("cargo:rerun-if-changed=build.rs");
	println!("cargo:rerun-if-changed=windows/icon.ico");
	#[cfg(windows)]
	if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
		let mut about = winres::WindowsResource::new();
		about.set_icon("windows/icon.ico").set("ProductName", "Stable Channels").set("FileDescription", "Stable Channels");
		about.compile().expect("the icon and version go into the program");
	}
}
