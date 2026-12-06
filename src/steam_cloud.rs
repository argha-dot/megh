//! Steam Cloud saves, read-only for now: a game's Cloud files and where they'd go.
//! - The list comes from Cloud.GetAppFileChangelist; nothing on Steam changes.
//! - Auto-Cloud files are named after a Windows folder, e.g. %WinAppDataLocalLow%Company/Game/save.dat.
//! - Files with no such folder were saved through Steam's API; the emulator keeps those in GSE Saves.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use steamroom::generated::{CCloudGetAppFileChangelistRequest, CCloudGetAppFileChangelistResponse};

use crate::launch;
use crate::library::Library;
use crate::steam;

/// Steam's Auto-Cloud folders, inside the prefix's Windows user folder.
const ROOTS: [(&str, &str); 5] = [
    ("%WinMyDocuments%", "Documents"),
    ("%WinAppDataLocal%", "AppData/Local"),
    ("%WinAppDataLocalLow%", "AppData/LocalLow"),
    ("%WinAppDataRoaming%", "AppData/Roaming"),
    ("%WinSavedGames%", "Saved Games"),
];
const GAME_INSTALL: &str = "%GameInstall%";

/// The folders Cloud files map into.
struct Dirs {
    game: PathBuf,
    /// The prefix's Windows user folder.
    user: PathBuf,
    /// Where the emulator keeps files saved through Steam's API.
    remote: PathBuf,
}

#[derive(Debug, PartialEq)]
enum Status {
    New,
    Same,
    CloudNewer,
    LocalNewer,
    /// Deleted or forgotten on Cloud.
    Deleted,
}

/// `megh steam cloud <slug>`
pub fn list(slug: &str) -> Result<()> {
    let library = Library::load()?;
    let game = library.games.get(slug).with_context(|| format!("'{slug}' is not installed"))?;
    let app_id = game.steam_app_id.with_context(|| format!("'{slug}' isn't a Steam game"))?;
    let prefix = launch::prefix_path(slug)?;
    let user = launch::user_dir(&prefix).with_context(|| format!("no Wine prefix yet; run it once: megh run {slug}"))?;
    let dirs = Dirs {
        game: game.install_dir.clone(),
        remote: user.join("AppData/Roaming/GSE Saves").join(app_id.to_string()).join("remote"),
        user,
    };

    let request = CCloudGetAppFileChangelistRequest { appid: Some(app_id), synced_change_number: Some(0) };
    let reply: CCloudGetAppFileChangelistResponse = steam::call("Cloud.GetAppFileChangelist#1", &request)?;
    if reply.files.is_empty() {
        println!("No Steam Cloud files for {} ({app_id}).", game.name);
        return Ok(());
    }
    println!(
        "Steam Cloud files for {} ({app_id}), change {}:",
        game.name,
        reply.current_change_number.unwrap_or(0)
    );
    for file in &reply.files {
        let prefix = file
            .path_prefix_index
            .and_then(|i| reply.path_prefixes.get(i as usize))
            .map_or("", String::as_str);
        let name = format!("{prefix}{}", file.file_name());
        let time = file.time_stamp.unwrap_or(0);
        println!("  {name} ({} bytes, {})", file.raw_file_size(), date(time));
        let Some(path) = local_path(&name, &dirs) else {
            println!("    -> unknown location; would be skipped");
            continue;
        };
        let deleted = file.persist_state.unwrap_or(0) != 0;
        let state = status(deleted, &hex(file.sha_file()), time, local(&path)?);
        println!("    -> {} ({})", path.display(), describe(&state));
    }
    Ok(())
}

/// Where a Cloud file goes. None for an unknown folder or a name that would leave its folder.
fn local_path(name: &str, dirs: &Dirs) -> Option<PathBuf> {
    let name = name.replace('\\', "/");
    let (base, rest) = if let Some(rest) = name.strip_prefix(GAME_INSTALL) {
        (dirs.game.clone(), rest)
    } else if name.starts_with('%') {
        let (token, dir) = ROOTS.iter().find(|(token, _)| name.starts_with(token))?;
        (dirs.user.join(dir), &name[token.len()..])
    } else {
        (dirs.remote.clone(), name.as_str())
    };
    let rest = Path::new(rest);
    let safe = rest.components().next().is_some() && rest.components().all(|c| matches!(c, Component::Normal(_)));
    safe.then(|| base.join(rest))
}

fn status(deleted: bool, cloud_sha: &str, cloud_time: u64, local: Option<(String, u64)>) -> Status {
    match local {
        _ if deleted => Status::Deleted,
        None => Status::New,
        Some((sha, _)) if sha == cloud_sha => Status::Same,
        Some((_, time)) if time > cloud_time => Status::LocalNewer,
        Some(_) => Status::CloudNewer,
    }
}

fn describe(status: &Status) -> &'static str {
    match status {
        Status::New => "not here yet",
        Status::Same => "same as here",
        Status::CloudNewer => "newer on Cloud",
        Status::LocalNewer => "newer here; would be kept",
        Status::Deleted => "deleted on Cloud; would be skipped",
    }
}

/// The local copy's SHA-1 and modified time, if there is one.
fn local(path: &Path) -> Result<Option<(String, u64)>> {
    if !path.is_file() {
        return Ok(None);
    }
    let out = Command::new("shasum").args(["-a", "1"]).arg(path).output()?;
    let text = String::from_utf8(out.stdout)?;
    let sha = text.split_whitespace().next().context("shasum gave no output")?.to_string();
    let time = fs::metadata(path)?.modified()?.duration_since(UNIX_EPOCH)?.as_secs();
    Ok(Some((sha, time)))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A Unix time as local "YYYY-MM-DD HH:MM".
fn date(secs: u64) -> String {
    Command::new("date")
        .args(["-r", &secs.to_string(), "+%F %R"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map_or_else(|| secs.to_string(), |s| s.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs() -> Dirs {
        Dirs {
            game: PathBuf::from("/games/x"),
            user: PathBuf::from("/prefix/drive_c/users/crossover"),
            remote: PathBuf::from("/prefix/drive_c/users/crossover/AppData/Roaming/GSE Saves/1/remote"),
        }
    }

    #[test]
    fn cloud_names_map_into_the_prefix() {
        let d = dirs();
        let path = |name: &str| local_path(name, &d).map(|p| p.to_string_lossy().into_owned());
        assert_eq!(
            path("%WinAppDataLocalLow%Roboatino/ShogunShowdown/SaveData.dat").unwrap(),
            "/prefix/drive_c/users/crossover/AppData/LocalLow/Roboatino/ShogunShowdown/SaveData.dat"
        );
        // Local isn't mistaken for LocalLow, or the other way round.
        assert_eq!(path("%WinAppDataLocal%UNDERTALE/file0").unwrap(), "/prefix/drive_c/users/crossover/AppData/Local/UNDERTALE/file0");
        assert_eq!(path("%WinMyDocuments%My Games\\X\\a.sav").unwrap(), "/prefix/drive_c/users/crossover/Documents/My Games/X/a.sav");
        assert_eq!(path("%GameInstall%saves/slot1").unwrap(), "/games/x/saves/slot1");
        // Saved through Steam's API: the emulator's folder.
        assert_eq!(path("profile.sav").unwrap(), "/prefix/drive_c/users/crossover/AppData/Roaming/GSE Saves/1/remote/profile.sav");
    }

    #[test]
    fn unknown_or_escaping_names_are_refused() {
        let d = dirs();
        assert!(local_path("%MacAppSupport%Game/save", &d).is_none());
        assert!(local_path("%WinAppDataRoaming%../../escape", &d).is_none());
        assert!(local_path("/etc/passwd", &d).is_none());
        assert!(local_path("%GameInstall%", &d).is_none());
    }

    #[test]
    fn status_compares_hash_then_time() {
        let here = |sha: &str, time| Some((sha.to_string(), time));
        assert_eq!(status(false, "aa", 100, None), Status::New);
        assert_eq!(status(false, "aa", 100, here("aa", 500)), Status::Same);
        assert_eq!(status(false, "aa", 100, here("bb", 50)), Status::CloudNewer);
        assert_eq!(status(false, "aa", 100, here("bb", 500)), Status::LocalNewer);
        assert_eq!(status(true, "aa", 100, here("aa", 100)), Status::Deleted);
    }

    #[test]
    fn hex_is_lowercase_and_padded() {
        assert_eq!(hex(&[0x0a, 0xff]), "0aff");
    }
}
