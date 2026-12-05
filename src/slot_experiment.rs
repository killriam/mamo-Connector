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
//!
//! Up to [`MAX_WORKERS`] games run at the same time, each worker on its **own candidate**: a candidate's
//! games stay in order (the server takes game i only after i-1), and every replay can be checked
//! against its candidate's deck name. Forge names replays by the second only, so two games ending in
//! the same second can overwrite each other's file; a replay that isn't the worker's own, or is gone,
//! is played again with the same seed.

use anyhow::{Context, Result, anyhow};
use log::{info, warn};
use serde::Deserialize;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::AsyncReadExt;
use tokio::process::Command as TokioCommand;

use crate::settings::Settings;

/// True while a slot simulation runs (the Activity panel shows its progress and a Cancel button).
pub static RUNNING: AtomicBool = AtomicBool::new(false);
/// Set by the Cancel button; the runner stops the current game and ends.
pub static CANCEL: AtomicBool = AtomicBool::new(false);
/// The running simulation's progress, shown in the Connector's simulation card on every tab.
pub static PROGRESS: Mutex<Option<Progress>> = Mutex::new(None);

/// What the simulation card shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Progress {
    /// Games with a result in MaMo, earlier runs of the same simulation included
    pub games_done: u32,
    pub games_total: u32,
    /// " · about 1 h 20 min left", empty until the first game of this run is in
    pub eta: String,
    /// One line per game being played right now, by candidate index, e.g. "Sol Ring · game 4 of 20"
    pub playing: std::collections::BTreeMap<usize, String>,
}

impl Progress {
    /// "53 of 100 games · about 1 h 20 min left"
    pub fn summary(&self) -> String {
        format!("{} of {} games{}", self.games_done, self.games_total, self.eta)
    }

    pub fn fraction(&self) -> f32 {
        if self.games_total == 0 { 0.0 } else { self.games_done as f32 / self.games_total as f32 }
    }
}

/// What `sim -capabilities` must print; an older Forge would silently ignore -g/-fp/-ss.
pub const REQUIRED_CAPABILITIES: [&str; 3] = ["cards-under-test-window", "first-player", "per-game-seed"];
/// Forge `sim -c`: a game still running after this many seconds ends as a draw. Most 4–5 player AI
/// games end within 3 minutes; a timed-out game has no places, so a longer limit only costs time.
const GAME_TIMEOUT_SECS: u32 = 300;
/// Games played at the same time, at most.
const MAX_WORKERS: usize = 3;
/// A game whose replay was lost or mixed up is played again this many times before the run stops.
const ATTEMPTS_PER_GAME: u32 = 3;

/// How many games to run at once: about one per two logical CPUs, 1 to [`MAX_WORKERS`], never more
/// than the candidates that still have games.
// ponytail: no free-memory check; each game may take up to 4 GB (-Xmx4096m), so 3 workers can reach
// 12 GB. Read the free RAM (e.g. sysinfo) if low-memory PCs start swapping.
pub fn worker_count(logical_cpus: usize, candidates_with_games: usize) -> usize {
    (logical_cpus / 2).clamp(1, MAX_WORKERS).min(candidates_with_games.max(1))
}

/// Whether a replay is this candidate's game: one player's deck is the variant file
/// (`exp_<tag>_c<n> …`), the same rule the server uses to find the deck under test.
pub fn replay_is_variant(replay: &serde_json::Value, variant_prefix: &str) -> bool {
    replay
        .pointer("/meta/players")
        .and_then(|p| p.as_object())
        .is_some_and(|players| {
            players.values().any(|p| {
                p.get("deck_name")
                    .and_then(|d| d.as_str())
                    .is_some_and(|d| d.starts_with(variant_prefix))
            })
        })
}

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

/// This candidate's replay, or why the game has to be played again. Forge names replays by the
/// second, so two parallel games ending in the same second write one file: it then holds the other
/// game, or both mixed into invalid JSON (seen 2026-12-05, which stopped the whole run).
fn variant_replay(text: &str, prefix: &str) -> std::result::Result<serde_json::Value, &'static str> {
    let replay: serde_json::Value =
        serde_json::from_str(text).map_err(|_| "the replay was not valid JSON (two games ended in the same second)")?;
    if replay_is_variant(&replay, prefix) { Ok(replay) } else { Err("the replay file belonged to another game") }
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

fn update_progress(change: impl FnOnce(&mut Progress)) {
    if let Ok(mut p) = PROGRESS.lock() {
        change(p.get_or_insert_with(Progress::default));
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
        anyhow::Error::new(SignedOut)
    } else {
        anyhow!("{} ({})", message, status)
    }
}

/// MaMo refused every token the Connector has: it has to be connected again.
#[derive(Debug)]
pub struct SignedOut;

impl std::fmt::Display for SignedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the Connector is no longer signed in to MaMo. Click \"Re-connect MaMo Connector\" in the MaMo menu: the simulation then continues by itself."
        )
    }
}

impl std::error::Error for SignedOut {}

/// The run (experiment id, deck id) that stopped because the Connector was signed out; it
/// continues as soon as a new Connector token arrives.
pub static PAUSED_SIGNED_OUT: Mutex<Option<(String, String)>> = Mutex::new(None);
/// Set by `reconnected`: the UI starts this run again on its next frame.
static RESUME_NOW: Mutex<Option<(String, String)>> = Mutex::new(None);

/// Called when a Connector token was saved: hands a run paused for sign-in to the UI to resume.
pub fn reconnected() {
    let paused = PAUSED_SIGNED_OUT.lock().ok().and_then(|mut p| p.take());
    if let (Some(run), Ok(mut now)) = (paused, RESUME_NOW.lock()) {
        *now = Some(run);
    }
}

/// The deeplink of a run to resume after a reconnect, once.
pub fn take_resume_deeplink() -> Option<String> {
    let (experiment_id, deck_id) = RESUME_NOW.lock().ok()?.take()?;
    Some(resume_deeplink(&experiment_id, &deck_id))
}

pub fn resume_deeplink(experiment_id: &str, deck_id: &str) -> String {
    format!("mamoConnector://simulate-experiment/{}?deckId={}", experiment_id, deck_id)
}

/// Runs the whole experiment; returns the closing message. A run stopped because the Connector is
/// signed out is remembered, so connecting again continues it (`reconnected`).
pub async fn run(experiment_id: &str, deck_id: &str, log: &dyn Fn(&str)) -> Result<String> {
    let outcome = run_experiment(experiment_id, deck_id, log).await;
    if let Err(e) = &outcome {
        if e.is::<SignedOut>() {
            if let Ok(mut paused) = PAUSED_SIGNED_OUT.lock() {
                *paused = Some((experiment_id.to_string(), deck_id.to_string()));
            }
        }
    } else if let Ok(mut paused) = PAUSED_SIGNED_OUT.lock() {
        *paused = None;
    }
    outcome
}

async fn run_experiment(experiment_id: &str, deck_id: &str, log: &dyn Fn(&str)) -> Result<String> {
    if RUNNING.swap(true, Ordering::Relaxed) {
        return Err(anyhow!("A slot simulation is already running. Cancel it first."));
    }
    CANCEL.store(false, Ordering::Relaxed);
    let tag: String = experiment_id.chars().take(8).collect();
    let guard = RunGuard { dir: std::env::temp_dir().join(format!("mamo-exp-{}", file_safe(&tag))) };

    let settings = Settings::load()?;
    let base = format!(
        "{}/api/deck/{}/simulation/experiment/{}",
        settings.gamelog_config.api_url, deck_id, experiment_id
    );
    let client = reqwest::Client::new();

    log("Loading the slot simulation from MaMo…");
    // The Connector token first, then a website login that hasn't expired; the one MaMo accepts
    // for the manifest is used for the whole run
    let mut accepted = None;
    for candidate in settings.connector_tokens() {
        let response = client.get(format!("{}/manifest", base)).bearer_auth(&candidate).send().await
            .context("Could not reach MaMo")?;
        if response.status().as_u16() == 401 {
            continue;
        }
        if !response.status().is_success() {
            return Err(backend_error(response).await);
        }
        accepted = Some((candidate, response));
        break;
    }
    let Some((token, response)) = accepted else {
        return Err(anyhow::Error::new(SignedOut));
    };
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
    let games_left: u32 = manifest.variants.iter().map(|v| total.saturating_sub(v.games_done)).sum();
    // The variant decks are written up front: workers only read the folder from here on
    let decks: Vec<String> = manifest
        .variants
        .iter()
        .map(|v| write(&v.file_name, &v.content))
        .collect::<Result<_>>()?;
    let pending: Vec<usize> = (0..cards).filter(|&i| manifest.variants[i].games_done < total).collect();
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let workers = worker_count(cpus, pending.len());
    let seats: Vec<String> = manifest.opponents.iter().map(|o| format!("seat {}", o.seat)).collect();
    log(&format!(
        "Slot simulation: {} cards × {} games against the decks of {} ({} games to play, {} at a time).",
        cards,
        total,
        seats.join(", "),
        games_left,
        workers
    ));
    let games_all = total * cards as u32;
    update_progress(|p| {
        p.games_total = games_all;
        p.games_done = games_all - games_left;
    });

    let run = Run {
        manifest: &manifest,
        decks: &decks,
        opponents: &opponents,
        deck_dir: &guard.dir,
        gamelog_dir: &gamelog_dir,
        java: &java,
        jar: &jar,
        client: &client,
        token: &token,
        base: &base,
        tag: &tag,
        log,
        next: AtomicUsize::new(0),
        pending,
        played: AtomicU32::new(0),
        games_left: AtomicU32::new(games_left),
        started: Instant::now(),
        stop: AtomicBool::new(false),
    };
    // Workers share this task (no spawn): they mostly wait on Forge processes and uploads
    let results = futures_util::future::join_all((0..workers).map(|_| run.worker())).await;
    let played = run.played.load(Ordering::Relaxed);
    drop(guard);
    if let Some(err) = results.into_iter().find_map(|r| r.err()) {
        return Err(err);
    }
    if CANCEL.load(Ordering::Relaxed) {
        return Ok(format!("Slot simulation cancelled after {} games; it can be resumed from MaMo.", played));
    }
    Ok(format!("Slot simulation finished: {} games played. The results are in MaMo.", played))
}

/// One game's end, as a worker sees it.
enum GameEnd {
    Uploaded,
    /// The replay was lost or is another game's: play the same seed again
    Retry(String),
    Cancelled,
}

/// What the workers of one run share.
struct Run<'a> {
    manifest: &'a Manifest,
    decks: &'a [String],
    opponents: &'a [String],
    deck_dir: &'a Path,
    gamelog_dir: &'a Path,
    java: &'a OsString,
    jar: &'a Path,
    client: &'a reqwest::Client,
    token: &'a str,
    base: &'a str,
    tag: &'a str,
    log: &'a dyn Fn(&str),
    /// Index into `pending` of the next candidate a free worker takes
    next: AtomicUsize,
    /// The candidates that still have games, in order
    pending: Vec<usize>,
    played: AtomicU32,
    games_left: AtomicU32,
    started: Instant,
    /// Set when a worker fails, so the others stop after their current game
    stop: AtomicBool,
}

impl Run<'_> {
    fn halted(&self) -> bool {
        CANCEL.load(Ordering::Relaxed) || self.stop.load(Ordering::Relaxed)
    }

    /// Takes candidates one after another until none is left; plays each one's games in order.
    async fn worker(&self) -> Result<()> {
        let outcome = self.work().await;
        if outcome.is_err() {
            self.stop.store(true, Ordering::Relaxed);
        }
        outcome
    }

    async fn work(&self) -> Result<()> {
        loop {
            let Some(&ci) = self.pending.get(self.next.fetch_add(1, Ordering::Relaxed)) else {
                return Ok(());
            };
            let variant = &self.manifest.variants[ci];
            let total = self.manifest.games_per_candidate;
            for game in variant.games_done..total {
                let mut attempt = 1;
                loop {
                    if self.halted() {
                        return Ok(());
                    }
                    match self.play(ci, game).await? {
                        GameEnd::Uploaded => break,
                        GameEnd::Cancelled => return Ok(()),
                        GameEnd::Retry(reason) if attempt < ATTEMPTS_PER_GAME => {
                            warn!("[slot-experiment] {} game {}: {}; playing it again", variant.candidate_name, game + 1, reason);
                            attempt += 1;
                        }
                        GameEnd::Retry(reason) => {
                            return Err(anyhow!("{} in game {} of {}", reason, game + 1, variant.candidate_name));
                        }
                    }
                }
            }
        }
    }

    /// Plays game `game` of candidate `ci` and keeps it listed in the simulation card meanwhile.
    async fn play(&self, ci: usize, game: u32) -> Result<GameEnd> {
        let variant = &self.manifest.variants[ci];
        update_progress(|p| {
            p.playing
                .insert(ci, format!("{} · game {} of {}", variant.candidate_name, game + 1, self.manifest.games_per_candidate));
        });
        let end = self.play_game(ci, game).await;
        update_progress(|p| {
            p.playing.remove(&ci);
        });
        end
    }

    /// Plays game `game` of candidate `ci` with seed `seedBase + game` and uploads it.
    async fn play_game(&self, ci: usize, game: u32) -> Result<GameEnd> {
        let variant = &self.manifest.variants[ci];
        let played = self.played.load(Ordering::Relaxed);
        let line = format!(
            "Card {} of {} ({}) · game {} of {}{}",
            ci + 1,
            self.manifest.variants.len(),
            variant.candidate_name,
            game + 1,
            self.manifest.games_per_candidate,
            eta_text(self.started.elapsed(), played, self.games_left.load(Ordering::Relaxed))
        );
        (self.log)(&line);

        let seed = self.manifest.seed_base + i64::from(game);
        let since = SystemTime::now();
        let mut cmd = TokioCommand::new(self.java);
        cmd.arg("-Xmx4096m")
            .arg("-Dfile.encoding=UTF-8")
            .arg("-jar")
            .arg(self.jar)
            .args(sim_args(self.deck_dir, &self.decks[ci], self.opponents, self.manifest.draw_window, self.manifest.first_player, seed))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Some(dir) = self.jar.parent() {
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
                    if self.halted() {
                        let _ = child.kill().await;
                        return Ok(GameEnd::Cancelled);
                    }
                }
            }
        }
        let stdout = reader.await.unwrap_or_default();
        let Some(replay_path) = replay_path_from_stdout(&stdout)
            .filter(|p| p.exists())
            .or_else(|| newest_replay_since(self.gamelog_dir, since))
        else {
            return Ok(GameEnd::Retry("Forge wrote no replay".to_string()));
        };

        let text = std::fs::read_to_string(&replay_path);
        // Synthetic games never stay in the gamelogs folder, uploaded or not: the game log
        // watcher would otherwise send them to the user's real game history. A game that fails
        // to upload is not counted, so a resumed run plays the same index (and seed) again.
        remove_game_files(&replay_path);
        let Ok(text) = text else {
            return Ok(GameEnd::Retry("the replay disappeared before it was read".to_string()));
        };
        let mut replay = match variant_replay(&text, &format!("exp_{}_c{}", self.tag, ci + 1)) {
            Ok(replay) => replay,
            Err(reason) => return Ok(GameEnd::Retry(reason.to_string())),
        };
        strip_views(&mut replay);
        let body = serde_json::json!({
            "candidateOracleId": variant.candidate_oracle_id,
            "gameIndex": game,
            "parsedReplay": replay,
        });
        let response = self
            .client
            .post(format!("{}/game", self.base))
            .bearer_auth(self.token)
            .json(&body)
            .send()
            .await
            .context("Could not upload the game to MaMo")?;
        if !response.status().is_success() {
            return Err(backend_error(response).await);
        }
        let played = self.played.fetch_add(1, Ordering::Relaxed) + 1;
        let left = self
            .games_left
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| Some(n.saturating_sub(1)))
            .unwrap_or(0)
            .saturating_sub(1);
        let eta = eta_text(self.started.elapsed(), played, left);
        update_progress(|p| {
            p.games_done = (p.games_done + 1).min(p.games_total);
            p.eta = eta;
        });
        info!("[slot-experiment] {} game {} uploaded", variant.candidate_name, game + 1);
        Ok(GameEnd::Uploaded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replay_mixed_from_two_games_is_played_again_not_fatal() {
        let own = r#"{"meta":{"players":{"P1":{"deck_name":"exp_ab_c1 Krang"}}}}"#;
        assert!(variant_replay(own, "exp_ab_c1").is_ok());
        assert_eq!(variant_replay(own, "exp_ab_c2").err(), Some("the replay file belonged to another game"));
        // What two same-second writers left behind: one document plus the tail of the longer one
        let mixed = format!("{}{}", own, r#"ayed": 0, "land_count": 4}}}}"#);
        assert!(variant_replay(&mixed, "exp_ab_c1").unwrap_err().contains("not valid JSON"));
    }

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
            ["sim", "-D", "tmp", "-d", "v 1.dck", "o1.dck", "o2.dck", "-n", "1", "-f", "commander", "-c", "300", "-g", "18", "-fp", "3", "-ss", "1007"]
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
    fn workers_follow_cpus_and_remaining_candidates() {
        assert_eq!(worker_count(8, 5), 3);
        assert_eq!(worker_count(4, 5), 2);
        assert_eq!(worker_count(1, 5), 1);
        assert_eq!(worker_count(16, 2), 2);
        assert_eq!(worker_count(8, 0), 1);
    }

    #[test]
    fn a_run_paused_for_sign_in_resumes_once_after_a_reconnect() {
        *PAUSED_SIGNED_OUT.lock().unwrap() = Some(("exp-1".into(), "deck-1".into()));
        assert_eq!(take_resume_deeplink(), None, "nothing resumes before a reconnect");
        reconnected();
        assert_eq!(take_resume_deeplink().as_deref(), Some("mamoConnector://simulate-experiment/exp-1?deckId=deck-1"));
        assert_eq!(take_resume_deeplink(), None);
        assert!(PAUSED_SIGNED_OUT.lock().unwrap().is_none());
        assert!(anyhow::Error::new(SignedOut).is::<SignedOut>());
    }

    #[test]
    fn progress_summary_and_fraction() {
        let p = Progress { games_done: 53, games_total: 100, eta: " · about 1 h 20 min left".to_string(), ..Default::default() };
        assert_eq!(p.summary(), "53 of 100 games · about 1 h 20 min left");
        assert!((p.fraction() - 0.53).abs() < 1e-6);
        assert_eq!(Progress::default().fraction(), 0.0);
    }

    #[test]
    fn a_replay_belongs_to_the_candidate_whose_deck_played() {
        let replay = serde_json::json!({ "meta": { "players": {
            "P1": { "deck_name": "exp_9103837d_c2 Type-03 Borg Vessel" },
            "P2": { "deck_name": "exp_9103837d_s2 World Shaper" }
        } } });
        assert!(replay_is_variant(&replay, "exp_9103837d_c2"));
        assert!(!replay_is_variant(&replay, "exp_9103837d_c1"));
        assert!(!replay_is_variant(&serde_json::json!({ "meta": {} }), "exp_9103837d_c2"));
    }

    #[test]
    fn eta_from_the_average_game() {
        assert_eq!(eta_text(Duration::from_secs(600), 0, 10), "");
        assert_eq!(eta_text(Duration::from_secs(240), 2, 40), " · about 1 h 20 min left");
        assert_eq!(eta_text(Duration::from_secs(10), 1, 1), " · about 1 min left");
    }
}
