//! Steam Cloud saves: compare a game's Cloud files with this Mac, download and upload them.
//! - Uploads delete a Cloud file only when the game deleted it here since the last sync.
//! - Cloud's copies of overwritten or deleted files are kept in cloud/<slug>/<timestamp>/.
//! - Auto-Cloud files are named after a Windows folder, e.g. %WinAppDataLocalLow%Company/Game/save.dat.
//! - Files with no such folder were saved through Steam's API; the emulator keeps those in GSE Saves.
//! - Each sync records a baseline (cloud/<slug>.yml), so a change on one side isn't mistaken for a conflict.
//! - Real conflicts (changed on both sides) are settled once for the whole game, like Steam does.
//! - The game's Auto-Cloud rules (app info `ufs`) say which local files belong to Cloud.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use prost::Message;
use serde::{Deserialize, Serialize};
use steamroom::client::{LoggedIn, SteamClient};
use steamroom::depot::AppId;
use steamroom::generated::{
    CCloudBeginAppUploadBatchRequest, CCloudBeginAppUploadBatchResponse, CCloudClientBeginFileUploadRequest,
    CCloudClientBeginFileUploadResponse, CCloudClientCommitFileUploadRequest, CCloudClientCommitFileUploadResponse,
    CCloudClientDeleteFileRequest, CCloudClientDeleteFileResponse, CCloudClientFileDownloadRequest,
    CCloudClientFileDownloadResponse, CCloudCompleteAppUploadBatchRequest,
    CCloudCompleteAppUploadBatchResponse, CCloudGetAppFileChangelistRequest, CCloudGetAppFileChangelistResponse,
    ClientCloudFileUploadBlockDetails,
};
use steamroom::types::key_value::{KeyValue, KvValue};

use crate::library::{Game, Library};
use crate::{confirm, data_dir, launch, saves, steam};

/// Steam's Auto-Cloud folders, inside the prefix's Windows user folder.
const ROOTS: [(&str, &str); 5] = [
    ("%WinMyDocuments%", "Documents"),
    ("%WinAppDataLocal%", "AppData/Local"),
    ("%WinAppDataLocalLow%", "AppData/LocalLow"),
    ("%WinAppDataRoaming%", "AppData/Roaming"),
    ("%WinSavedGames%", "Saved Games"),
];
const GAME_INSTALL: &str = "%GameInstall%";

/// gbe_fork's renaming of characters in Steam API file names (its sanitize_file_name).
const GBE_SWAPS: [(&str, &str); 6] = [
    ("|", ".V_SLASH."),
    (":", ".COLON."),
    ("*", ".ASTERISK."),
    ("\"", ".QUOTE."),
    ("?", ".Q_MARK."),
    ("%", ".PERCENT."),
];

/// The folders Cloud files map into.
struct Dirs {
    game: PathBuf,
    /// The prefix's Windows user folder.
    user: PathBuf,
    /// Where the emulator keeps files saved through Steam's API.
    remote: PathBuf,
}

/// What Steam Cloud has for a game.
struct CloudState {
    change_number: u64,
    files: Vec<Remote>,
    /// Only fetched when asked for.
    rules: Option<Rules>,
}

/// A file as Steam Cloud lists it.
#[derive(Clone)]
struct Remote {
    /// Full Cloud name, e.g. %WinAppDataLocalLow%Company/Game/save.dat.
    name: String,
    /// The name without its folder, as Steam lists it.
    bare: String,
    sha: String,
    time: u64,
    /// Bytes.
    size: u64,
    /// Deleted or forgotten on Cloud.
    deleted: bool,
}

/// A local file on its way to Cloud.
struct Upload {
    name: String,
    data: Vec<u8>,
    sha: String,
    time: u64,
}

/// The game's Auto-Cloud rules (Windows only).
#[derive(Default, Debug, PartialEq)]
struct Rules {
    files: Vec<Rule>,
    /// Bytes.
    quota: Option<u64>,
    max_files: Option<u64>,
}

/// One `savefiles` entry, e.g. %WinAppDataLocalLow% + MisterMorrisGames/Haiku/ + *.haiku.
#[derive(Debug, PartialEq)]
struct Rule {
    token: String,
    path: String,
    pattern: String,
    recursive: bool,
}

/// One file and how Cloud compares with this Mac.
struct CloudFile {
    name: String,
    /// None if it's only on this Mac.
    remote: Option<Remote>,
    local_time: Option<u64>,
    /// None if megh doesn't know where it goes.
    path: Option<PathBuf>,
    status: Status,
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum Status {
    New,
    Same,
    /// Only Cloud changed since the last sync.
    CloudChanged,
    /// Only this Mac changed since the last sync.
    LocalChanged,
    /// Deleted on this Mac since the last sync; Cloud still has that version.
    LocalDeleted,
    /// Changed on both sides, or different with no sync to go by.
    Conflict,
    Deleted,
    /// A folder megh can't map.
    Unknown,
    /// Matches the game's Cloud rules, but isn't on Cloud.
    LocalOnly,
}

#[derive(Debug, PartialEq)]
enum Choice {
    Cloud,
    Local,
    Quit,
}

/// What both sides last agreed on, saved in <data_dir>/cloud/<slug>.yml after each sync.
#[derive(Serialize, Deserialize, Default, Debug, PartialEq)]
struct Baseline {
    change_number: u64,
    /// Cloud name -> SHA-1.
    files: BTreeMap<String, String>,
}

/// `megh steam cloud <slug> [--download | --upload]`
pub fn cloud(slug: &str, download: bool, upload: bool) -> Result<()> {
    let library = Library::load()?;
    let game = library.games.get(slug).with_context(|| format!("'{slug}' is not installed"))?;
    let app_id = game.steam_app_id.with_context(|| format!("'{slug}' isn't a Steam game"))?;
    let prefix = launch::prefix_path(slug)?;
    let dirs = dirs(slug, game, app_id, &prefix)?;
    let base_path = baseline_path(slug)?;
    let base = load_baseline(&base_path)?;

    let state = fetch(app_id, true)?;
    let rules = state.rules.unwrap_or_default();
    let steam_id = steam::account()?.map(|(_, id)| id);
    let here = locals(&rules, &dirs, steam_id)?;
    if state.files.is_empty() && here.is_empty() {
        println!("No Steam Cloud files for {} ({app_id}).", game.name);
        return Ok(());
    }
    let files = compare(&state.files, &here, &dirs, base.as_ref())?;
    println!("{}: Steam Cloud vs this Mac", game.name);
    println!("  Cloud rules: {}", describe_rules(&rules));
    print_table(&files);
    if upload {
        let Some((up, down)) = choose_upload(slug, &files)? else {
            println!("Cancelled.");
            return Ok(());
        };
        if !down.is_empty() {
            apply(slug, game, &prefix, app_id, &down)?;
        }
        let (change_number, remote) = if up.is_empty() {
            println!("Nothing to upload.");
            (state.change_number, state.files)
        } else {
            push(slug, app_id, &rules, &state.files, &up)?
        };
        return save_baseline(&base_path, &baseline(change_number, &remote));
    }
    if !download {
        return Ok(());
    }
    let Some(take) = choose(&files, true)? else {
        println!("Cancelled.");
        return Ok(());
    };
    if take.is_empty() {
        println!("Nothing to download.");
    } else {
        apply(slug, game, &prefix, app_id, &take)?;
    }
    save_baseline(&base_path, &baseline(state.change_number, &state.files))
}

/// Before `megh run`: downloads what changed on Cloud since the last sync.
/// - Quiet unless something changed; asks only on a real conflict.
/// - Returns false if the user quit at the conflict prompt.
pub fn pull(slug: &str, game: &Game, prefix: &Path) -> Result<bool> {
    let app_id = game.steam_app_id.with_context(|| format!("'{slug}' isn't a Steam game"))?;
    let base_path = baseline_path(slug)?;
    let base = load_baseline(&base_path)?;
    let state = fetch(app_id, false)?;
    if base.as_ref().is_some_and(|b| b.change_number == state.change_number) {
        println!("Steam Cloud: no changes.");
        return Ok(true);
    }

    let dirs = dirs(slug, game, app_id, prefix)?;
    let files = compare(&state.files, &BTreeMap::new(), &dirs, base.as_ref())?;
    let busy = files.iter().any(|f| matches!(f.status, Status::New | Status::CloudChanged | Status::Conflict));
    if busy {
        println!("Steam Cloud vs this Mac:");
        print_table(&files);
    }
    let Some(take) = choose(&files, false)? else {
        return Ok(false);
    };
    if !take.is_empty() {
        apply(slug, game, prefix, app_id, &take)?;
    } else if !busy {
        println!("Steam Cloud: no changes.");
    }
    save_baseline(&base_path, &baseline(state.change_number, &state.files))?;
    Ok(true)
}

/// After `megh run`: uploads what the game saved.
/// - Quiet unless something changed; asks only if Cloud changed too (another device played meanwhile).
pub fn push_after_run(slug: &str, game: &Game, prefix: &Path) -> Result<()> {
    let app_id = game.steam_app_id.with_context(|| format!("'{slug}' isn't a Steam game"))?;
    let dirs = dirs(slug, game, app_id, prefix)?;
    let base_path = baseline_path(slug)?;
    let base = load_baseline(&base_path)?;
    let state = fetch(app_id, true)?;
    let rules = state.rules.unwrap_or_default();
    let steam_id = steam::account()?.map(|(_, id)| id);
    let here = locals(&rules, &dirs, steam_id)?;
    let files = compare(&state.files, &here, &dirs, base.as_ref())?;

    let has = |wanted: &[Status]| files.iter().filter(|f| wanted.contains(&f.status)).count();
    let cloud_side = has(&[Status::New, Status::CloudChanged, Status::Conflict]);
    let local_side = has(&[Status::LocalChanged, Status::LocalDeleted, Status::LocalOnly, Status::Conflict]);
    let (up, down) = sides(&files);
    let (change_number, remote) = match (local_side > 0, cloud_side > 0) {
        (false, false) => {
            println!("Steam Cloud: up to date.");
            return Ok(());
        }
        (false, true) => {
            println!("Steam Cloud changed while you played; it'll download on the next run.");
            return Ok(());
        }
        (true, false) => push(slug, app_id, &rules, &state.files, &up)?,
        (true, true) => {
            println!("Steam Cloud changed while you played:");
            print_table(&files);
            match ask_conflict(cloud_side)? {
                Choice::Local => push(slug, app_id, &rules, &state.files, &up)?,
                Choice::Cloud => {
                    apply(slug, game, prefix, app_id, &down)?;
                    (state.change_number, state.files)
                }
                Choice::Quit => {
                    println!("Left both sides as they are.");
                    return Ok(());
                }
            }
        }
    };
    save_baseline(&base_path, &baseline(change_number, &remote))
}

/// Files that differ, by the side that would win: (local copy goes up, Cloud copy comes down).
fn sides(files: &[CloudFile]) -> (Vec<&CloudFile>, Vec<&CloudFile>) {
    let pick = |wanted: &[Status]| files.iter().filter(|f| wanted.contains(&f.status)).collect::<Vec<_>>();
    use Status::*;
    (
        pick(&[LocalChanged, LocalDeleted, LocalOnly, Conflict, CloudChanged]),
        pick(&[New, CloudChanged, Conflict, LocalChanged, LocalDeleted]),
    )
}

fn dirs(slug: &str, game: &Game, app_id: u32, prefix: &Path) -> Result<Dirs> {
    let user = launch::user_dir(prefix).with_context(|| format!("no Wine prefix yet; run it once: megh run {slug}"))?;
    Ok(Dirs {
        game: game.install_dir.clone(),
        remote: user.join("AppData/Roaming/GSE Saves").join(app_id.to_string()).join("remote"),
        user,
    })
}

/// Backs up, then downloads `take` and moves the files into place.
fn apply(slug: &str, game: &Game, prefix: &Path, app_id: u32, take: &[&CloudFile]) -> Result<()> {
    let replaced: Vec<PathBuf> = take.iter().filter_map(|f| f.path.clone()).filter(|p| p.is_file()).collect();
    saves::backup_with(slug, game, prefix, &replaced)?;
    let replies = steam::session(async |client| {
        let mut out = Vec::new();
        for file in take {
            let remote = file.remote.as_ref().context("not on Steam Cloud")?;
            out.push(download_info(client, app_id, remote).await?);
        }
        Ok(out)
    })?;

    // Everything is fetched first, so a failure leaves the saves as they were.
    let mut parts = Vec::new();
    for (file, reply) in take.iter().zip(&replies) {
        let fetched = match (&file.remote, file.path.as_deref()) {
            (Some(remote), Some(dest)) => fetch_file(reply, remote, dest).map(|part| (part, dest)),
            _ => Err(anyhow::anyhow!("not on Steam Cloud, or no local path")),
        };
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

/// The game's Cloud change number and files, and with `with_rules` its Auto-Cloud rules. One login.
fn fetch(app_id: u32, with_rules: bool) -> Result<CloudState> {
    steam::session(async |client| {
        let (change_number, files) = changelist(client, app_id).await?;
        let rules = if with_rules {
            Some(rules(&client.app_details(AppId(app_id)).await?.key_values))
        } else {
            None
        };
        Ok(CloudState { change_number, files, rules })
    })
}

/// The game's Cloud change number and files.
async fn changelist(client: &SteamClient<LoggedIn>, app_id: u32) -> Result<(u64, Vec<Remote>)> {
    let request = CCloudGetAppFileChangelistRequest { appid: Some(app_id), synced_change_number: Some(0) };
    let reply: CCloudGetAppFileChangelistResponse = rpc(client, "Cloud.GetAppFileChangelist#1", &request).await?;
    let files = reply
        .files
        .iter()
        .map(|file| {
            let folder = file
                .path_prefix_index
                .and_then(|i| reply.path_prefixes.get(i as usize))
                .map_or("", String::as_str);
            let bare = file.file_name().to_string();
            Remote {
                name: format!("{folder}{bare}"),
                bare,
                sha: hex(file.sha_file()),
                time: file.time_stamp.unwrap_or(0),
                size: file.raw_file_size().into(),
                deleted: file.persist_state.unwrap_or(0) != 0,
            }
        })
        .collect();
    Ok((reply.current_change_number.unwrap_or(0), files))
}

/// One Steam service call.
async fn rpc<T: Message + Default>(client: &SteamClient<LoggedIn>, method: &str, request: &impl Message) -> Result<T> {
    Ok(client.call_service_method(method, &request.encode_to_vec()).await?.decode()?)
}

/// The Windows `savefiles` rules and limits from the app info's `ufs` section.
fn rules(app: &KeyValue) -> Rules {
    let ufs = app.get("ufs");
    let text = |kv: &KeyValue, key: &str| kv.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let number = |key: &str| ufs.and_then(|u| u.get(key)).and_then(|v| v.as_str()).and_then(|s| s.parse().ok());
    let mut files = Vec::new();
    if let Some(KvValue::Children(entries)) = ufs.and_then(|u| u.get("savefiles")).map(|s| &s.value) {
        for entry in entries.values() {
            let windows = match entry.get("platforms").map(|p| &p.value) {
                Some(KvValue::Children(list)) => list.values().any(|p| matches!(p.as_str(), Some("Windows" | "All"))),
                _ => true,
            };
            // Mac and Linux roots have no token here.
            let Some(token) = root_token(&text(entry, "root")) else {
                continue;
            };
            if windows {
                files.push(Rule {
                    token,
                    path: text(entry, "path"),
                    pattern: text(entry, "pattern"),
                    recursive: text(entry, "recursive") == "1",
                });
            }
        }
    }
    Rules { files, quota: number("quota"), max_files: number("maxnumfiles") }
}

/// A `ufs` root name as the Cloud name token, e.g. WinAppDataLocalLow -> %WinAppDataLocalLow%.
fn root_token(root: &str) -> Option<String> {
    if root.eq_ignore_ascii_case("gameinstall") {
        return Some(GAME_INSTALL.to_string());
    }
    let token = format!("%{root}%");
    ROOTS.iter().any(|(t, _)| *t == token).then_some(token)
}

fn describe_rules(rules: &Rules) -> String {
    let mut parts: Vec<String> = rules.files.iter().map(|r| format!("{}{}{}", r.token, r.path, r.pattern)).collect();
    if parts.is_empty() {
        parts.push("none (only files saved through Steam's API)".to_string());
    }
    if let Some(max) = rules.max_files {
        parts.push(format!("up to {max} files"));
    }
    if let Some(quota) = rules.quota {
        parts.push(format!("{:.1} MB", quota as f64 / 1_000_000.0));
    }
    parts.join("; ")
}

/// Local files that belong to Cloud: the rules' matches plus the emulator's Steam API files.
/// - Cloud name -> local path.
/// - Rules with {64BitSteamID} / {Steam3AccountID} need the logged-in account.
fn locals(rules: &Rules, dirs: &Dirs, steam_id: Option<u64>) -> Result<BTreeMap<String, PathBuf>> {
    let mut found = BTreeMap::new();
    for rule in &rules.files {
        let mut folder = rule.path.replace('\\', "/");
        if folder.contains('{') {
            let Some(id) = steam_id else { continue };
            // The account ID is the Steam ID's low 32 bits.
            folder = folder
                .replace("{64BitSteamID}", &id.to_string())
                .replace("{Steam3AccountID}", &(id & 0xffff_ffff).to_string());
        }
        if !folder.is_empty() && !folder.ends_with('/') {
            folder.push('/');
        }
        let Some(dir) = root_dir(&rule.token, dirs).and_then(|root| safe_join(&root, &folder)) else {
            continue;
        };
        let deep = if rule.recursive { "**/" } else { "" };
        let pattern = format!("{}/{deep}{}", glob::Pattern::escape(&dir.to_string_lossy()), rule.pattern);
        for path in glob::glob(&pattern)?.filter_map(Result::ok) {
            if let (true, Ok(rel)) = (is_plain_file(&path), path.strip_prefix(&dir)) {
                found.insert(format!("{}{folder}{}", rule.token, rel.to_string_lossy()), path);
            }
        }
    }
    let pattern = format!("{}/**/*", glob::Pattern::escape(&dirs.remote.to_string_lossy()));
    for path in glob::glob(&pattern)?.filter_map(Result::ok) {
        if let (true, Ok(rel)) = (is_plain_file(&path), path.strip_prefix(&dirs.remote)) {
            found.insert(steam_api_name(&rel.to_string_lossy()), path);
        }
    }
    Ok(found)
}

/// A real file, not a link or a half-downloaded part.
fn is_plain_file(path: &Path) -> bool {
    let part = path.extension().is_some_and(|e| e == "megh-part");
    !part && path.symlink_metadata().is_ok_and(|m| m.is_file())
}

/// Cloud files compared with this Mac and the last sync; `here` adds files only on this Mac.
fn compare(
    remote: &[Remote],
    here: &BTreeMap<String, PathBuf>,
    dirs: &Dirs,
    base: Option<&Baseline>,
) -> Result<Vec<CloudFile>> {
    let mut files = remote
        .iter()
        .map(|r| {
            let path = local_path(&r.name, dirs);
            let mine = path.as_deref().map(local).transpose()?.flatten();
            let synced = base.and_then(|b| b.files.get(&r.name)).map(String::as_str);
            let status = match path {
                None => Status::Unknown,
                Some(_) => status(r.deleted, &r.sha, mine.as_ref().map(|(s, _)| s.as_str()), synced),
            };
            Ok(CloudFile {
                name: r.name.clone(),
                remote: Some(r.clone()),
                local_time: mine.map(|(_, t)| t),
                path,
                status,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    for (name, path) in here {
        if remote.iter().any(|r| &r.name == name) {
            continue;
        }
        let mine = local(path)?;
        files.push(CloudFile {
            name: name.clone(),
            remote: None,
            local_time: mine.map(|(_, t)| t),
            path: Some(path.clone()),
            status: Status::LocalOnly,
        });
    }
    Ok(files)
}

fn print_table(files: &[CloudFile]) {
    let width = files.iter().map(|f| f.name.len()).max().unwrap_or(0);
    println!("  {:width$}   {:16}   {:16}", "", "Cloud", "This Mac");
    for f in files {
        let cloud = f.remote.as_ref().map_or_else(|| "-".to_string(), |r| date(r.time));
        let here = f.local_time.map_or_else(|| "-".to_string(), date);
        println!("  {:width$}   {:16}   {:16}   {}", f.name, cloud, here, describe(f));
    }
}

fn describe(file: &CloudFile) -> &'static str {
    match file.status {
        Status::New => "download",
        Status::Same => "same",
        Status::CloudChanged => "changed on Cloud; download",
        Status::LocalChanged => "changed here; kept",
        Status::LocalDeleted => "deleted here",
        Status::Conflict if file.local_time > file.remote.as_ref().map(|r| r.time) => "conflict (Mac newer)",
        Status::Conflict => "conflict (Cloud newer)",
        Status::Deleted => "deleted on Cloud; skipped",
        Status::Unknown => "unknown folder; skipped",
        Status::LocalOnly => "only here",
    }
}

/// The files to download, or None to cancel.
/// - New and Cloud-changed files always; conflicting ones only if the user keeps Cloud.
/// - `confirm_first`: ask before downloading even without a conflict.
fn choose(files: &[CloudFile], confirm_first: bool) -> Result<Option<Vec<&CloudFile>>> {
    let new: Vec<_> = files.iter().filter(|f| matches!(f.status, Status::New | Status::CloudChanged)).collect();
    let conflicts: Vec<_> = files.iter().filter(|f| f.status == Status::Conflict).collect();
    let keep_cloud = if conflicts.is_empty() {
        if confirm_first && !new.is_empty() && !confirm(&format!("Download {} file(s)?", new.len()), true)? {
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

/// For `--upload`: (files to upload, conflicting files to download instead), or None to cancel.
/// - Changed-here and only-here files go up; conflicts follow the whole-game choice.
/// - Refuses while Cloud has changes this Mac hasn't downloaded, so nothing newer is overwritten.
fn choose_upload<'a>(slug: &str, files: &'a [CloudFile]) -> Result<Option<(Vec<&'a CloudFile>, Vec<&'a CloudFile>)>> {
    let pending = files.iter().filter(|f| matches!(f.status, Status::New | Status::CloudChanged)).count();
    if pending > 0 {
        bail!("Steam Cloud has {pending} file(s) this Mac hasn't downloaded; first run: megh steam cloud {slug} --download");
    }
    let changed: Vec<_> = files
        .iter()
        .filter(|f| matches!(f.status, Status::LocalChanged | Status::LocalDeleted | Status::LocalOnly))
        .collect();
    let conflicts: Vec<_> = files.iter().filter(|f| f.status == Status::Conflict).collect();
    if conflicts.is_empty() {
        if !changed.is_empty() && !confirm(&format!("Send {} change(s) to Steam Cloud?", changed.len()), true)? {
            return Ok(None);
        }
        return Ok(Some((changed, Vec::new())));
    }
    Ok(match ask_conflict(conflicts.len())? {
        Choice::Local => Some((changed.into_iter().chain(conflicts).collect(), Vec::new())),
        Choice::Cloud => Some((changed, conflicts)),
        Choice::Quit => None,
    })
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

fn baseline_path(slug: &str) -> Result<PathBuf> {
    Ok(data_dir()?.join("cloud").join(format!("{slug}.yml")))
}

fn load_baseline(path: &Path) -> Result<Option<Baseline>> {
    if !path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(path)?;
    Ok(Some(serde_saphyr::from_str(&text).with_context(|| format!("bad {}", path.display()))?))
}

fn save_baseline(path: &Path, base: &Baseline) -> Result<()> {
    fs::create_dir_all(path.parent().context("bad path")?)?;
    fs::write(path, serde_saphyr::to_string(base)?)?;
    Ok(())
}

/// The Cloud side as both sides now agree on it.
/// - Kept-local conflicts record Cloud's version too, so the same conflict isn't asked again.
/// - A file deleted on Cloud is recorded as "", so a later copy on this Mac counts as new.
fn baseline(change_number: u64, remote: &[Remote]) -> Baseline {
    let sha = |r: &Remote| if r.deleted { String::new() } else { r.sha.clone() };
    let files = remote.iter().map(|r| (r.name.clone(), sha(r))).collect();
    Baseline { change_number, files }
}

/// Where to download a file from: tries the full Cloud name, then the bare one.
async fn download_info(
    client: &SteamClient<LoggedIn>,
    app_id: u32,
    file: &Remote,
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
fn fetch_file(reply: &CCloudClientFileDownloadResponse, file: &Remote, dest: &Path) -> Result<PathBuf> {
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

/// Sends `up` in one batch, after saving Cloud's copies of the files it replaces or deletes.
/// - Files gone from this Mac are deleted on Cloud.
/// - Returns Cloud's new change number and files.
fn push(slug: &str, app_id: u32, rules: &Rules, remote: &[Remote], up: &[&CloudFile]) -> Result<(u64, Vec<Remote>)> {
    let mut sends = Vec::new();
    let mut deletes = Vec::new();
    for file in up {
        let path = file.path.as_deref().context("no local path")?;
        match local(path)? {
            Some((sha, time)) => sends.push(Upload { name: file.name.clone(), data: fs::read(path)?, sha, time }),
            None => deletes.push(file.name.clone()),
        }
    }
    let sizes: Vec<_> = sends.iter().map(|s| (s.name.clone(), s.data.len() as u64)).collect();
    check_limits(rules, remote, &sizes)?;
    let replaced: Vec<&Remote> = up.iter().filter_map(|f| f.remote.as_ref()).filter(|r| !r.deleted).collect();
    let snapshot = data_dir()?.join("cloud").join(slug).join(stamp()?);

    steam::session(async |client| {
        for remote in &replaced {
            let dest = snapshot_path(&snapshot, &remote.name).with_context(|| format!("bad Cloud name {}", remote.name))?;
            let reply = download_info(client, app_id, remote).await?;
            let part = fetch_file(&reply, remote, &dest).with_context(|| format!("couldn't save Cloud's copy of {}", remote.name))?;
            fs::rename(part, &dest)?;
        }
        if !replaced.is_empty() {
            println!("Saved Cloud's copies to {}", snapshot.display());
        }

        let names = sends.iter().map(|s| s.name.clone()).collect();
        let begin = CCloudBeginAppUploadBatchRequest {
            appid: Some(app_id),
            // Not the Mac's own name: that stays private.
            machine_name: Some("megh".to_string()),
            files_to_upload: names,
            files_to_delete: deletes.clone(),
            ..Default::default()
        };
        let batch: CCloudBeginAppUploadBatchResponse = rpc(client, "Cloud.BeginAppUploadBatch#1", &begin).await?;
        let mut result = Ok(());
        for send in &sends {
            result = send_file(client, app_id, batch.batch_id(), send).await.with_context(|| format!("couldn't upload {}", send.name));
            if result.is_err() {
                break;
            }
        }
        for name in &deletes {
            if result.is_err() {
                break;
            }
            let delete = CCloudClientDeleteFileRequest {
                appid: Some(app_id),
                filename: Some(name.clone()),
                is_explicit_delete: Some(true),
                upload_batch_id: Some(batch.batch_id()),
            };
            let sent: Result<CCloudClientDeleteFileResponse> = rpc(client, "Cloud.ClientDeleteFile#1", &delete).await;
            result = sent.map(|_| ()).with_context(|| format!("couldn't delete {name} on Steam Cloud"));
        }
        // EResult: 1 OK, 2 Fail.
        let complete = CCloudCompleteAppUploadBatchRequest {
            appid: Some(app_id),
            batch_id: Some(batch.batch_id()),
            batch_eresult: Some(if result.is_ok() { 1 } else { 2 }),
        };
        let _: CCloudCompleteAppUploadBatchResponse = rpc(client, "Cloud.CompleteAppUploadBatchBlocking#1", &complete).await?;
        result?;
        if !sends.is_empty() {
            println!("Uploaded {} file(s) to Steam Cloud.", sends.len());
        }
        if !deletes.is_empty() {
            println!("Deleted {} file(s) on Steam Cloud.", deletes.len());
        }
        changelist(client, app_id).await
    })
}

/// One file: Steam says where to send it, then is told whether it worked.
async fn send_file(client: &SteamClient<LoggedIn>, app_id: u32, batch_id: u64, file: &Upload) -> Result<()> {
    let size = u32::try_from(file.data.len()).context("file too big")?;
    let sha = unhex(&file.sha)?;
    let begin = CCloudClientBeginFileUploadRequest {
        appid: Some(app_id),
        file_size: Some(size),
        raw_file_size: Some(size),
        file_sha: Some(sha.clone()),
        time_stamp: Some(file.time),
        filename: Some(file.name.clone()),
        can_encrypt: Some(false),
        upload_batch_id: Some(batch_id),
        ..Default::default()
    };
    let reply: CCloudClientBeginFileUploadResponse = rpc(client, "Cloud.ClientBeginFileUpload#1", &begin).await?;
    let sent = if reply.encrypt_file() {
        Err(anyhow!("Steam wants it encrypted"))
    } else {
        reply.block_requests.iter().try_for_each(|block| send_block(block, &file.data))
    };
    let commit = CCloudClientCommitFileUploadRequest {
        transfer_succeeded: Some(sent.is_ok()),
        appid: Some(app_id),
        file_sha: Some(sha),
        filename: Some(file.name.clone()),
    };
    let committed: CCloudClientCommitFileUploadResponse = rpc(client, "Cloud.ClientCommitFileUpload#1", &commit).await?;
    sent?;
    if !committed.file_committed() {
        bail!("Steam didn't accept it");
    }
    Ok(())
}

/// Sends one block of a file with curl, as Steam asks.
fn send_block(block: &ClientCloudFileUploadBlockDetails, data: &[u8]) -> Result<()> {
    // Steam's EHTTPMethod.
    let method = match block.http_method() {
        3 => "POST",
        4 => "PUT",
        other => bail!("unexpected upload method {other}"),
    };
    let body = match &block.explicit_body_data {
        Some(body) => body.as_slice(),
        None => {
            let start = usize::try_from(block.block_offset())?;
            data.get(start..start + block.block_length() as usize).context("upload block is outside the file")?
        }
    };
    let scheme = if block.use_https() { "https" } else { "http" };
    let url = format!("{scheme}://{}/{}", block.url_host(), block.url_path().trim_start_matches('/'));
    let mut curl = Command::new("curl");
    curl.args(["--fail", "-s", "-X", method, "--data-binary", "@-"]);
    for header in &block.request_headers {
        curl.arg("-H").arg(format!("{}: {}", header.name(), header.value()));
    }
    // curl's own form Content-Type would be wrong; send none unless Steam gave one.
    if !block.request_headers.iter().any(|h| h.name().eq_ignore_ascii_case("content-type")) {
        curl.args(["-H", "Content-Type:"]);
    }
    let mut child = curl.arg(&url).stdin(Stdio::piped()).spawn()?;
    child.stdin.take().context("no stdin for curl")?.write_all(body)?;
    if !child.wait()?.success() {
        bail!("upload failed");
    }
    Ok(())
}

/// Refuses an upload that would take the game over its Cloud file count or size limit.
/// - `uploads`: (Cloud name, bytes); a name already on Cloud replaces that file.
fn check_limits(rules: &Rules, remote: &[Remote], uploads: &[(String, u64)]) -> Result<()> {
    let mut sizes: BTreeMap<&str, u64> = remote.iter().filter(|r| !r.deleted).map(|r| (r.name.as_str(), r.size)).collect();
    for (name, size) in uploads {
        sizes.insert(name, *size);
    }
    let count = sizes.len() as u64;
    let total: u64 = sizes.values().sum();
    if let Some(max) = rules.max_files.filter(|max| count > *max) {
        bail!("that would be {count} files on Steam Cloud; the game allows {max}");
    }
    if let Some(quota) = rules.quota.filter(|quota| total > *quota) {
        bail!("that would be {total} bytes on Steam Cloud; the game allows {quota}");
    }
    Ok(())
}

/// Where Cloud's copy of a file goes in a snapshot folder, e.g. WinAppDataLocalLow/Company/Game/save.dat.
fn snapshot_path(dir: &Path, name: &str) -> Option<PathBuf> {
    let name = name.replace('\\', "/");
    let rest = match name.strip_prefix('%') {
        Some(after) => after.replacen('%', "/", 1),
        None => gbe_name(&name),
    };
    safe_join(dir, &rest)
}

/// Now as "YYYY-MM-DD_HH-MM-SS", like save backups.
fn stamp() -> Result<String> {
    let out = Command::new("date").arg("+%Y-%m-%d_%H-%M-%S").output()?;
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

/// The one file in a zip.
fn unzip(raw: &[u8]) -> Result<Vec<u8>> {
    let mut archive = zip::ZipArchive::new(Cursor::new(raw))?;
    let mut bytes = Vec::new();
    archive.by_index(0)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The local folder for a Cloud name token.
fn root_dir(token: &str, dirs: &Dirs) -> Option<PathBuf> {
    if token == GAME_INSTALL {
        return Some(dirs.game.clone());
    }
    ROOTS.iter().find(|(t, _)| *t == token).map(|(_, dir)| dirs.user.join(dir))
}

/// `base` + `rest`, unless `rest` would leave `base`.
fn safe_join(base: &Path, rest: &str) -> Option<PathBuf> {
    let rest = Path::new(rest);
    rest.components().all(|c| matches!(c, Component::Normal(_))).then(|| base.join(rest))
}

/// Where a Cloud file goes. None for an unknown folder or a name that would leave its folder.
fn local_path(name: &str, dirs: &Dirs) -> Option<PathBuf> {
    let name = name.replace('\\', "/");
    let (base, rest) = if let Some(after) = name.strip_prefix('%') {
        let end = after.find('%')? + 2;
        (root_dir(&name[..end], dirs)?, name[end..].to_string())
    } else {
        (dirs.remote.clone(), gbe_name(&name))
    };
    if rest.is_empty() {
        return None;
    }
    safe_join(&base, &rest)
}

/// How gbe_fork stores a Steam API file name.
fn gbe_name(name: &str) -> String {
    let mut out = name.strip_prefix("./").unwrap_or(name).to_string();
    for (from, to) in GBE_SWAPS {
        out = out.replace(from, to);
    }
    out
}

/// The Steam API file name for a file gbe_fork stored (undoes `gbe_name`).
fn steam_api_name(stored: &str) -> String {
    let mut out = stored.replace('\\', "/");
    for (from, to) in GBE_SWAPS {
        out = out.replace(to, from);
    }
    out
}

/// `synced`: the file's SHA-1 at the last sync, if any; "" if it was deleted on Cloud by then.
fn status(deleted: bool, cloud: &str, local: Option<&str>, synced: Option<&str>) -> Status {
    match local {
        // Both sides had agreed it was gone; the game has saved it again.
        Some(_) if deleted && synced == Some("") => Status::LocalOnly,
        _ if deleted => Status::Deleted,
        // Cloud still has what was synced: only this Mac deleted it.
        None if synced == Some(cloud) => Status::LocalDeleted,
        // Deleted here, changed on Cloud.
        None if synced.is_some_and(|s| !s.is_empty()) => Status::Conflict,
        None => Status::New,
        Some(local) if local == cloud => Status::Same,
        // Cloud still has what was synced: only this Mac changed.
        Some(_) if synced == Some(cloud) => Status::LocalChanged,
        // This Mac still has what was synced: only Cloud changed.
        Some(local) if synced == Some(local) => Status::CloudChanged,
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

fn unhex(text: &str) -> Result<Vec<u8>> {
    if !text.is_ascii() || !text.len().is_multiple_of(2) {
        bail!("bad hex {text}");
    }
    (0..text.len()).step_by(2).map(|i| Ok(u8::from_str_radix(&text[i..i + 2], 16)?)).collect()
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
        assert!(local_path("%unterminated", &d).is_none());
    }

    #[test]
    fn steam_api_names_undo_gbe_renaming() {
        let name = "slot:1?|*\"%.sav";
        assert_eq!(steam_api_name(&gbe_name(name)), name);
        assert_eq!(steam_api_name("dir/profile.sav"), "dir/profile.sav");
    }

    /// Haiku's real `ufs` section, plus a recursive rule and a Steam ID folder.
    const UFS: &str = r#""1231880" { "ufs" {
        "maxnumfiles" "10"
        "quota" "10000000"
        "savefiles" {
            "0" { "path" "MisterMorrisGames/Haiku/" "pattern" "*.haiku" "root" "WinAppDataLocalLow" }
            "1" { "path" "MisterMorrisGames/Haiku/" "pattern" "*.haiku" "root" "MacAppSupport" }
            "2" { "path" "saves/{64BitSteamID}" "pattern" "*" "root" "gameinstall" "recursive" "1" }
            "3" { "path" "linux" "pattern" "*" "root" "WinMyDocuments" "platforms" { "1" "Linux" } }
        }
    } }"#;

    #[test]
    fn rules_keep_windows_entries_and_limits() {
        let r = rules(&KeyValue::from_text(UFS).unwrap());
        assert_eq!(r.max_files, Some(10));
        assert_eq!(r.quota, Some(10_000_000));
        let names: Vec<_> = r.files.iter().map(|f| format!("{}{}{}", f.token, f.path, f.pattern)).collect();
        assert_eq!(names, ["%WinAppDataLocalLow%MisterMorrisGames/Haiku/*.haiku", "%GameInstall%saves/{64BitSteamID}*"]);
        assert!(r.files[1].recursive);
        assert_eq!(rules(&KeyValue::from_text(r#""1" { "common" { } }"#).unwrap()), Rules::default());
    }

    fn write(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "x").unwrap();
    }

    #[test]
    fn locals_follow_the_rules_and_the_emulator_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let d = Dirs {
            game: tmp.path().join("game"),
            user: tmp.path().join("user"),
            remote: tmp.path().join("remote"),
        };
        write(&d.user.join("AppData/LocalLow/MisterMorrisGames/Haiku/001.haiku"));
        write(&d.user.join("AppData/LocalLow/MisterMorrisGames/Haiku/Player.log"));
        write(&d.user.join("AppData/LocalLow/MisterMorrisGames/Haiku/002.haiku.megh-part"));
        write(&d.game.join("saves/76561197960287930/deep/slot1"));
        write(&d.remote.join("slot.COLON.1.sav"));

        let r = rules(&KeyValue::from_text(UFS).unwrap());
        let found = locals(&r, &d, Some(76561197960287930)).unwrap();
        let names: Vec<_> = found.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            [
                "%GameInstall%saves/76561197960287930/deep/slot1",
                "%WinAppDataLocalLow%MisterMorrisGames/Haiku/001.haiku",
                "slot:1.sav",
            ]
        );
        // Without an account, Steam ID folders are skipped.
        assert_eq!(locals(&r, &d, None).unwrap().len(), 2);
    }

    #[test]
    fn status_without_a_sync_compares_hashes() {
        assert_eq!(status(false, "aa", None, None), Status::New);
        assert_eq!(status(false, "aa", Some("aa"), None), Status::Same);
        assert_eq!(status(false, "aa", Some("bb"), None), Status::Conflict);
        assert_eq!(status(true, "aa", Some("aa"), None), Status::Deleted);
    }

    #[test]
    fn status_uses_the_last_sync_to_find_the_changed_side() {
        // Synced "old"; then one side changed.
        assert_eq!(status(false, "old", Some("mine"), Some("old")), Status::LocalChanged);
        assert_eq!(status(false, "theirs", Some("old"), Some("old")), Status::CloudChanged);
        // Both changed: a real conflict.
        assert_eq!(status(false, "theirs", Some("mine"), Some("old")), Status::Conflict);
        // Both changed to the same thing.
        assert_eq!(status(false, "new", Some("new"), Some("old")), Status::Same);
    }

    #[test]
    fn deletes_on_this_mac_are_told_apart_from_new_cloud_files() {
        // Gone here, Cloud unchanged: deleted here, not "new on Cloud".
        assert_eq!(status(false, "old", None, Some("old")), Status::LocalDeleted);
        // Gone here, changed on Cloud.
        assert_eq!(status(false, "theirs", None, Some("old")), Status::Conflict);
        // Deleted on Cloud earlier, then made again on Cloud: new.
        assert_eq!(status(false, "theirs", None, Some("")), Status::New);
        // Deleted on Cloud since the last sync: left alone.
        assert_eq!(status(true, "old", Some("old"), Some("old")), Status::Deleted);
        // Deleted on Cloud by an earlier sync, then saved again here: goes up.
        assert_eq!(status(true, "old", Some("mine"), Some("")), Status::LocalOnly);
        assert_eq!(status(true, "old", None, Some("")), Status::Deleted);
    }

    fn file(status: Status, time: u64, local_time: Option<u64>) -> CloudFile {
        CloudFile {
            name: "%WinAppDataLocalLow%Co/Game/save".into(),
            remote: Some(Remote {
                name: "%WinAppDataLocalLow%Co/Game/save".into(),
                bare: "save".into(),
                sha: "aa".into(),
                time,
                size: 1,
                deleted: false,
            }),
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
    fn without_conflicts_cloud_changes_download_and_local_ones_stay() {
        let files = [
            file(Status::New, 1, None),
            file(Status::CloudChanged, 1, Some(1)),
            file(Status::LocalChanged, 1, Some(1)),
            // Deleted here: not brought back.
            file(Status::LocalDeleted, 1, None),
            file(Status::Same, 1, Some(1)),
            file(Status::Deleted, 1, None),
            file(Status::LocalOnly, 1, Some(1)),
        ];
        let take = choose(&files, false).unwrap().unwrap();
        let picked: Vec<_> = take.iter().map(|f| f.status).collect();
        assert_eq!(picked, [Status::New, Status::CloudChanged]);
    }

    #[test]
    fn after_a_run_the_winning_side_takes_every_difference() {
        let files = [
            file(Status::New, 1, None),
            file(Status::CloudChanged, 1, Some(1)),
            file(Status::LocalChanged, 1, Some(1)),
            file(Status::LocalDeleted, 1, None),
            file(Status::LocalOnly, 1, Some(1)),
            file(Status::Conflict, 1, Some(1)),
            file(Status::Same, 1, Some(1)),
            file(Status::Deleted, 1, None),
            file(Status::Unknown, 1, None),
        ];
        let (up, down) = sides(&files);
        let statuses = |list: Vec<&CloudFile>| list.iter().map(|f| f.status).collect::<Vec<_>>();
        use Status::*;
        assert_eq!(statuses(up), [CloudChanged, LocalChanged, LocalDeleted, LocalOnly, Conflict]);
        assert_eq!(statuses(down), [New, CloudChanged, LocalChanged, LocalDeleted, Conflict]);
    }

    #[test]
    fn upload_waits_until_cloud_changes_are_downloaded() {
        let files = [file(Status::LocalChanged, 1, Some(1)), file(Status::CloudChanged, 1, Some(1))];
        let Err(err) = choose_upload("haiku", &files) else { panic!("upload went ahead") };
        assert!(err.to_string().contains("--download"), "{err}");
    }

    fn remote(name: &str, size: u64, deleted: bool) -> Remote {
        Remote { name: name.into(), bare: name.into(), sha: "aa".into(), time: 1, size, deleted }
    }

    #[test]
    fn uploads_stay_within_the_games_limits() {
        let rules = Rules { files: Vec::new(), quota: Some(100), max_files: Some(2) };
        let cloud = [remote("a", 40, false), remote("b", 40, false), remote("gone", 90, true)];
        // Replacing a file counts its new size, not both; deleted files don't count.
        assert!(check_limits(&rules, &cloud, &[("a".into(), 60)]).is_ok());
        assert!(check_limits(&rules, &cloud, &[("a".into(), 61)]).unwrap_err().to_string().contains("allows 100"));
        assert!(check_limits(&rules, &cloud, &[("c".into(), 1)]).unwrap_err().to_string().contains("allows 2"));
        assert!(check_limits(&Rules::default(), &cloud, &[("c".into(), 1000)]).is_ok());
    }

    #[test]
    fn snapshots_keep_the_cloud_folder_layout() {
        let dir = Path::new("/snap");
        let path = |name: &str| snapshot_path(dir, name).map(|p| p.to_string_lossy().into_owned());
        assert_eq!(path("%WinAppDataLocalLow%Co/Game/save.dat").unwrap(), "/snap/WinAppDataLocalLow/Co/Game/save.dat");
        assert_eq!(path("slot:1.sav").unwrap(), "/snap/slot.COLON.1.sav");
        assert!(path("%WinAppDataLocal%../../escape").is_none());
    }

    #[test]
    fn baseline_round_trips_through_yaml() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cloud/haiku.yml");
        assert!(load_baseline(&path).unwrap().is_none());
        let remote = [Remote {
            name: "%WinAppDataLocalLow%MisterMorrisGames/Haiku/001.haiku".into(),
            bare: "001.haiku".into(),
            sha: "aa".into(),
            time: 1,
            size: 1,
            deleted: false,
        }];
        let base = baseline(42, &remote);
        save_baseline(&path, &base).unwrap();
        assert_eq!(load_baseline(&path).unwrap(), Some(base));
        // Files deleted on Cloud are recorded as "".
        let gone = Remote { deleted: true, ..remote[0].clone() };
        assert_eq!(baseline(43, &[gone]).files.values().next().unwrap(), "");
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
        assert_eq!(unhex("0aff").unwrap(), [0x0a, 0xff]);
        assert!(unhex("0af").is_err());
        assert!(unhex("zz").is_err());
    }
}
