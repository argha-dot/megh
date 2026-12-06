//! Steam Cloud saves: compare a game's Cloud files with this Mac, and download them.
//! - Download only for now: nothing on Steam changes.
//! - Auto-Cloud files are named after a Windows folder, e.g. %WinAppDataLocalLow%Company/Game/save.dat.
//! - Files with no such folder were saved through Steam's API; the emulator keeps those in GSE Saves.
//! - Conflicts (on both sides, but different) are settled once for the whole game, like Steam does.

use std::fs::{self, File};
use std::io::{self, Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use prost::Message;
use steamroom::client::{LoggedIn, SteamClient};
use steamroom::generated::{
    CCloudClientFileDownloadRequest, CCloudClientFileDownloadResponse, CCloudGetAppFileChangelistRequest,
    CCloudGetAppFileChangelistResponse,
};

use crate::library::Library;
use crate::{confirm, launch, saves, steam};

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

/// One Cloud file and how it compares with this Mac.
struct CloudFile {
    /// Full Cloud name, e.g. %WinAppDataLocalLow%Company/Game/save.dat.
    name: String,
    /// The name without its folder, as Steam lists it.
    bare: String,
    sha: String,
    time: u64,
    local_time: Option<u64>,
    /// None if megh doesn't know where it goes.
    path: Option<PathBuf>,
    status: Status,
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum Status {
    New,
    Same,
    /// On both sides, but different.
    Conflict,
    /// Deleted or forgotten on Cloud.
    Deleted,
    /// A folder megh can't map.
    Unknown,
}

#[derive(Debug, PartialEq)]
enum Choice {
    Cloud,
    Local,
    Quit,
}

/// `megh steam cloud <slug> [--download]`
pub fn cloud(slug: &str, download: bool) -> Result<()> {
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

    let files = list(app_id, &dirs)?;
    if files.is_empty() {
        println!("No Steam Cloud files for {} ({app_id}).", game.name);
        return Ok(());
    }
    println!("{}: Steam Cloud vs this Mac", game.name);
    print_table(&files);
    if !download {
        return Ok(());
    }
    let Some(take) = choose(&files)? else {
        println!("Cancelled.");
        return Ok(());
    };
    if take.is_empty() {
        println!("Nothing to download.");
        return Ok(());
    }

    let replaced: Vec<PathBuf> = take.iter().filter_map(|f| f.path.clone()).filter(|p| p.is_file()).collect();
    saves::backup_with(slug, game, &prefix, &replaced)?;
    let replies = steam::session(async |client| {
        let mut out = Vec::new();
        for file in &take {
            out.push(download_info(client, app_id, file).await?);
        }
        Ok(out)
    })?;

    // Everything is fetched first, so a failure leaves the saves as they were.
    let mut parts = Vec::new();
    for (file, reply) in take.iter().zip(&replies) {
        let fetched = file
            .path
            .as_deref()
            .context("no local path")
            .and_then(|dest| Ok((fetch(reply, file, dest)?, dest)));
        match fetched {
            Ok(part) => parts.push(part),
            Err(e) => {
                for (part, _) in &parts {
                    let _ = fs::remove_file(part);
                }
                return Err(e.context(format!("couldn't download {}; nothing was changed", file.name)));
            }
        }
    }
    for (part, dest) in &parts {
        fs::rename(part, dest)?;
    }
    println!("Downloaded {} file(s) from Steam Cloud.", parts.len());
    Ok(())
}

/// The game's Cloud files, compared with this Mac.
fn list(app_id: u32, dirs: &Dirs) -> Result<Vec<CloudFile>> {
    let request = CCloudGetAppFileChangelistRequest { appid: Some(app_id), synced_change_number: Some(0) };
    let reply: CCloudGetAppFileChangelistResponse = steam::call("Cloud.GetAppFileChangelist#1", &request)?;
    reply
        .files
        .iter()
        .map(|file| {
            let folder = file
                .path_prefix_index
                .and_then(|i| reply.path_prefixes.get(i as usize))
                .map_or("", String::as_str);
            let bare = file.file_name().to_string();
            let name = format!("{folder}{bare}");
            let path = local_path(&name, dirs);
            let sha = hex(file.sha_file());
            let here = path.as_deref().map(local).transpose()?.flatten();
            let deleted = file.persist_state.unwrap_or(0) != 0;
            let status = match path {
                None => Status::Unknown,
                Some(_) => status(deleted, &sha, here.as_ref().map(|(s, _)| s.as_str())),
            };
            Ok(CloudFile {
                name,
                bare,
                sha,
                time: file.time_stamp.unwrap_or(0),
                local_time: here.map(|(_, t)| t),
                path,
                status,
            })
        })
        .collect()
}

fn print_table(files: &[CloudFile]) {
    let width = files.iter().map(|f| f.name.len()).max().unwrap_or(0);
    println!("  {:width$}   {:16}   {:16}", "", "Cloud", "This Mac");
    for f in files {
        let here = f.local_time.map_or_else(|| "-".to_string(), date);
        println!("  {:width$}   {:16}   {:16}   {}", f.name, date(f.time), here, describe(f));
    }
}

fn describe(file: &CloudFile) -> &'static str {
    match file.status {
        Status::New => "download",
        Status::Same => "same",
        Status::Conflict if file.local_time > Some(file.time) => "conflict (Mac newer)",
        Status::Conflict => "conflict (Cloud newer)",
        Status::Deleted => "deleted on Cloud; skipped",
        Status::Unknown => "unknown folder; skipped",
    }
}

/// The files to download, or None to cancel.
/// - New files always; conflicting ones only if the user keeps Cloud.
fn choose(files: &[CloudFile]) -> Result<Option<Vec<&CloudFile>>> {
    let new: Vec<_> = files.iter().filter(|f| f.status == Status::New).collect();
    let conflicts: Vec<_> = files.iter().filter(|f| f.status == Status::Conflict).collect();
    let keep_cloud = if conflicts.is_empty() {
        if !new.is_empty() && !confirm(&format!("Download {} file(s)?", new.len()), true)? {
            return Ok(None);
        }
        false
    } else {
        match ask_conflict(conflicts.len())? {
            Choice::Cloud => true,
            Choice::Local => false,
            Choice::Quit => return Ok(None),
        }
    };
    Ok(Some(new.into_iter().chain(conflicts.into_iter().filter(|_| keep_cloud)).collect()))
}

/// Asks until it gets an answer; there's no default, so a stray Enter can't pick a side.
fn ask_conflict(count: usize) -> Result<Choice> {
    loop {
        print!("{count} conflict(s). Keep [c]loud, keep [l]ocal, or [q]uit? ");
        io::stdout().flush()?;
        let mut line = String::new();
        if io::stdin().read_line(&mut line)? == 0 {
            return Ok(Choice::Quit);
        }
        if let Some(choice) = parse_choice(&line) {
            return Ok(choice);
        }
    }
}

fn parse_choice(input: &str) -> Option<Choice> {
    match input.trim().to_lowercase().as_str() {
        "c" | "cloud" => Some(Choice::Cloud),
        "l" | "local" => Some(Choice::Local),
        "q" | "quit" => Some(Choice::Quit),
        _ => None,
    }
}

/// Where to download a file from: tries the full Cloud name, then the bare one.
async fn download_info(
    client: &SteamClient<LoggedIn>,
    app_id: u32,
    file: &CloudFile,
) -> Result<CCloudClientFileDownloadResponse> {
    match file_url(client, app_id, &file.name).await {
        Err(e) if file.name != file.bare => file_url(client, app_id, &file.bare).await.map_err(|_| e),
        result => result,
    }
}

async fn file_url(client: &SteamClient<LoggedIn>, app_id: u32, filename: &str) -> Result<CCloudClientFileDownloadResponse> {
    let request = CCloudClientFileDownloadRequest {
        appid: Some(app_id),
        filename: Some(filename.to_string()),
        ..Default::default()
    };
    let reply = client.call_service_method("Cloud.ClientFileDownload#1", &request.encode_to_vec()).await?;
    Ok(reply.decode()?)
}

/// Downloads a file next to `dest` as <name>.megh-part, checked against Steam's SHA-1.
/// - Returns the part file; the caller moves it into place.
fn fetch(reply: &CCloudClientFileDownloadResponse, file: &CloudFile, dest: &Path) -> Result<PathBuf> {
    if reply.encrypted() {
        bail!("it's encrypted on Steam Cloud");
    }
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".megh-part");
    let part = dest.with_file_name(name);
    fs::create_dir_all(dest.parent().context("bad path")?)?;

    let scheme = if reply.use_https() { "https" } else { "http" };
    let url = format!("{scheme}://{}/{}", reply.url_host(), reply.url_path().trim_start_matches('/'));
    let mut curl = Command::new("curl");
    curl.args(["-L", "--fail", "-s", "-o"]).arg(&part);
    for header in &reply.request_headers {
        curl.arg("-H").arg(format!("{}: {}", header.name(), header.value()));
    }
    let result = (|| {
        if !curl.arg(&url).status()?.success() {
            bail!("download failed");
        }
        // Stored zipped when the sizes differ.
        if reply.file_size() != reply.raw_file_size() {
            fs::write(&part, unzip(&fs::read(&part)?)?)?;
        }
        if local(&part)?.map(|(sha, _)| sha) != Some(file.sha.clone()) {
            bail!("checksum mismatch");
        }
        File::options().write(true).open(&part)?.set_modified(UNIX_EPOCH + Duration::from_secs(file.time))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result.map(|()| part)
}

/// The one file in a zip.
fn unzip(raw: &[u8]) -> Result<Vec<u8>> {
    let mut archive = zip::ZipArchive::new(Cursor::new(raw))?;
    let mut bytes = Vec::new();
    archive.by_index(0)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Where a Cloud file goes. None for an unknown folder or a name that would leave its folder.
fn local_path(name: &str, dirs: &Dirs) -> Option<PathBuf> {
    let name = name.replace('\\', "/");
    let (base, rest) = if let Some(rest) = name.strip_prefix(GAME_INSTALL) {
        (dirs.game.clone(), rest.to_string())
    } else if name.starts_with('%') {
        let (token, dir) = ROOTS.iter().find(|(token, _)| name.starts_with(token))?;
        (dirs.user.join(dir), name[token.len()..].to_string())
    } else {
        (dirs.remote.clone(), gbe_name(&name))
    };
    let rest = Path::new(&rest);
    let safe = rest.components().next().is_some() && rest.components().all(|c| matches!(c, Component::Normal(_)));
    safe.then(|| base.join(rest))
}

/// How gbe_fork stores a Steam API file name (its sanitize_file_name).
fn gbe_name(name: &str) -> String {
    let swaps = [
        ("|", ".V_SLASH."),
        (":", ".COLON."),
        ("*", ".ASTERISK."),
        ("\"", ".QUOTE."),
        ("?", ".Q_MARK."),
        ("%", ".PERCENT."),
    ];
    let mut out = name.strip_prefix("./").unwrap_or(name).to_string();
    for (from, to) in swaps {
        out = out.replace(from, to);
    }
    out
}

fn status(deleted: bool, cloud_sha: &str, local_sha: Option<&str>) -> Status {
    match local_sha {
        _ if deleted => Status::Deleted,
        None => Status::New,
        Some(sha) if sha == cloud_sha => Status::Same,
        Some(_) => Status::Conflict,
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
        // Saved through Steam's API: the emulator's folder, with its renaming.
        assert_eq!(path("profile.sav").unwrap(), "/prefix/drive_c/users/crossover/AppData/Roaming/GSE Saves/1/remote/profile.sav");
        assert_eq!(path("./slot:1?.sav").unwrap(), "/prefix/drive_c/users/crossover/AppData/Roaming/GSE Saves/1/remote/slot.COLON.1.Q_MARK..sav");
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
    fn status_compares_hashes() {
        assert_eq!(status(false, "aa", None), Status::New);
        assert_eq!(status(false, "aa", Some("aa")), Status::Same);
        assert_eq!(status(false, "aa", Some("bb")), Status::Conflict);
        assert_eq!(status(true, "aa", Some("aa")), Status::Deleted);
    }

    fn file(status: Status, time: u64, local_time: Option<u64>) -> CloudFile {
        CloudFile {
            name: "%WinAppDataLocalLow%Co/Game/save".into(),
            bare: "save".into(),
            sha: "aa".into(),
            time,
            local_time,
            path: Some(PathBuf::from("/x")),
            status,
        }
    }

    #[test]
    fn conflicts_say_which_side_is_newer() {
        assert_eq!(describe(&file(Status::Conflict, 100, Some(200))), "conflict (Mac newer)");
        assert_eq!(describe(&file(Status::Conflict, 200, Some(100))), "conflict (Cloud newer)");
    }

    #[test]
    fn choices_need_an_explicit_answer() {
        assert_eq!(parse_choice("c\n"), Some(Choice::Cloud));
        assert_eq!(parse_choice(" Local "), Some(Choice::Local));
        assert_eq!(parse_choice("q"), Some(Choice::Quit));
        assert_eq!(parse_choice("\n"), None);
        assert_eq!(parse_choice("y"), None);
    }

    #[test]
    fn unzip_reads_the_single_entry() {
        let mut raw = Cursor::new(Vec::new());
        let mut zip = zip::ZipWriter::new(&mut raw);
        zip.start_file("save", zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(b"progress").unwrap();
        zip.finish().unwrap();
        assert_eq!(unzip(raw.get_ref()).unwrap(), b"progress");
    }

    #[test]
    fn hex_is_lowercase_and_padded() {
        assert_eq!(hex(&[0x0a, 0xff]), "0aff");
    }
}
