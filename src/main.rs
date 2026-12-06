mod install;
mod launch;
mod library;
mod runtime;
mod saves;
mod steam;
mod steam_cloud;
mod steam_emu;

use std::io::{self, Write};
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use library::Library;

#[derive(Parser)]
#[command(name = "megh", about = "Install and run Windows games on Apple Silicon Macs with Wine")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Install a GOG offline installer (setup_*.exe), or a Steam game as steam:<appid>
    Install {
        setup: PathBuf,
        #[arg(long, value_enum, default_value_t = install::Method::Auto)]
        method: install::Method,
        /// Runtime id to use instead of auto-picking (see: megh runtimes)
        #[arg(long = "runtime", value_name = "ID")]
        runtime_id: Option<String>,
    },
    /// Add a game that's already on disk (its files stay where they are)
    Add {
        exe: PathBuf,
        /// Game name (default: from goggame-*.info, else the exe's folder name)
        #[arg(long)]
        name: Option<String>,
        /// Runtime id to use instead of auto-picking (see: megh runtimes)
        #[arg(long = "runtime", value_name = "ID")]
        runtime_id: Option<String>,
        /// Arguments always passed to the game (after --)
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// List installed games
    List,
    /// Delete an installed game (saves are backed up first)
    Delete { game: String },
    /// Run an installed game by name, or any Windows .exe by path
    Run {
        game: String,
        /// Show Apple's Metal performance HUD
        #[arg(long)]
        hud: bool,
        /// Write full Wine output to a log file
        #[arg(long)]
        log: bool,
        /// Runtime id for this launch only (see: megh runtimes)
        #[arg(long = "runtime", value_name = "ID")]
        runtime_id: Option<String>,
        /// Graphics layer id for this launch only, e.g. DXVK (see: megh runtimes)
        #[arg(long = "graphics", value_name = "ID")]
        graphics_id: Option<String>,
        /// Arguments passed to the game (after --)
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Show save locations and backups for an installed game
    Saves {
        game: String,
        /// Restore the latest backup (overwrites current saves)
        #[arg(long)]
        restore: bool,
        /// Look up save locations again and update the library
        #[arg(long, conflicts_with = "restore")]
        refresh: bool,
    },
    /// List known Wine runtimes and their status
    Runtimes,
    /// Steam account: login, owned games
    Steam {
        #[command(subcommand)]
        command: SteamCommand,
    },
}

#[derive(Subcommand)]
enum SteamCommand {
    /// Log in with username, password and Steam Guard (the token is kept in the Keychain)
    Login,
    /// Forget the saved login on this Mac
    Logout,
    /// Show the account and check the saved login still works
    Status,
    /// List the games this account owns
    Games,
    /// Download and install a game by app id (see: megh steam games)
    Install {
        app_id: u32,
        /// Runtime id to use instead of auto-picking (see: megh runtimes)
        #[arg(long = "runtime", value_name = "ID")]
        runtime_id: Option<String>,
    },
    /// Compare an installed game's Steam Cloud files with this Mac
    Cloud {
        game: String,
        /// Download them (asks first; a conflict is settled for the whole game)
        #[arg(long)]
        download: bool,
        /// Upload this Mac's changes, including files the game deleted (asks first)
        #[arg(long, conflicts_with = "download")]
        upload: bool,
    },
}

/// ~/Library/Application Support/megh
pub fn data_dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME not set")?;
    Ok(PathBuf::from(home).join("Library/Application Support/megh"))
}

/// Asks a yes/no question; empty input picks `default`.
pub fn confirm(question: &str, default: bool) -> Result<bool> {
    print!("{question} {} ", if default { "[Y/n]" } else { "[y/N]" });
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(parse_answer(&line, default))
}

fn parse_answer(input: &str, default: bool) -> bool {
    match input.trim().to_lowercase().as_str() {
        "y" | "yes" => true,
        "n" | "no" => false,
        _ => default,
    }
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Install { setup, method, runtime_id } => {
            runtime::check_rosetta()?;
            match steam::parse_target(&setup)? {
                Some(_) if !matches!(method, install::Method::Auto) => {
                    anyhow::bail!("--method only applies to GOG installers")
                }
                Some(app_id) => steam::install(app_id, runtime_id.as_deref()),
                None => install::install(&setup, method, runtime_id.as_deref()),
            }
        }
        Command::Add { exe, name, runtime_id, args } => {
            runtime::check_rosetta()?;
            install::add(&exe, name, runtime_id.as_deref(), args)
        }
        Command::List => {
            let library = Library::load()?;
            if library.games.is_empty() {
                println!("No games installed. Add one with: megh install <setup.exe>");
            }
            let width = library.games.keys().map(String::len).max().unwrap_or(0);
            for (slug, game) in &library.games {
                println!("{slug:width$}  {}", game.name);
            }
            Ok(())
        }
        Command::Delete { game } => install::delete(&game),
        Command::Run { game, hud, log, runtime_id, graphics_id, args } => {
            runtime::check_rosetta()?;
            let library = Library::load()?;
            if let Some(entry) = library.games.get(&game) {
                let exe = entry.install_dir.join(&entry.exe);
                let id = runtime_id.as_deref().or(entry.runtime.as_deref());
                let rt = runtime::resolve(id, &exe)?;
                let gfx = graphics_id.as_deref().or(entry.graphics.as_deref()).map(runtime::graphics).transpose()?;
                let prefix = launch::prefix_path(&game)?;
                saves::backup(&game, entry, &prefix)?;
                if let Some(app_id) = entry.steam_app_id {
                    // A Cloud problem (offline, logged out) never stops a launch.
                    match steam_cloud::pull(&game, entry, &prefix) {
                        Ok(true) => {}
                        Ok(false) => {
                            println!("Not launching.");
                            return Ok(());
                        }
                        Err(e) => eprintln!("Warning: Steam Cloud check failed ({e:#}); launching anyway."),
                    }
                    steam_emu::prepare(&entry.install_dir, &exe, app_id)?;
                }
                let all_args = [entry.args.clone(), args].concat();
                let result = launch::run(&rt, gfx.as_ref(), &exe, &prefix, hud, log, &all_args, &entry.env);
                if entry.steam_app_id.is_some() {
                    // Saves are uploaded even after an error exit: Wine games often exit oddly.
                    // Waits for every process in the prefix, so the game has finished writing them.
                    let synced = launch::wine_server_wait(&rt, &prefix)
                        .and_then(|()| steam_cloud::push_after_run(&game, entry, &prefix));
                    if let Err(e) = synced {
                        eprintln!("Warning: Steam Cloud upload failed ({e:#}); the saves are still on this Mac.");
                    }
                }
                result
            } else {
                // A bare exe path: prefix named after the game's folder.
                let exe = PathBuf::from(&game);
                let folder = exe
                    .canonicalize()
                    .with_context(|| format!("'{game}' is not an installed game or an exe path"))?
                    .parent()
                    .and_then(|d| d.file_name())
                    .context("bad exe path")?
                    .to_string_lossy()
                    .into_owned();
                let rt = runtime::resolve(runtime_id.as_deref(), &exe)?;
                let gfx = graphics_id.as_deref().map(runtime::graphics).transpose()?;
                let prefix = launch::prefix_path(&folder)?;
                launch::run(&rt, gfx.as_ref(), &exe, &prefix, hud, log, &args, &Default::default())
            }
        }
        Command::Runtimes => runtime::list(),
        Command::Steam { command } => match command {
            SteamCommand::Login => steam::login(),
            SteamCommand::Logout => steam::logout(),
            SteamCommand::Status => steam::status(),
            SteamCommand::Games => steam::games(),
            SteamCommand::Install { app_id, runtime_id } => {
                runtime::check_rosetta()?;
                steam::install(app_id, runtime_id.as_deref())
            }
            SteamCommand::Cloud { game, download, upload } => steam_cloud::cloud(&game, download, upload),
        },
        Command::Saves { game, restore, refresh } => {
            let mut library = Library::load()?;
            let entry = library
                .games
                .get_mut(&game)
                .with_context(|| format!("'{game}' is not installed"))?;
            if refresh {
                entry.saves = saves::locate(entry);
                library.save()?;
            }
            let entry = &library.games[&game];
            let prefix = launch::prefix_path(&game)?;
            if !restore {
                return saves::show(&game, entry, &prefix);
            }
            let backup = saves::latest_backup(&game)?.context("no backups to restore")?;
            let stamp = backup.file_name().unwrap_or_default().to_string_lossy();
            if confirm(&format!("Restore saves from {stamp}? This overwrites current saves."), false)? {
                saves::restore(&backup, entry, &prefix)?;
                println!("Restored saves from {stamp}.");
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_answer;

    #[test]
    fn answers() {
        for yes in ["y", "Y", "yes", " YES \n"] {
            assert!(parse_answer(yes, false), "{yes:?}");
        }
        for no in ["n", "No", "no\n"] {
            assert!(!parse_answer(no, true), "{no:?}");
        }
    }

    #[test]
    fn empty_or_unknown_uses_default() {
        for input in ["", "\n", "maybe"] {
            assert!(parse_answer(input, true));
            assert!(!parse_answer(input, false));
        }
    }
}
