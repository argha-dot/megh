# CLAUDE.md

Megh: a Rust CLI to install and run Windows games on Apple Silicon Macs with Wine.
Inspired by GameNative (Android). GPL-3.0-only. The README is the owner's; don't rewrite it unasked.

## Commands
- `cargo run -- <command>`: megh isn't installed on PATH; always run it this way.
- `cargo test`: unit tests, no Wine or network needed.
- `cargo clippy --all-targets -- -D warnings`: what CI runs (`.github/workflows/ci.yml`, macOS arm64).
- Gotcha: `cargo test` and `cargo clippy` don't rebuild `target/debug/megh`.
  - Use `cargo build` / `cargo run` before running the binary directly.
- Code isn't `rustfmt`-formatted; don't run `cargo fmt` (it would reformat everything).

## Layout
- `src/main.rs`: clap CLI, `data_dir()`, `confirm()` prompts.
- `src/runtime.rs`: Wine runtimes from `runtimes.yml`; auto-pick by exe bitness (`exe_arch`, `pick`); install by path or download.
- `src/install.rs`: `install` (GOG offline installers), `add` (games already on disk), `delete`; all installs end in `register`.
- `src/launch.rs`: per-game prefixes and launching; `wine()` builds every Wine command.
- `src/saves.rs`: save paths from the Ludusavi manifest, backup and restore.
- `src/library.rs`: `library.yml` (installed games).
- `src/steam.rs`: Steam login/logout/status/games and installs via steamroom.
  - The only async code: it runs its own tokio runtime (`block_on`); everything else stays sync.
  - Installs: `pick_depots` (Windows, 64-bit preferred, no DLC/redists), `launch_option` (exe + args from the app info), then `install::register`.
  - `megh install steam:<appid>` is the same as `megh steam install <appid>` (`parse_target`).
  - Depot keys are fetched up front; depots not in the license (duplicates for other packages) are skipped.
  - steamroom sends no heartbeats, so `keep_alive` sends one every 9s during downloads, or Steam drops the connection ("Broken pipe").
  - `session(f)`: runs `f` on one logged-in connection; other modules use it for Steam calls.
- `src/steam_cloud.rs`: Steam Cloud saves.
  - `megh run` syncs Steam games: `pull` before launch, `push_after_run` after the game exits.
    - After the run it waits for the prefix's wineserver (the game may still be writing saves), and uploads even after an error exit.
    - Only this Mac changed: uploads without asking. Only Cloud changed: left for the next run's pull.
    - Both changed: one whole-game question; the winner takes every differing file (`sides`).
  - `megh steam cloud <game>` lists Cloud vs this Mac; `--download` / `--upload` are manual, for testing.
  - Upload (`push`): one batch (`BeginAppUploadBatch` → per file `ClientBeginFileUpload`, curl the blocks, `ClientCommitFileUpload` → `CompleteAppUploadBatchBlocking`).
    - Refuses while Cloud has undownloaded changes; checks the game's `maxnumfiles`/`quota`.
    - A file gone here that Cloud still has as last synced is "deleted here": deleted on Cloud in the batch (`ClientDeleteFile`), never downloaded back.
    - A Cloud delete is recorded in the baseline as "", so the file saved again later uploads as new; a Cloud delete since the last sync is left alone.
    - Cloud's copies of replaced or deleted files are saved to `cloud/<slug>/<timestamp>/` first (not under `saves/`: `list_backups` treats every folder there as a backup).
    - Keep-cloud on a conflict downloads Cloud's copy. Machine name sent is "megh", never the Mac's name.
  - A conflict is settled for the whole game (keep cloud / keep local / quit), showing both timestamps. A Cloud error never blocks a launch.
  - Cloud names are `%WinAppDataLocalLow%path/file`; `local_path` maps the token to the prefix user folder. Bare names go to the emulator's `GSE Saves/<appid>/remote/`.
  - Steam accepts the full `%Token%…` name for file requests.
  - The last sync (change number + SHA-1s) tells which side changed; with no sync, differing files are a conflict.
  - Cloud rules come from the app info `ufs` section (Windows roots only); local files matching them but not on Cloud show as "only here".
  - Other platforms' Cloud files (e.g. `%MacAppSupport%`) are "unknown folder" and left alone.
  - Downloads go to `<file>.megh-part`, are checked against Steam's SHA-1, and only replace saves once all succeed. Saves are backed up first.
- `src/steam_emu.rs`: Steam API emulator (gbe_fork); `prepare` runs on every `megh run` of a game with a `steam_app_id`.
  - Swaps each `steam_api(64).dll` in the game folder for the emulator's; Steam's is kept as `<name>.orig`.
  - Writes `steam_settings/` next to it: `steam_interfaces.txt` (regenerated from the original DLL), `steam_appid.txt` and `configs.user.ini` (only if missing, so hand edits stay).
  - Games with no Steam DLL are untouched, and the emulator isn't downloaded.
  - Warns on SteamStub exes (`.bind` PE section); it can't strip them yet.
- steamroom comes from git main, pinned to a commit in `Cargo.toml`.
  - 0.3.0 on crates.io can't take a Steam Guard code and phone approval together (upstream #6).
  - Switch back to crates.io once 0.4.0 is published.
- `runtimes.yml`: built-in runtime, graphics and `steam_emu` lists, compiled in via `include_str!`.
- `tests/fixtures/`: test data (a real `goggame-*.info`).

## Data dir (`~/Library/Application Support/megh/`)
- `library.yml`: games; hand-editable (`args`, `runtime`, `graphics`, `env`, `saves`).
  - `gog_id` / `steam_app_id` say where a game came from; save lookup matches by them, then by name.
- `runtimes.yml`: user additions/overrides to the built-in list, matched by `id`.
- `runtimes/<id>/`: extracted runtimes, or a symlink to an existing folder.
- `graphics/<id>/`: extracted graphics layers (DXVK), same install flow as runtimes.
- `steam_emu/<id>/`: the extracted Steam API emulator, same install flow.
- `games/<slug>/`: games megh installed. Added games live elsewhere and are never deleted.
  - Steam downloads go to `games/.installing-<slug>/` first; rerunning the install resumes there.
  - Steam games keep steamroom's `.DepotDownloader/` (installed manifests), needed for future updates.
- `prefixes/<slug>/`: one Wine prefix per game.
- `saves/<slug>/<timestamp>/`: backups (keep 1), mirrored as `prefix/...` and `game/...`.
- `cloud/<slug>.yml`: last Steam Cloud sync (change number, Cloud file name → SHA-1).
- `cloud/<slug>/<timestamp>/`: Cloud's copies of files an upload replaced (all kept; save files are small).
- `cache/ludusavi-manifest.yaml`: re-downloaded when over 7 days old.
- `steam.yml`: logged-in Steam account name and Steam ID (no secrets).
  - The refresh token is in the macOS Keychain (service `megh-steam`, account = Steam username). Passwords are never stored.

## Wine / macOS facts (each cost real debugging)
- Wine needs an absolute exe path; bare relative names fail with "Environment variable not found".
- Wine won't create a prefix's parent folders.
- Every Wine call must share the same sync env (`WINEMSYNC`/`WINEESYNC`), or the game fails with an esync error.
  - That's why everything goes through `launch::wine()`.
- The prefix's Windows user folder is `crossover` on GPTK, but the Mac username on Wine Crossover.
  - Never hardcode it; use `launch::user_dir()`. Restore remaps it.
- Wine links Documents/Downloads/etc. to the real `~/` folders; megh replaces those links with plain folders.
- Runtimes:
  - GPTK 3.0-3 (Wine 7.7 + D3DMetal): 64-bit only. 32-bit games crash in its old 32on64 mode.
  - Wine Crossover 23.7.1 (Wine 8): 32-bit games. DX goes through WineD3D on OpenGL.
- The Metal HUD (`--hud`) only appears with D3DMetal (`metal_hud: true` in `runtimes.yml`). OpenGL-based games never show it.
- 32-bit Unity DX11 games fail on Wine Crossover ("d3d11: failed to create device"). DXVK fixes it (`graphics:` in `runtimes.yml`):
  - DXVK-macOS has only d3d11/d3d10core (no dxgi, no d3d9).
  - Its non-builtin DLLs go in the prefix (x32 → `syswow64`, x64 → `system32`) with `WINEDLLOVERRIDES=d3d11,d3d10core=n,b`.
  - `WINEDLLPATH` with the builtin archive is ignored by Wine.
  - `MVK_CONFIG_FAST_MATH_ENABLED=0`, or bloom blows out to white.
  - Turning it off is just removing `graphics:`: without the override, Wine loads its builtin DLLs and ignores the copies.
- `Read access denied for device Z:\` warnings are harmless.
- Steam games that ship `steam_api(64).dll` fail without Steam running (e.g. Shogun Showdown: black screen).
  - Unity's `Player.log` shows `SteamAPI_Init() failed`; DRM-free ones (Undertale) just run.
  - The fix is the gbe_fork emulator (`steam_emu.rs`); confirmed on Shogun Showdown.
  - Its saves go to `<winAppData>/GSE Saves/<appid>`; Ludusavi's Steam Cloud (`<storeUserId>`) paths are skipped.

## Conventions
- Tests never touch `$HOME` or the network.
  - Core logic takes paths/data as arguments (`backup_into`, `find_saves`, `merge`, `pick`); thin wrappers add `data_dir()`.
  - Use `tempfile` for filesystem tests.
- Shell out to macOS tools (`curl`, `tar`, `ditto`, `shasum`, `date`) rather than adding crates for them.
- Downloads are checked against the sha256 in `runtimes.yml`.
- serde-saphyr: the Ludusavi manifest needs `options.budget = None`. The default limits reject it.
- `owned_by_megh` guards deletes: only inside `games/`, never with `..`.
