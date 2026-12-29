//! QR codes, drawn as one path.

use dioxus::prelude::*;
use qrcode::{Color, QrCode};

/// The empty edge a scanner needs.
const EDGE: usize = 4;

struct Code {
	width: usize,
	path: String,
}

impl Code {
	/// None for a text that is too long.
	fn of(text: &str) -> Option<Self> {
		let code = QrCode::new(text_for(text)).ok()?;
		let width = code.width();
		let mut path = String::new();
		for (y, row) in code.to_colors().chunks(width).enumerate() {
			let mut x = 0;
			while x < width {
				let run = row[x..].iter().take_while(|color| **color == Color::Dark).count();
				if run > 0 {
					path.push_str(&format!("M{x} {y}h{run}v1h-{run}z"));
				}
				x += run.max(1);
			}
		}
		Some(Self { width, path })
	}
}

/// Lightning texts mean the same in capitals, which need fewer squares.
fn text_for(text: &str) -> String {
	if text.starts_with("ln") {
		text.to_uppercase()
	} else {
		text.to_string()
	}
}

/// Black on white in both themes, because many scanners need that.
#[component]
pub fn Qr(value: String, label: String) -> Element {
	let code = use_memo(use_reactive!(|value| Code::of(&value).map(|code| (code.width + 2 * EDGE, code.path))));
	rsx! {
		match &*code.read() {
			Some((size, path)) => rsx! {
				svg { class: "qr", view_box: "-{EDGE} -{EDGE} {size} {size}", role: "img", "aria-label": "{label}", "shape-rendering": "crispEdges",
					path { d: "{path}", fill: "#000" }
				}
			},
			None => rsx! { p { class: "wallet-note", "This code is too long for a picture. Copy it instead." } },
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_three_corners_are_dark() {
		let code = Code::of("hello").unwrap();
		assert_eq!(code.width, 21);
		for bar in ["M0 0h7v", "M14 0h7v", "M0 20h7v"] {
			assert!(code.path.contains(bar), "{bar}: {}", code.path);
		}
	}

	#[test]
	fn a_row_of_dark_squares_is_one_bar() {
		let code = Code::of("hello").unwrap();
		assert!(code.path.starts_with("M0 0h7v1h-7z"), "{}", code.path);
	}

	#[test]
	fn lightning_codes_use_capitals_and_stay_small() {
		let invoice = format!("lnbc1{}", "q".repeat(250));
		let small = Code::of(&invoice).unwrap().width;
		let plain = QrCode::new(invoice.as_bytes()).unwrap().width();
		assert!(small < plain, "{small} {plain}");
		assert_eq!(text_for("bitcoin:bc1qx"), "bitcoin:bc1qx");
	}

	#[test]
	fn a_text_that_does_not_fit_has_no_code() {
		assert!(Code::of(&"x".repeat(5_000)).is_none());
	}
}
