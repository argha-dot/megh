//! Steam API emulator (gbe_fork) for Steam games, applied before each launch.
//! - Swaps each steam_api(64).dll in the game for the emulator's; Steam's is kept as <name>.orig.
//! - Writes steam_settings/ beside it: app id, interface versions (from Steam's DLL), user config.
//! - A DLL that's already the emulator is left alone; a game update's new DLL gets swapped again.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::Result;
use regex::bytes::Regex;

use crate::runtime::{self, SteamEmu};
use crate::steam;

const DLLS: [&str; 2] = ["steam_api.dll", "steam_api64.dll"];

/// Interface version strings, as gbe_fork's generate_interfaces looks for them.
const INTERFACE_PATTERNS: &[&str] = &[
    r"STEAMAPPS_INTERFACE_VERSION\d+",
    r"SteamApps\d+",
    r"STEAMAPPLIST_INTERFACE_VERSION\d+",
    r"STEAMAPPTICKET_INTERFACE_VERSION\d+",
    r"SteamClient\d+",
    r"STEAMCONTROLLER_INTERFACE_VERSION",
    r"SteamController\d+",
    r"SteamFriends\d+",
    r"SteamGameServerStats\d+",
    r"SteamGameCoordinator\d+",
    r"SteamGameServer\d+",
    r"STEAMHTMLSURFACE_INTERFACE_VERSION_\d+",
    r"STEAMHTTP_INTERFACE_VERSION\d+",
    r"SteamInput\d+",
    r"STEAMINVENTORY_INTERFACE_V\d+",
    r"SteamMatchMakingServers\d+",
    r"SteamMatchMaking\d+",
    r"SteamMatchGameSearch\d+",
    r"SteamParties\d+",
    r"STEAMMUSIC_INTERFACE_VERSION\d+",
    r"STEAMMUSICREMOTE_INTERFACE_VERSION\d+",
    r"SteamNetworkingMessages\d+",
    r"SteamNetworkingSockets\d+",
    r"SteamNetworkingUtils\d+",
    r"SteamNetworking\d+",
    r"STEAMPARENTALSETTINGS_INTERFACE_VERSION\d+",
    r"STEAMREMOTEPLAY_INTERFACE_VERSION\d+",
    r"STEAMREMOTESTORAGE_INTERFACE_VERSION\d+",
    r"STEAMSCREENSHOTS_INTERFACE_VERSION\d+",
    r"STEAMTIMELINE_INTERFACE_V\d+",
    r"STEAMUGC_INTERFACE_VERSION\d+",
    r"SteamUser\d+",
    r"STEAMUSERSTATS_INTERFACE_VERSION\d+",
    r"SteamUtils\d+",
    r"STEAMVIDEO_INTERFACE_V\d+",
    r"STEAMUNIFIEDMESSAGES_INTERFACE_VERSION\d+",
    r"SteamMasterServerUpdater\d+",
];

/// Run before launching a Steam game.
/// - Games without a Steam DLL (DRM-free) are untouched, and the emulator isn't downloaded.
pub fn prepare(game_dir: &Path, exe: &Path, app_id: u32) -> Result<()> {
    // An unreadable exe is reported by the launch itself.
    if has_steamstub(exe).unwrap_or(false) {
        eprintln!(
            "Warning: {} has Steam DRM (SteamStub); megh can't remove it yet, so it may not start.",
            exe.display()
        );
    }
    let dlls = find_dlls(game_dir)?;
    if dlls.is_empty() {
        return Ok(());
    }
    let emu = runtime::steam_emu()?;
    let user = steam::account()?;
    for dll in &dlls {
        if swap(dll, &emu, app_id, user.as_ref())? {
            println!("Using the Steam emulator for {}", dll.display());
        }
    }
    Ok(())
}

/// steam_api(64).dll anywhere under `dir` (Unity keeps it in <game>_Data/Plugins/<arch>/).
fn find_dlls(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        // file_type doesn't follow symlinks.
        let kind = entry.file_type()?;
        if kind.is_dir() {
            found.extend(find_dlls(&path)?);
        } else if kind.is_file() && is_steam_api(&path) {
            found.push(path);
        }
    }
    found.sort();
    Ok(found)
}

fn is_steam_api(path: &Path) -> bool {
    path.file_name().is_some_and(|n| DLLS.iter().any(|d| n.eq_ignore_ascii_case(d)))
}

/// Puts the emulator in place of Steam's DLL. Returns whether anything changed.
fn swap(dll: &Path, emu: &SteamEmu, app_id: u32, user: Option<&(String, u64)>) -> Result<bool> {
    let is_64 = dll.file_name().is_some_and(|n| n.eq_ignore_ascii_case("steam_api64.dll"));
    let emu_bytes = fs::read(if is_64 { &emu.x64 } else { &emu.x86 })?;
    let original = fs::read(dll)?;
    if original == emu_bytes {
        return Ok(false);
    }
    // Replaces an older .orig, e.g. after a game update.
    fs::rename(dll, orig_path(dll))?;
    fs::write(dll, &emu_bytes)?;
    write_settings(&dll.with_file_name("steam_settings"), &original, app_id, user)?;
    Ok(true)
}

fn orig_path(dll: &Path) -> PathBuf {
    let mut name = dll.file_name().unwrap_or_default().to_os_string();
    name.push(".orig");
    dll.with_file_name(name)
}

/// steam_settings/ for the emulator.
/// - steam_interfaces.txt is regenerated from each new original DLL.
/// - The other files are only created if missing, so hand edits stay.
fn write_settings(dir: &Path, original: &[u8], app_id: u32, user: Option<&(String, u64)>) -> Result<()> {
    fs::create_dir_all(dir)?;
    let found = interfaces(original);
    if !found.is_empty() {
        fs::write(dir.join("steam_interfaces.txt"), found.join("\n") + "\n")?;
    }
    write_new(&dir.join("steam_appid.txt"), &format!("{app_id}\n"))?;
    let mut ini = String::from("[user::general]\n");
    if let Some((name, steam_id)) = user {
        ini += &format!("account_name={name}\naccount_steamid={steam_id}\n");
    }
    ini += "language=english\n";
    write_new(&dir.join("configs.user.ini"), &ini)
}

fn write_new(path: &Path, text: &str) -> Result<()> {
    if !path.exists() {
        fs::write(path, text)?;
    }
    Ok(())
}

/// Interface versions Steam's DLL was built with, e.g. "SteamUser021".
/// - A port of gbe_fork's generate_interfaces.
fn interfaces(dll: &[u8]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for pattern in INTERFACE_PATTERNS {
        let re = Regex::new(pattern).expect("valid pattern");
        let mut matches: Vec<String> = re
            .find_iter(dll)
            .map(|m| String::from_utf8_lossy(m.as_bytes()).into_owned())
            .collect();
        // Newer SDKs only really export SteamClient017; other SteamClient strings are leftovers.
        if *pattern == r"SteamClient\d+" && matches.len() > 1 && matches.iter().any(|m| m == "SteamClient017") {
            matches.retain(|m| m == "SteamClient017");
        }
        for m in matches {
            if !found.contains(&m) {
                found.push(m);
            }
        }
    }
    found
}

/// Whether the exe is wrapped in SteamStub DRM, which adds a ".bind" PE section.
fn has_steamstub(exe: &Path) -> Result<bool> {
    let mut head = Vec::new();
    File::open(exe)?.take(4096).read_to_end(&mut head)?;
    Ok(has_bind_section(&head))
}

/// Looks through the PE section table in the first bytes of an exe.
fn has_bind_section(head: &[u8]) -> bool {
    let u16_at = |i: usize| head.get(i..i + 2).map(|b| u16::from_le_bytes([b[0], b[1]]) as usize);
    let Some(pe) = head.get(0x3c..0x40).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize) else {
        return false;
    };
    if head.get(pe..pe + 4) != Some(b"PE\0\0".as_slice()) {
        return false;
    }
    let (Some(count), Some(optional_size)) = (u16_at(pe + 6), u16_at(pe + 20)) else {
        return false;
    };
    // Section headers are 40 bytes; each starts with an 8-byte, NUL-padded name.
    let table = pe + 24 + optional_size;
    (0..count).any(|i| {
        let at = table + i * 40;
        head.get(at..at + 8).is_some_and(|name| name.starts_with(b".bind"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interfaces_follow_generate_interfaces() {
        let dll = b"MZ..SteamUser021\0SteamClient017\0SteamClient020\0STEAMAPPS_INTERFACE_VERSION008\0SteamUser021\0junk";
        assert_eq!(interfaces(dll), ["STEAMAPPS_INTERFACE_VERSION008", "SteamClient017", "SteamUser021"]);
        // Without SteamClient017, every SteamClient version is kept.
        assert_eq!(interfaces(b"SteamClient020\0SteamClient021"), ["SteamClient020", "SteamClient021"]);
        // Longer names aren't cut short by their prefixes.
        assert_eq!(interfaces(b"SteamGameServerStats001\0SteamNetworkingSockets012"), ["SteamGameServerStats001", "SteamNetworkingSockets012"]);
        assert!(interfaces(b"no interfaces here").is_empty());
    }

    /// Fake emulator DLLs and a Unity-style game with Steam's 64-bit DLL.
    fn setup(tmp: &Path) -> (SteamEmu, PathBuf) {
        let emu = SteamEmu { x86: tmp.join("emu/steam_api.dll"), x64: tmp.join("emu/steam_api64.dll") };
        fs::create_dir_all(tmp.join("emu")).unwrap();
        fs::write(&emu.x86, "emu32").unwrap();
        fs::write(&emu.x64, "emu64").unwrap();
        let dll = tmp.join("game/Game_Data/Plugins/x86_64/steam_api64.dll");
        fs::create_dir_all(dll.parent().unwrap()).unwrap();
        fs::write(&dll, "steam SteamUser021\0").unwrap();
        (emu, dll)
    }

    #[test]
    fn swap_keeps_the_original_and_writes_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let (emu, dll) = setup(tmp.path());
        let user = ("gaben".to_string(), 76561197960287930);
        assert!(swap(&dll, &emu, 2084000, Some(&user)).unwrap());

        assert_eq!(fs::read_to_string(&dll).unwrap(), "emu64");
        assert_eq!(fs::read_to_string(orig_path(&dll)).unwrap(), "steam SteamUser021\0");
        let settings = dll.with_file_name("steam_settings");
        let read = |f: &str| fs::read_to_string(settings.join(f)).unwrap();
        assert_eq!(read("steam_appid.txt"), "2084000\n");
        assert_eq!(read("steam_interfaces.txt"), "SteamUser021\n");
        assert_eq!(
            read("configs.user.ini"),
            "[user::general]\naccount_name=gaben\naccount_steamid=76561197960287930\nlanguage=english\n"
        );

        // Already the emulator: nothing changes.
        assert!(!swap(&dll, &emu, 2084000, Some(&user)).unwrap());
        assert_eq!(fs::read_to_string(orig_path(&dll)).unwrap(), "steam SteamUser021\0");
    }

    #[test]
    fn a_game_update_is_swapped_again_keeping_hand_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let (emu, dll) = setup(tmp.path());
        swap(&dll, &emu, 1, None).unwrap();
        let settings = dll.with_file_name("steam_settings");
        fs::write(settings.join("configs.user.ini"), "[user::general]\nlanguage=german\n").unwrap();

        // The update brings a new Steam DLL.
        fs::write(&dll, "steam SteamUser023\0").unwrap();
        assert!(swap(&dll, &emu, 1, None).unwrap());
        assert_eq!(fs::read_to_string(&dll).unwrap(), "emu64");
        assert_eq!(fs::read_to_string(orig_path(&dll)).unwrap(), "steam SteamUser023\0");
        assert_eq!(fs::read_to_string(settings.join("steam_interfaces.txt")).unwrap(), "SteamUser023\n");
        assert_eq!(fs::read_to_string(settings.join("configs.user.ini")).unwrap(), "[user::general]\nlanguage=german\n");
    }

    #[test]
    fn the_32_bit_dll_gets_the_32_bit_emulator() {
        let tmp = tempfile::tempdir().unwrap();
        let (emu, _) = setup(tmp.path());
        let dll = tmp.path().join("game/STEAM_API.DLL");
        fs::write(&dll, "steam").unwrap();
        swap(&dll, &emu, 1, None).unwrap();
        assert_eq!(fs::read_to_string(&dll).unwrap(), "emu32");
        // No account: the emulator picks its own name and ID.
        let ini = fs::read_to_string(dll.with_file_name("steam_settings/configs.user.ini")).unwrap();
        assert_eq!(ini, "[user::general]\nlanguage=english\n");
    }

    #[test]
    fn find_dlls_searches_subfolders() {
        let tmp = tempfile::tempdir().unwrap();
        let (_, dll) = setup(tmp.path());
        let game = tmp.path().join("game");
        fs::write(game.join("Steam_Api.dll"), "x").unwrap();
        fs::write(game.join("steam_api64.dll.orig"), "x").unwrap();
        fs::write(game.join("steamclient64.dll"), "x").unwrap();
        assert_eq!(find_dlls(&game).unwrap(), [dll, game.join("Steam_Api.dll")]);
    }

    /// A PE header with the given section names (no optional header).
    fn fake_pe(sections: &[&str]) -> Vec<u8> {
        let mut bytes = vec![0u8; 0x200];
        bytes[0..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        bytes[0x40..0x44].copy_from_slice(b"PE\0\0");
        bytes[0x46..0x48].copy_from_slice(&(sections.len() as u16).to_le_bytes());
        for (i, name) in sections.iter().enumerate() {
            let at = 0x58 + i * 40;
            bytes[at..at + name.len()].copy_from_slice(name.as_bytes());
        }
        bytes
    }

    #[test]
    fn steamstub_is_spotted_by_its_bind_section() {
        assert!(has_bind_section(&fake_pe(&[".text", ".rdata", ".bind"])));
        assert!(!has_bind_section(&fake_pe(&[".text", ".rdata"])));
        assert!(!has_bind_section(b"not an exe"));
    }
}
