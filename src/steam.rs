//! Recognising audio streams that belong to a game launched by Steam.
//!
//! Steam exports `SteamGameId` (and `SteamAppId`) into the environment of every
//! game it launches, native or through Proton, and every process the game
//! spawns inherits it. A stream's `application.process.id` therefore leads to
//! its game: the process itself carries the id, or else the nearest ancestor
//! that does, for a game that scrubbed its own environment. The Steam client and
//! its web helper carry neither, so their sounds never count as a game.
//!
//! The game's name comes from its `appmanifest_<id>.acf` in one of the Steam
//! libraries. A non-Steam shortcut launched from Steam has an id but no manifest.

use std::path::{Path, PathBuf};

/// How far up the process tree to look for the Steam environment before giving
/// up: a game sits a handful of levels below Steam's launcher.
const MAX_ANCESTORS: usize = 32;

/// The Steam game id of the process `pid`, if Steam launched it.
pub fn game_id(pid: u32) -> Option<u64> {
	let mut pid = pid;
	for _ in 0..MAX_ANCESTORS {
		if pid <= 1 {
			return None;
		}
		if let Ok(environ) = std::fs::read(format!("/proc/{pid}/environ"))
			&& let Some(id) = id_from_environ(&environ)
		{
			return Some(id);
		}
		pid = parent(pid)?;
	}
	None
}

/// The game id in a NUL-separated environment block: `SteamGameId`, which also
/// identifies non-Steam shortcuts, else `SteamAppId`. Steam sets zero where it
/// has no id, which counts as none.
fn id_from_environ(environ: &[u8]) -> Option<u64> {
	let var = |name: &str| {
		environ
			.split(|&b| b == 0)
			.filter_map(|entry| std::str::from_utf8(entry).ok())
			.find_map(|entry| entry.strip_prefix(name)?.strip_prefix('='))
			.and_then(|value| value.parse::<u64>().ok())
			.filter(|&id| id != 0)
	};
	var("SteamGameId").or_else(|| var("SteamAppId"))
}

/// The parent of `pid`, from `/proc/<pid>/stat`. The command name in that line
/// is parenthesised and may itself hold spaces or parentheses, so the fields are
/// read after its last `)`.
fn parent(pid: u32) -> Option<u32> {
	let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
	ppid_from_stat(&stat)
}

fn ppid_from_stat(stat: &str) -> Option<u32> {
	let (_, rest) = stat.rsplit_once(')')?;
	rest.split_whitespace().nth(1)?.parse().ok()
}

/// The name of the Steam game `id`, from its manifest in any Steam library.
pub fn game_name(id: u64) -> Option<String> {
	let manifest = format!("appmanifest_{id}.acf");
	libraries().into_iter().find_map(|library| {
		let text = std::fs::read_to_string(library.join("steamapps").join(&manifest)).ok()?;
		vdf_values(&text, "name").next()
	})
}

/// Every Steam library folder: each Steam installation found, plus the
/// libraries its `libraryfolders.vdf` lists.
fn libraries() -> Vec<PathBuf> {
	let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
		return Vec::new();
	};
	let mut found: Vec<PathBuf> = Vec::new();
	for root in [".steam/steam", ".local/share/Steam"] {
		let Ok(root) = home.join(root).canonicalize() else {
			continue;
		};
		let listed = std::fs::read_to_string(root.join("steamapps/libraryfolders.vdf"))
			.map(|text| vdf_values(&text, "path").map(PathBuf::from).collect())
			.unwrap_or_else(|_| Vec::new());
		for library in std::iter::once(root).chain(listed) {
			if !found.iter().any(|known| same_dir(known, &library)) {
				found.push(library);
			}
		}
	}
	found
}

fn same_dir(a: &Path, b: &Path) -> bool {
	a == b || a.canonicalize().ok() == b.canonicalize().ok()
}

/// The values of every `"key"  "value"` pair named `key` in Valve's text KeyValues
/// format, in order. Only the plain-string pairs the manifests use are read;
/// escaped quotes are not.
fn vdf_values<'a>(text: &'a str, key: &'a str) -> impl Iterator<Item = String> + 'a {
	text.lines().filter_map(move |line| {
		let mut quoted = line.split('"').skip(1).step_by(2);
		if !quoted.next()?.eq_ignore_ascii_case(key) {
			return None;
		}
		Some(quoted.next()?.replace("\\\\", "\\"))
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn environ_prefers_game_id_and_ignores_zero() {
		assert_eq!(
			id_from_environ(b"HOME=/h\0SteamAppId=753640\0SteamGameId=753640\0"),
			Some(753640)
		);
		// A non-Steam shortcut: no app id, a 64-bit game id.
		assert_eq!(
			id_from_environ(b"SteamAppId=0\0SteamGameId=17293822569102704640\0"),
			Some(17293822569102704640)
		);
		assert_eq!(id_from_environ(b"SteamAppId=0\0"), None);
		assert_eq!(id_from_environ(b"MySteamAppId=5\0PATH=/bin"), None);
		assert_eq!(id_from_environ(b""), None);
	}

	#[test]
	fn stat_parent_survives_odd_command_names() {
		assert_eq!(ppid_from_stat("42 (a) b) S 7 42 42 0"), Some(7));
		assert_eq!(
			ppid_from_stat("3642870 (OuterWilds.exe) S 3642727 1"),
			Some(3642727)
		);
		assert_eq!(ppid_from_stat("garbage"), None);
	}

	#[test]
	fn vdf_reads_named_values() {
		let manifest =
			"\"AppState\"\n{\n\t\"appid\"\t\t\"753640\"\n\t\"name\"\t\t\"Outer Wilds\"\n}\n";
		assert_eq!(
			vdf_values(manifest, "name").collect::<Vec<_>>(),
			["Outer Wilds"]
		);
		let folders = "\"libraryfolders\"\n{\n\t\"0\"\n\t{\n\t\t\"path\"\t\t\"/home/u/.steam\"\n\t}\n\t\"1\"\n\t{\n\t\t\"path\"\t\t\"/mnt/games\"\n\t}\n}\n";
		assert_eq!(
			vdf_values(folders, "path").collect::<Vec<_>>(),
			["/home/u/.steam", "/mnt/games"]
		);
	}
}
