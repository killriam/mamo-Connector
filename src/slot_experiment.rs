//! Legacy slot experiment runner: `mamoConnector://simulate-experiment/<experimentId>?deckId=<deckId>`
//! (new-backend `specs/simulation-experiment-pipeline.spec.md` § "Legacy slot experiment").
//!
//! Fetches the experiment's manifest (one Forge deck per candidate, the opponents as played, the run
//! settings), then plays every game headlessly with Forge `sim`, one process per game:
//! `sim -d <variant> <opponents…> -n 1 -f commander -g <window> -fp <first> -ss <seedBase + i>`.
//! One process per game keeps game i on seed `seedBase + i` for every candidate (comparable runs),
//! maps each replay file to its game, and lets Cancel stop a single game. Each replay is uploaded
//! without `views_l2` (full replays are 6–12 MB, over the backend's body limit) and then deleted.
//! The run resumes where the server says it stopped (`gamesDone` per candidate).

use anyhow::{Context, Result, anyhow};
use log::{info, warn};
use serde::Deserialize;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::AsyncReadExt;
use tokio::process::Command as TokioCommand;

use crate::settings::Settings;

/// True while a slot simulation runs (the Activity panel shows its progress and a Cancel button).
pub static RUNNING: AtomicBool = AtomicBool::new(false);
/// Set by the Cancel button; the runner stops the current game and ends.
pub static CANCEL: AtomicBool = AtomicBool::new(false);
/// The current progress line, e.g. "Card 2 of 5 (Sol Ring) · game 37 of 100 · about 1 h 20 min left".
pub static PROGRESS: Mutex<Option<String>> = Mutex::new(None);

/// What `sim -capabilities` must print; an older Forge would silently ignore -g/-fp/-ss.
pub const REQUIRED_CAPABILITIES: [&str; 3] = ["cards-under-test-window", "first-player", "per-game-seed"];
/// Forge `sim -c`: a game still running after this many seconds ends as a draw.
const GAME_TIMEOUT_SECS: u32 = 600;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub experiment_id: String,
    pub games_per_candidate: u32,
    pub draw_window: u32,
    pub first_player: u32,
    pub seed_base: i64,
    pub variants: Vec<Variant>,
    pub opponents: Vec<Opponent>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Variant {
    pub candidate_oracle_id: String,
    pub candidate_name: String,
    pub file_name: String,
    pub content: String,
    #[serde(default)]
    pub games_done: u32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Opponent {
    pub seat: u32,
    pub file_name: String,
    pub content: String,
}

/// Whether `sim -capabilities` output lists everything this runner needs.
pub fn has_capabilities(stdout: &str) -> bool {
    let Some(line) = stdout.lines().find_map(|l| l.trim().strip_prefix("SIM_CAPABILITIES:")) else {
        return false;
    };
    let listed: Vec<&str> = line.split_whitespace().collect();
    REQUIRED_CAPABILITIES.iter().all(|c| listed.contains(c))
}

/// The `sim` arguments of one game (after `-jar <forge.jar>`). Forge resolves a `-d` value ending in
/// `.dck` inside the `-D` folder (default: its commander deck folder), never as a free path, so the
/// decks are passed as file names next to `-D <deck_dir>`.
pub fn sim_args(deck_dir: &Path, variant: &str, opponents: &[String], draw_window: u32, first_player: u32, seed: i64) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["sim".into(), "-D".into(), deck_dir.as_os_str().to_owned(), "-d".into(), variant.into()];
    args.extend(opponents.iter().map(OsString::from));
    for (flag, value) in [
        ("-n", "1".to_string()),
        ("-f", "commander".to_string()),
        ("-c", GAME_TIMEOUT_SECS.to_string()),
        ("-g", draw_window.to_string()),
        ("-fp", first_player.to_string()),
        ("-ss", seed.to_string()),
    ] {
        args.push(flag.into());
        args.push(value.into());
    }
    args
}

/// The replay file Forge reports ("JSON replay saved: <path>").
pub fn replay_path_from_stdout(stdout: &str) -> Option<PathBuf> {
    stdout
        .lines()
        .find_map(|l| l.split("JSON replay saved: ").nth(1))
        .map(|p| PathBuf::from(p.trim()))
}

/// The newest `sim_*.json` in `dir` written at or after `since` (when stdout did not name it).
fn newest_replay_since(dir: &Path, since: SystemTime) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            name.starts_with("sim_") && name.ends_with(".json")
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .filter(|(modified, _)| *modified >= since)
        .max_by_key(|(modified, _)| *modified)
        .map(|(_, path)| path)
}

/// The text log Forge writes next to a replay: `sim_<Type>_<ts>.json` -> `gamelog_<Type>_<ts>.txt`.
pub fn text_log_for(replay: &Path) -> Option<PathBuf> {
    let name = replay.file_name()?.to_string_lossy();
    let stem = name.strip_prefix("sim_")?.strip_suffix(".json")?;
    Some(replay.with_file_name(format!("gamelog_{}.txt", stem)))
}

fn remove_game_files(replay: &Path) {
    for path in std::iter::once(replay.to_path_buf()).chain(text_log_for(replay)) {
        if path.exists() {
            if let Err(e) = std::fs::remove_file(&path) {
                warn!("Could not delete {}: {}", path.display(), e);
            }
        }
    }
}

/// Drops the screen-state views: the upload must stay small, and the metrics never read them.
pub fn strip_views(replay: &mut serde_json::Value) {
    if let Some(map) = replay.as_object_mut() {
        map.remove("views_l2");
    }
}

/// "about 1 h 20 min left" from the average game so far; empty before the first game.
pub fn eta_text(elapsed: Duration, games_played: u32, games_left: u32) -> String {
    if games_played == 0 {
        return String::new();
    }
    let secs = elapsed.as_secs_f64() / f64::from(games_played) * f64::from(games_left);
    let minutes = (secs / 60.0).round() as u64;
    if minutes >= 60 {
        format!(" · about {} h {} min left", minutes / 60, minutes % 60)
    } else {
        format!(" · about {} min left", minutes.max(1))
    }
}

/// Forge file name characters only (the server already sanitizes; this guards the local path).
fn file_safe(name: &str) -> String {
    name.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '-')).collect()
}

/// Clears the running state and the temporary decks however the run ends.
struct RunGuard {
    dir: PathBuf,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
        if let Ok(mut p) = PROGRESS.lock() {
            *p = None;
        }
        CANCEL.store(false, Ordering::Relaxed);
        RUNNING.store(false, Ordering::Relaxed);
    }
}

fn set_progress(text: &str) {
    if let Ok(mut p) = PROGRESS.lock() {
        *p = Some(text.to_string());
    }
}

fn hidden_window(cmd: &mut TokioCommand) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

async fn backend_error(response: reqwest::Response) -> anyhow::Error {
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    let message = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
        .unwrap_or(text);
    if status.as_u16() == 401 {
        anyhow!("Authentication failed. Please re-authenticate the Connector from MaMo.")
    } else {
        anyhow!("{} ({})", message, status)
    }
}

/// Runs the whole experiment; returns the closing message.
pub async fn run(experiment_id: &str, deck_id: &str, log: &dyn Fn(&str)) -> Result<String> {
    if RUNNING.swap(true, Ordering::Relaxed) {
        return Err(anyhow!("A slot simulation is already running. Cancel it first."));
    }
    CANCEL.store(false, Ordering::Relaxed);
    let tag: String = experiment_id.chars().take(8).collect();
    let guard = RunGuard { dir: std::env::temp_dir().join(format!("mamo-exp-{}", file_safe(&tag))) };

    let settings = Settings::load()?;
    let token = settings
        .auth_token
        .clone()
        .or(settings.gamelog_config.auth_token.clone())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| anyhow!("Not authenticated. Connect the Connector to MaMo first."))?;
    let base = format!(
        "{}/api/deck/{}/simulation/experiment/{}",
        settings.gamelog_config.api_url, deck_id, experiment_id
    );
    let client = reqwest::Client::new();

    log("Loading the slot simulation from MaMo…");
    let response = client.get(format!("{}/manifest", base)).bearer_auth(&token).send().await
        .context("Could not reach MaMo")?;
    if !response.status().is_success() {
        return Err(backend_error(response).await);
    }
    let manifest: Manifest = response.json().await.context("The simulation manifest could not be read")?;
    if manifest.experiment_id != experiment_id {
        return Err(anyhow!("MaMo answered with another experiment ({})", manifest.experiment_id));
    }

    let jar = crate::simulation::resolve_forge_jar_path()?;
    let java = crate::forge::resolve_java_command();
    let mut probe = TokioCommand::new(&java);
    probe.arg("-jar").arg(&jar).arg("sim").arg("-capabilities").stdin(Stdio::null());
    if let Some(dir) = jar.parent() {
        probe.current_dir(dir);
    }
    hidden_window(&mut probe);
    let probed = probe.output().await.context("Could not start Forge")?;
    if !has_capabilities(&String::from_utf8_lossy(&probed.stdout)) {
        return Err(anyhow!(
            "This Forge build cannot run slot simulations (it lacks sim -g/-fp/-ss). Update Forge in the Setup tab."
        ));
    }

    std::fs::create_dir_all(&guard.dir).context("Could not create the temporary deck folder")?;
    // Returns the file name (what `sim -d` takes, inside `-D guard.dir`)
    let write = |file_name: &str, content: &str| -> Result<String> {
        let name = format!("{}.dck", file_safe(file_name));
        let path = guard.dir.join(&name);
        std::fs::write(&path, content).with_context(|| format!("Could not write {}", path.display()))?;
        Ok(name)
    };
    let opponents: Vec<String> = manifest
        .opponents
        .iter()
        .map(|o| write(&o.file_name, &o.content))
        .collect::<Result<_>>()?;
    let gamelog_dir = PathBuf::from(crate::gamelog::get_default_forge_log_directory());

    let cards = manifest.variants.len();
    let total = manifest.games_per_candidate;
    let mut games_left: u32 = manifest.variants.iter().map(|v| total.saturating_sub(v.games_done)).sum();
    let started = Instant::now();
    let mut played: u32 = 0;
    let seats: Vec<String> = manifest.opponents.iter().map(|o| format!("seat {}", o.seat)).collect();
    log(&format!(
        "Slot simulation: {} cards × {} games against the decks of {} ({} games to play).",
        cards,
        total,
        seats.join(", "),
        games_left
    ));

    for (ci, variant) in manifest.variants.iter().enumerate() {
        let deck = write(&variant.file_name, &variant.content)?;
        for game in variant.games_done..total {
            if CANCEL.load(Ordering::Relaxed) {
                return Ok(format!("Slot simulation cancelled after {} games; it can be resumed from MaMo.", played));
            }
            let line = format!(
                "Card {} of {} ({}) · game {} of {}{}",
                ci + 1,
                cards,
                variant.candidate_name,
                game + 1,
                total,
                eta_text(started.elapsed(), played, games_left)
            );
            set_progress(&line);
            log(&line);

            let seed = manifest.seed_base + i64::from(game);
            let since = SystemTime::now();
            let mut cmd = TokioCommand::new(&java);
            cmd.arg("-Xmx4096m")
                .arg("-Dfile.encoding=UTF-8")
                .arg("-jar")
                .arg(&jar)
                .args(sim_args(&guard.dir, &deck, &opponents, manifest.draw_window, manifest.first_player, seed))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            if let Some(dir) = jar.parent() {
                cmd.current_dir(dir);
            }
            hidden_window(&mut cmd);
            let mut child = cmd.spawn().context("Could not start a Forge game")?;
            let mut stdout_pipe = child.stdout.take().ok_or_else(|| anyhow!("Forge output is not readable"))?;
            let reader = tokio::spawn(async move {
                let mut out = String::new();
                let _ = stdout_pipe.read_to_string(&mut out).await;
                out
            });
            loop {
                tokio::select! {
                    status = child.wait() => {
                        let status = status.context("Forge game process failed")?;
                        if !status.success() {
                            return Err(anyhow!("Forge stopped with status {:?} in game {} of {}", status.code(), game + 1, variant.candidate_name));
                        }
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {
                        if CANCEL.load(Ordering::Relaxed) {
                            let _ = child.kill().await;
                            return Ok(format!("Slot simulation cancelled after {} games; it can be resumed from MaMo.", played));
                        }
                    }
                }
            }
            let stdout = reader.await.unwrap_or_default();
            let replay_path = replay_path_from_stdout(&stdout)
                .filter(|p| p.exists())
                .or_else(|| newest_replay_since(&gamelog_dir, since))
                .ok_or_else(|| anyhow!("Forge wrote no replay for game {} of {}", game + 1, variant.candidate_name))?;

            let text = std::fs::read_to_string(&replay_path)
                .with_context(|| format!("Could not read {}", replay_path.display()));
            // Synthetic games never stay in the gamelogs folder, uploaded or not: the game log
            // watcher would otherwise send them to the user's real game history. A game that fails
            // to upload is not counted, so a resumed run plays the same index (and seed) again.
            remove_game_files(&replay_path);
            let mut replay: serde_json::Value = serde_json::from_str(&text?).context("The replay is not valid JSON")?;
            strip_views(&mut replay);
            let body = serde_json::json!({
                "candidateOracleId": variant.candidate_oracle_id,
                "gameIndex": game,
                "parsedReplay": replay,
            });
            let response = client.post(format!("{}/game", base)).bearer_auth(&token).json(&body).send().await
                .context("Could not upload the game to MaMo")?;
            if !response.status().is_success() {
                return Err(backend_error(response).await);
            }
            played += 1;
            games_left = games_left.saturating_sub(1);
            info!("[slot-experiment] {} game {} uploaded", variant.candidate_name, game + 1);
        }
    }
    drop(guard);
    Ok(format!("Slot simulation finished: {} games played. The results are in MaMo.", played))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_need_all_three_options() {
        assert!(has_capabilities("Simulation mode\nSIM_CAPABILITIES: cards-under-test-window first-player per-game-seed\n"));
        assert!(has_capabilities("SIM_CAPABILITIES: per-game-seed first-player cards-under-test-window extra"));
        assert!(!has_capabilities("SIM_CAPABILITIES: cards-under-test-window first-player"));
        assert!(!has_capabilities("Syntax: forge.exe sim -d <deck1[.dck]>"));
    }

    #[test]
    fn sim_args_keep_the_comparable_settings() {
        let args = sim_args(Path::new("tmp"), "v 1.dck", &["o1.dck".to_string(), "o2.dck".to_string()], 18, 3, 1007);
        let text: Vec<String> = args.iter().map(|a| a.to_string_lossy().to_string()).collect();
        assert_eq!(
            text,
            ["sim", "-D", "tmp", "-d", "v 1.dck", "o1.dck", "o2.dck", "-n", "1", "-f", "commander", "-c", "600", "-g", "18", "-fp", "3", "-ss", "1007"]
        );
    }

    #[test]
    fn replay_path_and_views() {
        let out = "x\n12:00 INFO GameLogSaver - JSON replay saved: C:\\Forge\\gamelogs\\sim_Commander_1.json\n";
        assert_eq!(replay_path_from_stdout(out), Some(PathBuf::from("C:\\Forge\\gamelogs\\sim_Commander_1.json")));
        assert_eq!(replay_path_from_stdout("nothing"), None);
        assert_eq!(
            text_log_for(Path::new("g/sim_Commander_2026-11-29_04-39-59.json")),
            Some(PathBuf::from("g/gamelog_Commander_2026-11-29_04-39-59.txt"))
        );
        assert_eq!(text_log_for(Path::new("g/replay_Commander_x.json")), None);
        let mut v = serde_json::json!({ "meta": {}, "views_l2": [1, 2] });
        strip_views(&mut v);
        assert_eq!(v, serde_json::json!({ "meta": {} }));
    }

    #[test]
    fn eta_from_the_average_game() {
        assert_eq!(eta_text(Duration::from_secs(600), 0, 10), "");
        assert_eq!(eta_text(Duration::from_secs(240), 2, 40), " · about 1 h 20 min left");
        assert_eq!(eta_text(Duration::from_secs(10), 1, 1), " · about 1 min left");
    }
}
