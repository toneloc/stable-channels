//! Writes a zip archive without compression, which is all that logs need.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// 1980-01-01, the earliest day that zip knows. The logs carry their own times.
const DATE: u16 = 0x21;
/// The version of the format that a reader has to know.
const VERSION: u16 = 20;

/// Names must be plain ASCII, and everything together under 4 GB.
pub fn archive(files: &[(String, Vec<u8>)]) -> Vec<u8> {
	let (mut out, mut list) = (Vec::new(), Vec::new());
	for (name, data) in files {
		let start = out.len() as u32;
		let size = data.len() as u32;
		// The same fields stand before each file and in the list at the end.
		let mut about = Vec::new();
		for field in [VERSION, 0, 0, 0, DATE] {
			about.extend(field.to_le_bytes());
		}
		for field in [crc32fast::hash(data), size, size] {
			about.extend(field.to_le_bytes());
		}
		for field in [name.len() as u16, 0] {
			about.extend(field.to_le_bytes());
		}
		out.extend(b"PK\x03\x04");
		out.extend(&about);
		out.extend(name.as_bytes());
		out.extend(data);
		list.extend(b"PK\x01\x02");
		list.extend(VERSION.to_le_bytes());
		list.extend(&about);
		// No comment, first disk, no attributes.
		list.extend([0; 10]);
		list.extend(start.to_le_bytes());
		list.extend(name.as_bytes());
	}
	let (start, size, count) = (out.len() as u32, list.len() as u32, files.len() as u16);
	out.extend(list);
	out.extend(b"PK\x05\x06\0\0\0\0");
	out.extend(count.to_le_bytes());
	out.extend(count.to_le_bytes());
	out.extend(size.to_le_bytes());
	out.extend(start.to_le_bytes());
	out.extend([0; 2]);
	out
}

/// The last part of a file, from the beginning of a line on.
pub fn end_of(path: &Path, most: u64) -> io::Result<Vec<u8>> {
	let mut file = File::open(path)?;
	let size = file.metadata()?.len();
	let skipped = size.saturating_sub(most);
	file.seek(SeekFrom::Start(skipped))?;
	let mut data = Vec::new();
	// The node may still write to it.
	file.take(most).read_to_end(&mut data)?;
	if skipped > 0 {
		if let Some(line) = data.iter().position(|byte| *byte == b'\n').filter(|line| line + 1 < data.len()) {
			data.drain(..=line);
		}
	}
	Ok(data)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_archive_opens_with_the_systems_own_program() {
		let folder = tempfile::tempdir().unwrap();
		let long = "line of the log\n".repeat(5_000);
		let files = vec![("audit_log.txt".to_string(), b"hello".to_vec()), ("ldk_node.log".to_string(), long.clone().into_bytes())];
		let path = folder.path().join("logs.zip");
		std::fs::write(&path, archive(&files)).unwrap();
		// The checksums are checked by a program that is not ours.
		if let Ok(done) = std::process::Command::new("unzip").arg("-q").arg(&path).arg("-d").arg(folder.path()).output() {
			assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
			assert_eq!(std::fs::read_to_string(folder.path().join("audit_log.txt")).unwrap(), "hello");
			assert_eq!(std::fs::read_to_string(folder.path().join("ldk_node.log")).unwrap(), long);
		}
		let bytes = archive(&files);
		assert_eq!(&bytes[..4], b"PK\x03\x04");
		assert_eq!(&bytes[bytes.len() - 22..][..4], b"PK\x05\x06");
	}

	#[test]
	fn a_long_file_keeps_its_end() {
		let folder = tempfile::tempdir().unwrap();
		let path = folder.path().join("log");
		std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
		assert_eq!(end_of(&path, 100).unwrap(), b"one\ntwo\nthree\n");
		assert_eq!(end_of(&path, 8).unwrap(), b"three\n", "no half lines");
		std::fs::write(&path, "x".repeat(50)).unwrap();
		assert_eq!(end_of(&path, 8).unwrap().len(), 8);
		assert!(end_of(&folder.path().join("nothing"), 8).is_err());
	}
}
