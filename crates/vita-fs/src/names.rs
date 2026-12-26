//! Which new files stay on this computer.

use vita_link::path::{NEW_SUFFIX, OLD_SUFFIX};

/// Whether a new file of this name never goes to the console.
pub(crate) fn local(name: &str) -> bool {
	litter(name) || scratch(name)
}

/// What desktops leave in every folder they show, and LibreOffice beside an open document. Worth nothing later.
pub(crate) fn litter(name: &str) -> bool {
	[".DS_Store", ".directory", "Thumbs.db", "desktop.ini"]
		.iter()
		.any(|l| name.eq_ignore_ascii_case(l))
		|| name.starts_with("._")
		|| name.starts_with(".~lock.")
}

/// The temporary files that tools write next to a file and then rename or delete: GIO's `.goutputstream-XXXXXX`,
/// rsync's `.name.XXXXXX`, swap files of vim and Kate, vim's test file `4913`, Emacs's `#name#`, partial downloads.
fn scratch(name: &str) -> bool {
	let tail = name
		.strip_prefix('.')
		.and_then(|h| h.rsplit_once('.'))
		.filter(|(base, _)| !base.is_empty())
		.map_or("", |(_, tail)| tail);
	// One in 200 random endings has lower-case letters only, and is uploaded; `.a.backup` must be.
	let mkstemp = tail.len() == 6
		&& tail.bytes().all(|b| b.is_ascii_alphanumeric())
		&& !tail.bytes().all(|b| b.is_ascii_lowercase());
	let vim_swap = tail.len() == 3 && tail.starts_with("sw") && tail.ends_with(|c: char| c.is_ascii_lowercase());
	name.starts_with(".goutputstream-")
		|| mkstemp
		|| vim_swap
		|| tail == "kate-swp"
		|| name == "4913"
		|| name.len() > 2 && name.starts_with('#') && name.ends_with('#')
		|| [".part", ".crdownload"].iter().any(|s| ends_with(name, s))
}

/// Whether no entry may be created under this name. Without a trash folder, file managers offer to delete for good
/// instead of moving files within the memory card. The suffixes belong to `Device::write`.
pub(crate) fn refused(name: &str) -> bool {
	name == ".Trash" || name.starts_with(".Trash-") || [NEW_SUFFIX, OLD_SUFFIX].iter().any(|s| ends_with(name, s))
}

/// Whether the kernel takes this name in a listing; one bad name makes it refuse the whole folder.
pub(crate) fn listable(name: &str) -> bool {
	!name.is_empty() && name != "." && name != ".." && name.len() <= 1024 && !name.contains(['/', '\0'])
}

fn ends_with(name: &str, suffix: &str) -> bool {
	name.len() > suffix.len()
		&& name
			.get(name.len() - suffix.len()..)
			.is_some_and(|end| end.eq_ignore_ascii_case(suffix))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn sorts_names() {
		for n in [
			".goutputstream-ABC123",
			".a.txt.Xy12Zq",
			".a.txt.swp",
			".a.txt.kate-swp",
			"4913",
			"#a.txt#",
			"a.zip.part",
			"a.zip.PART",
			"x.crdownload",
		] {
			assert!(local(n) && !litter(n), "{n}");
		}
		for n in [".DS_Store", "._a.txt", ".directory", "thumbs.db", ".~lock.a.odt#"] {
			assert!(litter(n), "{n}");
		}
		for n in [
			"a.txt",
			"a.txt~",
			"file.backup",
			".hidden",
			".a.sw1",
			".Xy12Zq",
			"49130",
			"#",
			".part",
			"ü",
			"Trash",
		] {
			assert!(!local(n) && !refused(n), "{n}");
		}
		for n in [".Trash", ".Trash-1000", "a.vita-new", "a.VITA-OLD"] {
			assert!(refused(n), "{n}");
		}
		assert!(listable("a:b") && !listable("a/b") && !listable("") && !listable(".."));
	}
}
