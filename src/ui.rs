use anyhow::Result;
use chrono::Local;
use eframe::{NativeOptions, egui};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::commands::CommandResult;
use crate::deck::{create_deck_from_moxfield, DeckStatus, create_deck_from_archidekt, create_deck_from_deckstats, create_deck_from_mamo, parse_archidekt_url, parse_deckstats_url, parse_mamo_url, parse_mamo_user_url, sync_moxfield_deck, sync_moxfield_user_decks, sync_archidekt_deck, sync_deckstats_deck, sync_mamo_deck, DeckSyncResult, SyncStatus, get_deck_directory_display};
use crate::user_decks::{DeckOrigin, RemoteDeck, UserDeckSource};
use rfd::FileDialog;
use crate::deeplink::Deeplink;
use crate::forge::{get_default_forge_path, resolve_latest_forge_jar, validate_forge_path, launch_forge_from_settings, launch_forge_from_settings_with_named_seats, list_forge_decks, ForgeLaunchResult};
use crate::gamelog::{GameLogConfig, GameLogProcessResult, GameLogStats, ScanSummary, get_default_forge_log_directory, validate_directory, scan_directory, load_processed_files, save_processed_files, DeckMappings, fetch_my_decks, suggest_deck_matches, load_cached_decks, save_cached_decks, process_new_logs_with_filter, GameLogFilterOptions, FilePreviewInfo};
use crate::registration::{RegistrationOutcome, RegistrationStatus};
use crate::settings::{Settings, SavedLink, SavedLinkType};

/// Shared plain-text semantic colors, so "error red"/"success green"/etc. stop being spelled
/// with a different exact RGB triple depending on which part of the file wrote it. These are
/// for standalone text/icons outside a colored container; `render_status_pill`'s own bg/fg/dot
/// triples stay as they are — that's a deliberately self-contained two-tone component, not an
/// ad-hoc duplicate of these.
mod colors {
    use eframe::egui::Color32;

    pub const ERROR: Color32 = Color32::from_rgb(176, 0, 32);
    pub const SUCCESS: Color32 = Color32::from_rgb(0, 128, 0);
    pub const WARNING: Color32 = Color32::from_rgb(133, 100, 4);
    /// Muted blue for text/icons — informational, not actionable. Not the same role as
    /// `PRIMARY_ACTION` (a bright, punchy blue meant for white text on a filled button).
    pub const INFO: Color32 = Color32::from_rgb(0, 90, 158);
    /// Bright accent blue for a primary/default button's fill.
    pub const PRIMARY_ACTION: Color32 = Color32::from_rgb(0, 120, 215);
    /// Darker-than-default-gray neutral text, for de-emphasized but still legible labels.
    pub const NEUTRAL: Color32 = Color32::from_rgb(100, 100, 100);
}

/// Named font-size roles for `egui::TextStyle` — see the doc comment where these are applied
/// (in `launch`, alongside `eframe::run_native`) for why the values themselves are unchanged
/// from what this file already used, apart from the new `SUBHEADING` role.
mod type_scale {
    pub const CAPTION: f32 = 14.0;
    pub const BODY: f32 = 18.0;
    pub const MONOSPACE: f32 = 16.0;
    /// New: a step between `BODY` and `HEADING` for section titles that don't warrant a full
    /// heading. Not wired into `egui::TextStyle` (egui only has one Heading style) — used
    /// directly via `egui::RichText::size(type_scale::SUBHEADING)` where a group/section title
    /// wants to read as more than bold body text without competing with an actual `ui.heading()`.
    pub const SUBHEADING: f32 = 22.0;
    pub const HEADING: f32 = 28.0;
}

/// Named `ui.add_space(...)` gaps, so the distinct values in use across this file are
/// discoverable and tunable from one place instead of scattered bare literals. These intentionally
/// preserve every existing value rather than collapsing them onto a tighter scale: the Get Decks
/// and Setup tabs couldn't be visually verified in the environment this was written in — see the
/// critique write-up — so changing actual pixel values here would be an unverified layout change,
/// not a same-output rename. Collapsing SPACE_3→SPACE_4 (the closest remaining near-duplicate
/// pair; the Setup/Settings tab merge already retired the other, SPACE_15→SPACE_16) is a
/// reasonable next step once someone can eyeball both tabs after the change.
mod spacing {
    pub const SPACE_2: f32 = 2.0;
    pub const SPACE_3: f32 = 3.0;
    pub const SPACE_4: f32 = 4.0;
    pub const SPACE_5: f32 = 5.0;
    pub const SPACE_6: f32 = 6.0;
    pub const SPACE_8: f32 = 8.0;
    pub const SPACE_10: f32 = 10.0;
    pub const SPACE_12: f32 = 12.0;
    pub const SPACE_14: f32 = 14.0;
    pub const SPACE_16: f32 = 16.0;
    pub const SPACE_20: f32 = 20.0;
    pub const SPACE_24: f32 = 24.0;
}

#[derive(Clone, PartialEq, Eq)]
enum Tab {
    Play,
    Decks,
    Setup,
}

/// Detected URL type for auto-detection
#[derive(Clone, PartialEq, Eq, Debug)]
enum UrlType {
    MoxfieldDeck(String),         // Deck ID
    MoxfieldUser(String),         // Username
    ArchidektDeck(String),        // Deck ID
    DeckstatsDeck(String, String), // Owner ID, Deck ID
    MamoDeck(String),             // MaMo Deck UUID
    MamoUser(String),             // MaMo Username
    Unknown,
    Empty,
}

#[derive(Clone, Default)]
struct ImportState {
    is_loading: bool,
    result_message: Option<String>,
    /// Decks fetched for either the MaMo or the Moxfield "user decks" flow, told apart by
    /// `RemoteDeck::origin`. A single list (was two parallel MaMo/Moxfield struct+selection
    /// pairs) since both flows are now served by the one `user_decks` module.
    remote_decks: Vec<RemoteDeck>,
    selected: Vec<bool>,
}

/// State for the sync tab
#[derive(Clone, Default)]
struct SyncState {
    is_syncing: bool,
    sync_results: Vec<DeckSyncResult>,
    sync_message: Option<String>,
    // For editing links
    edit_link_id: Option<String>,
    edit_link_name: String,
    // For adding new links
    show_add_dialog: bool,
    add_url_input: String,
    add_name_input: String,
}

/// State for the background version check and in-app update
#[derive(Clone, Default)]
struct UpdateCheckState {
    /// Some(version_string) when a newer release is available
    available_version: Option<String>,
    asset: Option<crate::download::ConnectorAsset>,
    staged_path: Option<std::path::PathBuf>,
    is_downloading: bool,
    busy: bool,
    dismissed: bool,
    error: Option<String>,
}

/// State of the Setup tab's "Proxy printing" section (local print tool + Python environment).
#[derive(Clone, Default)]
struct PrintSetupState {
    busy: bool,
    /// Latest progress line while busy, or the success message afterwards.
    message: Option<String>,
    error: Option<String>,
    /// Cached `proxy_setup::is_ready()` so the UI doesn't hit the disk every frame.
    ready: bool,
}

/// A downloaded-but-not-yet-installed Forge update, waiting for Forge to not be running so it
/// can be safely swapped into place (see the periodic check in `update()`).
#[derive(Clone)]
struct StagedForgeUpdate {
    staged_path: std::path::PathBuf,
    asset: crate::download::ForgeAsset,
}

/// State for the background MaMo Forge update check — only meaningful when the configured
/// Forge install is one the Connector downloaded itself (see `is_connector_managed_forge`).
/// The whole flow is automatic: detecting an update starts the download immediately (no click),
/// and it's installed the moment Forge is confirmed not running — a click is only ever needed
/// to dismiss an error or to ask for an out-of-schedule check ("Check now").
#[derive(Clone, Default)]
struct ForgeUpdateCheckState {
    /// Set once a background download finishes and is staged, waiting to be swapped in.
    staged: Option<StagedForgeUpdate>,
    /// True while a check or download is actively in flight — guards against starting a second
    /// one (e.g. from "Check now") while one's already running.
    busy: bool,
    dismissed: bool,
    /// The asset currently being downloaded in the background, if any.
    downloading_asset: Option<crate::download::ForgeAsset>,
    /// True while a background thread spawned by `ensure_forge_finalize_started` is running
    /// `finalize_staged_forge_update` for `staged` — guards against spawning a second one for
    /// the same update (e.g. the periodic tick and the pre-launch dialog both wanting to
    /// install the same staged download).
    finalizing: bool,
    /// "Install now" was clicked for `staged` while automatic installs are off.
    install_approved: bool,
}

/// The Play tab's "Rematch with a change" form: which card of the last launched deck to take
/// out and which to put in (see `crate::rematch`).
#[derive(Default)]
struct RematchForm {
    /// Deck reference the card list below was read from — reloaded when the last launch changes.
    loaded_for: Option<String>,
    /// The resolved `.dck` of `loaded_for`, if it still exists.
    deck_file: Option<std::path::PathBuf>,
    /// Main deck card names of `deck_file`, for the "take out" picker.
    cards: Vec<String>,
    remove: Option<String>,
    add: String,
    /// Last error from building the rematch deck (unknown card, unreadable file, …).
    error: Option<String>,
}

/// Destructive actions that require a confirmation dialog
#[derive(Clone, PartialEq, Eq)]
enum ConfirmAction {
    ResetFirstRun,
    Uninstall,
    /// "Launch Forge" clicked with no deck picked in the "Your decks" selector — confirms the
    /// player actually wants a deck-less Forge session rather than having missed the picker.
    LaunchWithoutDeck,
    /// The Connector window is being closed while Forge is still open.
    CloseWhileForgeRunning,
}

/// The MaMo website's own base URL — the one place the Connector links back out to it.
const MAMO_WEBSITE_URL: &str = "https://ma-mo-frontend.vercel.app";

/// Drives the Play tab's persistent status strip and activity timeline. This mirrors what
/// Connector is actually doing right now — launching, playing, scanning, uploading — rather
/// than the activity log's scrolling lines, so it stays legible even after tabbing away, and
/// it's the same story for a deck launched here or a playtest started from the website.
#[derive(Clone, Default, PartialEq)]
enum PlaySession {
    /// Nothing in progress — idle between games (this is also where things settle back to
    /// after an upload, so it never reads as a dead end).
    #[default]
    Watching,
    /// A deck is being downloaded/prepared and Forge is about to start.
    Launching,
    /// Forge is open and being monitored.
    Playing,
    /// Forge just closed; checking what was played.
    Scanning,
    /// A found game log is being sent to MaMo.
    Uploading,
    /// Upload succeeded — `deck_id` (if the log matched a known deck) lets the UI link
    /// straight to that deck's analysis instead of just reporting a filename. `deck_name` and
    /// `stats` (turns/cards played/actions, see `GameLogStats`) give the status strip and the
    /// Activity card something to say about what actually happened in the game, rather than
    /// just the raw filename — both are best-effort and may be `None`/default if the log
    /// didn't carry that data.
    Uploaded { deck_id: Option<String>, deck_name: Option<String>, filename: String, stats: GameLogStats },
    /// Upload attempted but failed, or the scan itself errored. `auth_expired` is set when
    /// the failure was specifically a 401 (see `gamelog::upload_game_log`'s AUTH_EXPIRED
    /// sentinel) so the UI can offer a one-click Reconnect instead of just printing the error.
    UploadIssue { message: String, auth_expired: bool },
}

/// Turns a raw upload-failure message into UI-friendly text, and reports whether it was
/// specifically an expired/invalid MaMo connection (the AUTH_EXPIRED sentinel
/// `gamelog::upload_game_log` returns for a 401) rather than some other failure — callers use
/// this to swap the raw error for a clean sentence plus a Reconnect action.
fn friendly_upload_error(message: &str) -> (String, bool) {
    if message.contains("AUTH_EXPIRED") {
        (
            "Your MaMo connection has expired or was revoked.".to_string(),
            true,
        )
    } else {
        (message.to_string(), false)
    }
}

impl PlaySession {
    /// Builds an `UploadIssue` from a raw failure message, routing it through
    /// `friendly_upload_error` so every construction site gets the same auth-aware handling.
    fn upload_issue(message: String) -> Self {
        let (message, auth_expired) = friendly_upload_error(&message);
        PlaySession::UploadIssue { message, auth_expired }
    }
}

/// One line describing what's happening right now, for the persistent status strip shown on
/// every tab, and whether that's an "actively doing something" state (accent dot) vs. settled
/// (green dot) — it never goes blank, so it's always visible that Connector is still watching.
fn play_session_strip(ps: &PlaySession) -> (String, bool) {
    match ps {
        PlaySession::Watching => (
            "Watching for a game to start — keep this window open (minimized is fine) while you play".to_string(),
            false,
        ),
        PlaySession::Launching => ("Launching Forge…".to_string(), true),
        PlaySession::Playing => (
            "Game in progress — still watching, no need to close Connector".to_string(),
            true,
        ),
        PlaySession::Scanning => ("Scanning for your game log…".to_string(), true),
        PlaySession::Uploading => ("Uploading…".to_string(), true),
        PlaySession::Uploaded { deck_name, filename, stats, .. } => {
            let subject = deck_name.clone().unwrap_or_else(|| filename.clone());
            let detail = match (stats.turns, stats.cards_played) {
                (Some(turns), Some(cards)) => format!(" ({turns} turns, {cards} cards played)"),
                (Some(turns), None) => format!(" ({turns} turns)"),
                (None, _) => String::new(),
            };
            (
                format!("Uploaded {subject}{detail} — back to watching for your next game"),
                false,
            )
        }
        PlaySession::UploadIssue { message, auth_expired } => (
            if *auth_expired {
                "Upload issue — your MaMo connection expired, reconnect in Setup".to_string()
            } else {
                format!("Upload issue — {message}")
            },
            false,
        ),
    }
}

/// Index of `ps` within the linear Watching→Uploaded sequence, for coloring the Play tab's
/// timeline cards (earlier = done, this one = active, later = pending). `UploadIssue` maps to
/// the Uploading slot — that's the step that actually failed — and is rendered with its own
/// error styling there instead of the normal "active" styling.
fn play_session_step_index(ps: &PlaySession) -> usize {
    match ps {
        PlaySession::Watching => 0,
        PlaySession::Launching => 1,
        PlaySession::Playing => 2,
        PlaySession::Scanning => 3,
        PlaySession::Uploading => 4,
        PlaySession::UploadIssue { .. } => 4,
        PlaySession::Uploaded { .. } => 5,
    }
}

/// Coordinates the single gamelog-scan "slot" shared by the periodic auto-scan, the
/// Forge-closed final scan, and the manual "Upload Logs" button — only one
/// `process_new_logs_with_filter` call may run at a time. Also tracks whether a caller that
/// wants the Play tab's timeline resolved (moved to Uploaded/UploadIssue/Watching) is still
/// waiting: if a final or manual scan asks to run while another scan already holds the slot,
/// that intent isn't lost — recorded regardless of whether the slot was actually claimed, so
/// whichever scan currently holds it will resolve play_session with its own results when it
/// finishes, instead of leaving the Play tab's timeline stuck mid-step forever.
#[derive(Clone, Default)]
struct ScanSlot {
    busy: Arc<AtomicBool>,
    resolution_owed: Arc<AtomicBool>,
}

impl ScanSlot {
    /// Attempts to claim the slot for a new scan. `wants_resolution` is recorded unconditionally
    /// (even if the slot can't be claimed), so an overlapping request's intent still gets
    /// honored by whichever scan is actually running. Returns `true` if the caller may proceed
    /// to spawn a scan; `false` means another scan already holds the slot.
    fn try_begin(&self, wants_resolution: bool) -> bool {
        if wants_resolution {
            self.resolution_owed.store(true, Ordering::SeqCst);
        }
        self.busy.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_ok()
    }

    /// Releases the slot. Returns (and clears) whether a play_session resolution is owed.
    fn finish(&self) -> bool {
        self.busy.store(false, Ordering::SeqCst);
        self.resolution_owed.swap(false, Ordering::SeqCst)
    }
}

/// Steps of the first-run setup wizard
#[derive(Clone, PartialEq, Eq, Default)]
enum WizardStep {
    #[default]
    Welcome,
    /// Offers connecting the MaMo account before Forge setup. Skippable — the account can also
    /// be connected later from the Setup tab, which shares this step's UI via
    /// `render_mamo_account_section`.
    ConnectAccount,
    DownloadForge,
    ConfigureForge,
    Done,
}

/// Status of the in-wizard Forge test launch
#[derive(Clone)]
enum WizardTestStatus {
    Testing,
    Ok,
    Err(String),
}

/// Live download progress shared between the download thread and the UI
#[derive(Clone, Default)]
struct DownloadProgress {
    bytes_done: u64,
    total_bytes: Option<u64>,
    files_done: usize,
    total_files: usize,
    stage: Option<crate::download::DownloadStage>,
    fraction: f32,
    status_text: String,
    finished: bool,
    error: Option<String>,
}

/// Terminal result from the Forge download background thread
#[derive(Clone)]
enum DownloadResult {
    Success { jar_dir: String },
    Failed(String),
    Cancelled,
}

/// State for the setup wizard (first run / forge misconfigured)
struct SetupWizardState {
    step: WizardStep,
    forge_path_input: String,
    forge_path_valid: bool,
    test_status: Option<WizardTestStatus>,
    /// Written by the test-launch background thread; polled in update()
    pending_test_result: Option<Arc<Mutex<Option<WizardTestStatus>>>>,
    /// Live progress written by the download thread; polled every frame
    download_progress: Option<Arc<Mutex<DownloadProgress>>>,
    /// Terminal download result written by the download thread; polled in update()
    download_result: Option<Arc<Mutex<Option<DownloadResult>>>>,
    /// Set by the UI Cancel button; read by the download thread
    download_cancelled: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Cached Java detection result; None = not checked yet this session
    java_status: Option<crate::forge::JavaStatus>,
}

impl Default for SetupWizardState {
    fn default() -> Self {
        Self {
            step: WizardStep::default(),
            forge_path_input: String::new(),
            forge_path_valid: false,
            test_status: None,
            pending_test_result: None,
            download_progress: None,
            download_result: None,
            download_cancelled: None,
            java_status: None,
        }
    }
}

/// Human-readable progress string and 0.0..=1.0 completion fraction for a download/extract operation
fn format_download_update(update: &crate::download::DownloadUpdate) -> (String, f32) {
    use crate::download::DownloadStage;
    match update.stage {
        DownloadStage::Downloading => {
            let done_mb = update.bytes_done as f64 / (1024.0 * 1024.0);
            match update.total_bytes {
                Some(t) if t > 0 => {
                    let total_mb = t as f64 / (1024.0 * 1024.0);
                    let pct = (update.bytes_done as f64 / t as f64 * 100.0) as u32;
                    let fraction = (update.bytes_done as f32 / t as f32).clamp(0.0, 1.0);
                    (
                        format!("Downloading… {done_mb:.1} MB / {total_mb:.1} MB ({pct}%)"),
                        fraction,
                    )
                }
                _ => (format!("Downloading… {done_mb:.1} MB"), 0.0),
            }
        }
        DownloadStage::Extracting => {
            if update.total_files > 0 {
                let pct = (update.files_done as f64 / update.total_files as f64 * 100.0) as u32;
                let fraction = (update.files_done as f32 / update.total_files as f32).clamp(0.0, 1.0);
                (
                    format!(
                        "Extracting MaMo Forge… {} / {} files ({pct}%)",
                        update.files_done, update.total_files
                    ),
                    fraction,
                )
            } else {
                ("Extracting MaMo Forge files…".to_string(), 0.0)
            }
        }
        DownloadStage::Finalizing => ("Finalizing MaMo Forge setup…".to_string(), 1.0),
    }
}

/// Returns true if `remote` is a higher semver than `current` (both "X.Y.Z" strings)
fn is_newer_version(remote: &str, current: &str) -> bool {
    let parse = |s: &str| -> (u32, u32, u32) {
        let mut parts = s.splitn(3, '.').map(|p| p.parse::<u32>().unwrap_or(0));
        (parts.next().unwrap_or(0), parts.next().unwrap_or(0), parts.next().unwrap_or(0))
    };
    parse(remote) > parse(current)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PillStatus {
    Success,
    Warning,
    Error,
    Neutral,
}

fn render_status_pill(ui: &mut egui::Ui, text: &str, status: PillStatus) {
    let (bg_color, fg_color, dot_color) = match status {
        PillStatus::Success => (
            egui::Color32::from_rgb(220, 245, 225),
            egui::Color32::from_rgb(20, 110, 40),
            egui::Color32::from_rgb(34, 160, 60),
        ),
        PillStatus::Warning => (
            egui::Color32::from_rgb(255, 243, 205),
            colors::WARNING,
            egui::Color32::from_rgb(200, 140, 0),
        ),
        PillStatus::Error => (
            egui::Color32::from_rgb(253, 232, 232),
            colors::ERROR,
            egui::Color32::from_rgb(210, 30, 30),
        ),
        PillStatus::Neutral => (
            egui::Color32::from_rgb(240, 240, 245),
            egui::Color32::from_rgb(80, 80, 95),
            egui::Color32::from_rgb(130, 130, 145),
        ),
    };

    egui::Frame::default()
        .fill(bg_color)
        .rounding(spacing::SPACE_10)
        .inner_margin(egui::Margin::symmetric(spacing::SPACE_8, spacing::SPACE_3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.label(egui::RichText::new("●").color(dot_color).size(8.0));
                ui.label(egui::RichText::new(text).color(fg_color).small().strong());
            });
        });
}

/// True when a deeplink is an evaluation launch (playtest/launch-forge/simulate) that arrived
/// with no deck reference at all — neither a MaMo backend `deck_id` nor a power-user
/// `deck_path` (the escape hatch `handle_launch_forge_with_logger` offers for launching an
/// already-local deck without hitting the backend). In that case the frontend/caller genuinely
/// didn't pin a deck, so Forge should not be started deck-less; the Home tab picker should be
/// used instead.
fn is_deckless_evaluation_action(action: &str, has_deck_reference: bool) -> bool {
    !has_deck_reference && matches!(action, "playtest" | "launch-forge" | "launchforge" | "simulate")
}

/// A slot simulation that stopped because the Connector was signed out: how to reconnect (the run
/// then continues by itself) and a "Try again" button. Returns the deeplink to run again, if clicked.
fn render_slot_experiment_paused_card(ui: &mut egui::Ui) -> Option<String> {
    let (experiment_id, deck_id) = crate::slot_experiment::PAUSED_SIGNED_OUT.lock().ok()?.clone()?;
    let mut again = None;
    egui::Frame::default()
        .fill(egui::Color32::from_rgb(253, 246, 236))
        .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(230, 190, 140)))
        .rounding(spacing::SPACE_6)
        .inner_margin(egui::Margin::symmetric(spacing::SPACE_10, spacing::SPACE_8))
        .show(ui, |ui| {
            ui.label(egui::RichText::new("Slot simulation paused: the Connector is no longer signed in to MaMo").strong());
            ui.label(
                egui::RichText::new(
                    "Open MaMo and click \"Re-connect MaMo Connector\" in the menu. The simulation then continues by itself where it stopped.",
                )
                .small(),
            );
            ui.horizontal(|ui| {
                if ui.button("Open MaMo").clicked() {
                    // No "&" in the URL: cmd's start would split the command there
                    let url = format!("{}/DeckOverview?deckId={}", MAMO_WEBSITE_URL, deck_id);
                    let _ = std::process::Command::new("cmd").args(["/c", "start", &url]).spawn();
                }
                if ui.button("Try again").on_hover_text("Continue now with the sign-in the Connector has").clicked() {
                    again = Some(crate::slot_experiment::resume_deeplink(&experiment_id, &deck_id));
                }
            });
        });
    ui.add_space(spacing::SPACE_4);
    again
}

/// While a slot simulation runs: a card under the status strip on every tab with the games done,
/// a progress bar, the time left, the games being played right now and a Cancel button.
fn render_slot_experiment_card(ui: &mut egui::Ui) {
    use crate::slot_experiment::{CANCEL, PROGRESS, RUNNING};
    if !RUNNING.load(Ordering::Relaxed) {
        return;
    }
    let progress = PROGRESS.lock().ok().and_then(|p| p.clone()).unwrap_or_default();
    let cancelling = CANCEL.load(Ordering::Relaxed);
    egui::Frame::default()
        .fill(egui::Color32::from_rgb(246, 244, 252))
        .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(200, 195, 230)))
        .rounding(spacing::SPACE_6)
        .inner_margin(egui::Margin::symmetric(spacing::SPACE_10, spacing::SPACE_8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Slot simulation").strong());
                let summary = if progress.games_total == 0 { "starting…".to_string() } else { progress.summary() };
                ui.label(summary);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = if cancelling { "Cancelling…" } else { "Cancel simulation" };
                    if ui
                        .add_enabled(!cancelling, egui::Button::new(label).small())
                        .on_hover_text("Stops the games now; finished games stay in MaMo and the run can be resumed from there")
                        .clicked()
                    {
                        CANCEL.store(true, Ordering::Relaxed);
                    }
                });
            });
            ui.add(egui::ProgressBar::new(progress.fraction()).desired_height(8.0));
            if !progress.playing.is_empty() {
                let lines: Vec<&str> = progress.playing.values().map(String::as_str).collect();
                ui.label(
                    egui::RichText::new(format!("Playing now: {}", lines.join("  ·  ")))
                        .small()
                        .color(egui::Color32::from_rgb(70, 65, 105)),
                );
            }
            ui.label(
                egui::RichText::new("Results so far are in MaMo: open Simulate alternatives on the deck.")
                    .small()
                    .color(egui::Color32::GRAY),
            );
        });
    ui.add_space(spacing::SPACE_4);
    // Keep the card fresh between games (each game takes minutes; once a second is plenty)
    ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
}

/// True for deeplink actions that actually start a play session (download-and-launch or replay),
/// as opposed to account/deck-management actions like `auth` or `import-user-decks` — used to
/// gate the Play tab's status strip so it only ever says "Launching" for something that's
/// actually about to launch Forge.
fn deeplink_starts_play_session(action: &str) -> bool {
    matches!(
        action,
        "playtest" | "launch-forge" | "launchforge" | "playtest-scenario" | "replay-game" | "replaygame"
    )
}

/// Whether a deeplink references a deck by *any* means `handle_launch_forge_with_logger`
/// understands — a MaMo backend `deck_id`/`id`/`deckId`, or a local `deck_path`.
fn deeplink_has_deck_reference(deeplink: &Deeplink) -> bool {
    deeplink.deck_id.is_some()
        || crate::commands::get_parameter(&deeplink.params, "deck_path").is_some()
}

/// Formats a backend RFC 3339 timestamp (e.g. a deck's `updatedAt`) in local time for display
fn format_local_timestamp(rfc3339: &str) -> Option<String> {
    chrono::DateTime::parse_from_rfc3339(rfc3339)
        .ok()
        .map(|d| d.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
}

/// Helper to extract date tag (e.g. "2026-09-20") from a deck file stem if present
fn extract_date_from_stem(stem: &str) -> Option<&str> {
    let paren_pos = stem.rfind(" (")?;
    let after = &stem[paren_pos + 2..];
    if after.len() == 11 && after.ends_with(')') {
        Some(&after[..10])
    } else {
        None
    }
}

/// Checks whether a local deck file stem matches a given deck name, accounting for:
/// - Exact match: "Exilent Timing" == "Exilent Timing"
/// - Date suffix: "Exilent Timing (2026-09-20)" matches "Exilent Timing"
/// - Author prefix + date: "killriam - Exilent Timing (2026-09-20)" matches "Exilent Timing"
/// - Author prefix only: "killriam - Exilent Timing" matches "Exilent Timing"
fn stem_matches_deck_name(stem: &str, deck_name: &str) -> bool {
    let target = crate::deck::sanitize_filename(deck_name).to_lowercase();
    let stem_lower = stem.to_lowercase();

    if stem_lower == target {
        return true;
    }

    let without_date = if let Some(paren_pos) = stem_lower.rfind(" (") {
        let after = &stem_lower[paren_pos + 2..];
        if after.len() == 11 && after.ends_with(')') {
            &stem_lower[..paren_pos]
        } else {
            &stem_lower[..]
        }
    } else {
        &stem_lower[..]
    };

    if without_date == target {
        return true;
    }

    if let Some(dash_pos) = without_date.find(" - ") {
        let after_dash = &without_date[dash_pos + 3..];
        if after_dash == target {
            return true;
        }
    }

    if without_date.ends_with(&format!(" - {}", target)) {
        return true;
    }

    false
}

/// How often the Connector looks for a new Connector release and a new MaMo Forge build.
const UPDATE_POLL_SECS: u64 = 4 * 60 * 60;
/// Delay before the first update check after start-up, so it doesn't compete with start-up work.
const UPDATE_POLL_STARTUP_DELAY_SECS: u64 = 5;

/// What the Connector is doing that an update must not interrupt. A Connector update restarts
/// the Connector (stopping game log watching and any download); a Forge update replaces the jar
/// a running Forge or headless slot simulation is using.
#[derive(Clone, Copy, Default)]
struct UpdateBlockers {
    forge_window_open: bool,
    simulation_running: bool,
    /// Launching, playing, scanning or uploading a game.
    session_active: bool,
    /// Pre-launch dialog open, a download, a check or a Forge install in flight.
    other_work: bool,
}

impl UpdateBlockers {
    /// Updates are installed only while nothing above is happening — automatically when the
    /// setting allows it, otherwise the "Install" button is offered only then.
    fn can_install(self) -> bool {
        !(self.forge_window_open || self.simulation_running || self.session_active || self.other_work)
    }
}

/// How often the background refresh checks MaMo for edited decks (same cadence as the gamelog scan).
const CHANGED_DECKS_REFRESH_SECS: u64 = 300;

/// Whether the background changed-decks refresh should run now: right away on the first check of
/// a session, then once per `CHANGED_DECKS_REFRESH_SECS`.
fn changed_decks_refresh_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t).as_secs() >= CHANGED_DECKS_REFRESH_SECS)
}

/// If `deck` has already been downloaded into the Forge deck directory, return its file stem.
///
/// Looks up known deck mappings (by `deck_id`) first, then falls back to sanitized filename
/// matching that handles `<author> - <deck_name> (<date>)` conventions, prioritizing newer
/// dates. Pure and testable without touching egui/tokio state.
fn find_local_deck_path(
    deck: &crate::gamelog::UserDeck,
    local_decks: &[String],
    mappings: Option<&crate::gamelog::DeckMappings>,
) -> Option<String> {
    // 1. Direct lookup in deck_mappings (strongest signal)
    if let Some(m) = mappings {
        let mut mapped_matches: Vec<&String> = local_decks
            .iter()
            .filter(|stem| m.get_mapping(stem.as_str()) == Some(&deck.deck_id))
            .collect();

        if !mapped_matches.is_empty() {
            mapped_matches.sort_by(|a, b| {
                let date_a = extract_date_from_stem(a).unwrap_or("");
                let date_b = extract_date_from_stem(b).unwrap_or("");
                date_b.cmp(date_a).then_with(|| b.cmp(a))
            });
            return Some(mapped_matches[0].clone());
        }
    }

    // 2. Pattern-based stem matching fallback
    let mut candidates: Vec<&String> = local_decks
        .iter()
        .filter(|stem| stem_matches_deck_name(stem, &deck.deck_name))
        .collect();

    if candidates.is_empty() {
        return None;
    }

    // Rank candidates: prefer ones with author prefix + date, then newest date, then exact match
    candidates.sort_by(|a, b| {
        let date_a = extract_date_from_stem(a).unwrap_or("");
        let date_b = extract_date_from_stem(b).unwrap_or("");
        let has_author_a = a.contains(" - ");
        let has_author_b = b.contains(" - ");

        (has_author_b && !date_b.is_empty())
            .cmp(&(has_author_a && !date_a.is_empty()))
            .then_with(|| date_b.cmp(date_a))
            .then_with(|| b.cmp(a))
    });

    Some(candidates[0].clone())
}

/// Resolves an opponent deck to pass as Forge's `--deck2` for a standalone (non-deeplink) Play
/// tab launch, so "just press Play" never lands the user in Forge's own lobby needing to
/// configure an opponent by hand. Picks a random deck from the curated opponent pool and
/// downloads it the same way any deck downloads — returns `None` (silently, logging only an
/// info line) if the pool is empty or unreachable, which callers must treat exactly like
/// "no deck2" (never block or fail the launch over this). Must be called from within an async
/// context (this itself awaits — no blocking executor tricks).
async fn resolve_curated_opponent_deck_path(activity_log: &Arc<Mutex<ActivityLogState>>) -> Option<String> {
    let curated_id = crate::deck::pick_random_curated_opponent_deck_id()?;
    let result = crate::deck::create_deck_from_mamo(&curated_id).await.ok()?;
    if !result.success {
        if let Ok(mut log) = activity_log.lock() {
            log.log_info(format!("Couldn't prepare a curated opponent deck: {}", result.message));
        }
        return None;
    }
    result.deck_path.map(|p| p.to_string_lossy().to_string())
}

/// The directory MaMo Forge gets downloaded into (a `forge` subfolder of the Connector's own
/// settings dir) — separate from wherever the user's own Forge install lives.
fn forge_download_dir() -> std::path::PathBuf {
    crate::settings::get_settings_dir()
        .map(|d| d.join("forge"))
        .unwrap_or_else(|_| std::path::PathBuf::from("forge"))
}

/// Starts a background thread running `finalize_staged_forge_update` for whatever's in
/// `forge_update_check.staged`, if one isn't already running for it. Never blocks — the old
/// code called `finalize_staged_forge_update` directly on the UI thread from four different
/// call sites, which mostly stayed fast because the slow part (deleting an old, possibly huge
/// `res/`) was itself pushed onto a background thread, but that background delete can still
/// saturate disk I/O (worse under antivirus real-time scanning) badly enough to stall the
/// *remaining* synchronous rename/write calls in the very same function — freezing the window
/// for minutes despite that earlier fix. Running the whole thing off-thread closes that gap.
/// A free function rather than a method: it only needs these two fields, so calling it while a
/// caller already holds a `&mut` borrow into another field of `LauncherApp` (e.g. the pre-launch
/// dialog's state, borrowed via `if let Some(ref mut dialog) = self.prelaunch_update_dialog`)
/// doesn't conflict the way a `&self` method call would.
/// The outcome lands in `forge_finalize_result` for the caller to poll on a later tick. No-op if
/// nothing is staged or a finalize is already in flight.
fn ensure_forge_finalize_started(
    forge_update_check: &Arc<Mutex<ForgeUpdateCheckState>>,
    forge_finalize_result: &Arc<Mutex<Option<(crate::download::ForgeAsset, Result<(), String>)>>>,
    ctx: &egui::Context,
) {
    let staged = {
        let mut s = forge_update_check.lock().unwrap();
        if s.finalizing {
            return;
        }
        let Some(staged) = s.staged.clone() else { return };
        s.finalizing = true;
        staged
    };

    let forge_dir = forge_download_dir();
    let forge_update_check = Arc::clone(forge_update_check);
    let result_slot = Arc::clone(forge_finalize_result);
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let outcome = crate::download::finalize_staged_forge_update(&forge_dir, &staged.staged_path, &staged.asset)
            .map(|_| ())
            .map_err(|e| e.to_string());
        *result_slot.lock().unwrap() = Some((staged.asset, outcome));
        if let Ok(mut s) = forge_update_check.lock() {
            s.finalizing = false;
            // Clear either way — a failed rename (e.g. Forge opened again in the instant
            // between the "not running" check and now) will simply be re-detected and
            // re-downloaded next check.
            s.staged = None;
            s.install_approved = false;
        }
        ctx.request_repaint();
    });
}

/// True when `forge_path` is the Connector's own managed Forge download directory, rather than
/// a Forge install the user pointed at manually. Only Connector-managed installs are safe to
/// offer an "update" for — there's no "latest" baseline to compare a user-provided install
/// against, and it isn't ours to replace.
fn is_connector_managed_forge(forge_path: &str, forge_download_dir: &std::path::Path) -> bool {
    !forge_path.is_empty() && std::path::Path::new(forge_path) == forge_download_dir
}

/// Compare the locally-downloaded MaMo Forge install against whatever's currently published
/// under the `replay-features-latest` tag. Returns `Ok(Some(asset))` when a refresh is needed
/// (with everything needed to immediately start downloading it), `Ok(None)` when everything
/// already matches, or `Err(msg)` if the check failed. The returned asset's name tells you what
/// changed: a `...-jar-with-dependencies.jar` asset means only the jar differs, a `.zip` asset
/// means `res/` (card scripts, skins — loose data Forge reads next to the jar, not from its
/// classpath) itself needs re-extracting — see `resolve_forge_update_needed`'s doc comment for
/// why that distinction exists and why a jar-only comparison alone used to leave `res/`
/// permanently stale after the first install. Delegates to `crate::download` so every call site
/// (background auto-update, pre-launch prompt) shares the same staleness logic.
async fn check_forge_update_available() -> Result<Option<crate::download::ForgeAsset>, String> {
    crate::download::resolve_forge_update_needed(&forge_download_dir())
        .await
        .map_err(|e| e.to_string())
}

/// Activity-log message for a completed Forge update, distinguishing a full bundle refresh
/// (jar + `res/`) from a jar-only one — surfaces which kind of update happened so a user or
/// support person can tell at a glance whether card data was refreshed, rather than every
/// update looking identical in the log regardless of what it actually touched.
/// Helper to inspect an anyhow error chain for cancellation keywords.
fn is_cancelled(err: &anyhow::Error) -> bool {
    err.chain().any(|c| c.to_string().to_lowercase().contains("cancelled"))
}

/// Helper to check a string error message for cancellation keywords.
fn is_cancelled_error(err_str: &str) -> bool {
    err_str.to_lowercase().contains("cancelled")
}

fn forge_update_success_message(asset: &crate::download::ForgeAsset) -> String {
    if asset.name.ends_with(".zip") {
        "MaMo Forge updated to the latest build (including refreshed card data).".to_string()
    } else {
        "MaMo Forge updated to the latest build.".to_string()
    }
}

/// Checks for a MaMo Forge update and, if one's available, immediately downloads it to a
/// staging file — no click required. Shared between the 5s-after-startup background check
/// (`LauncherApp::new`) and the Setup tab's "Check now" button. Reports progress through
/// `forge_update_progress` (the same field the download itself reports through) and leaves a
/// finished download in `forge_update_check.staged` for the periodic tick in `update()` to
/// swap into place once Forge is confirmed not running (`finalize_staged_forge_update_if_ready`).
async fn run_forge_update_check_and_download(
    forge_update_check: Arc<Mutex<ForgeUpdateCheckState>>,
    forge_update_progress: Arc<Mutex<Option<DownloadProgress>>>,
    cancelled: Arc<AtomicBool>,
    ctx: egui::Context,
) {
    if let Ok(mut s) = forge_update_check.lock() {
        s.busy = true;
    }
    ctx.request_repaint();

    // Loop to support jumping over versions and re-downloading if a newer build is published
    // while the download is in flight (rare case).
    const MAX_DOWNLOAD_ATTEMPTS: usize = 5;
    let mut attempts = 0;

    while attempts < MAX_DOWNLOAD_ATTEMPTS {
        attempts += 1;

        if cancelled.load(Ordering::Relaxed) {
            if let Ok(mut s) = forge_update_check.lock() {
                s.busy = false;
            }
            *forge_update_progress.lock().unwrap() = None;
            ctx.request_repaint();
            return;
        }

        let check_res = check_forge_update_available().await;
        let asset = match check_res {
            Ok(Some(asset)) => asset,
            Ok(None) => {
                if let Ok(mut s) = forge_update_check.lock() {
                    s.busy = false;
                }
                *forge_update_progress.lock().unwrap() = None;
                log::info!("MaMo Forge is up to date");
                ctx.request_repaint();
                return;
            }
            Err(e) => {
                log::warn!("MaMo Forge update check failed: {e}");
                if let Ok(mut p) = forge_update_progress.lock() {
                    let mut prog = DownloadProgress::default();
                    prog.finished = true;
                    prog.error = Some(format!("Check failed: {e}"));
                    *p = Some(prog);
                }
                if let Ok(mut s) = forge_update_check.lock() {
                    s.busy = false;
                }
                ctx.request_repaint();
                return;
            }
        };

        log::info!("MaMo Forge update available: {} — downloading in background", asset.name);
        if let Ok(mut s) = forge_update_check.lock() {
            s.busy = true;
            s.downloading_asset = Some(asset.clone());
        }
        cancelled.store(false, Ordering::Relaxed);
        *forge_update_progress.lock().unwrap() = Some(DownloadProgress::default());
        ctx.request_repaint();

        let dest_dir = forge_download_dir();
        let progress_bg = Arc::clone(&forge_update_progress);
        let ctx_progress = ctx.clone();
        let cancelled_clone = Arc::clone(&cancelled);
        let outcome = crate::download::download_forge_update_staged(
            &dest_dir,
            move |update| {
                if let Ok(mut guard) = progress_bg.lock() {
                    let entry = guard.get_or_insert_with(DownloadProgress::default);
                    let (text, fraction) = format_download_update(&update);
                    entry.bytes_done = update.bytes_done;
                    entry.total_bytes = update.total_bytes;
                    entry.files_done = update.files_done;
                    entry.total_files = update.total_files;
                    entry.stage = Some(update.stage);
                    entry.fraction = fraction;
                    entry.status_text = text;
                }
                ctx_progress.request_repaint();
            },
            cancelled_clone,
        )
        .await;

        match outcome {
            Ok((staged_path, downloaded_asset)) => {
                log::info!("MaMo Forge update downloaded: {}", downloaded_asset.name);

                // Extraction's own per-file cancellation check is done once the last file lands,
                // so a Cancel click landing after that (e.g. during the newer-build check below)
                // would otherwise go unnoticed until this whole staged update got installed.
                if cancelled.load(Ordering::Relaxed) {
                    if let Ok(mut s) = forge_update_check.lock() {
                        s.busy = false;
                        s.downloading_asset = None;
                    }
                    *forge_update_progress.lock().unwrap() = None;
                    ctx.request_repaint();
                    return;
                }

                // Keep the banner from looking frozen at "Extracting... 100%" while this network
                // round-trip (and any resulting re-download) is in flight.
                if let Ok(mut p) = forge_update_progress.lock() {
                    *p = Some(DownloadProgress {
                        finished: false,
                        ..Default::default()
                    });
                    if let Some(ref mut prog) = *p {
                        let (text, fraction) = format_download_update(&crate::download::DownloadUpdate::finalizing());
                        prog.status_text = text;
                        prog.fraction = fraction;
                    }
                }
                ctx.request_repaint();

                // Check if an even newer version was published while downloading (rare case).
                // Must re-resolve the *same asset type* that was just downloaded: the JAR and the
                // portable zip are different assets in the same release with different
                // `updated_at` timestamps (seconds apart, from finishing their uploads at
                // different times), so comparing a zip download's timestamp against the bare
                // JAR's would always look stale and re-trigger a full 410MB re-download on every
                // single attempt, forever, regardless of whether anything actually changed.
                let recheck = if downloaded_asset.name.ends_with(".zip") {
                    crate::download::resolve_forge_portable_zip_url().await
                } else {
                    crate::download::resolve_forge_jar_url().await
                };
                if let Ok(latest_remote) = recheck {
                    if latest_remote.updated_at != downloaded_asset.updated_at {
                        if cancelled.load(Ordering::Relaxed) {
                            if let Ok(mut s) = forge_update_check.lock() {
                                s.busy = false;
                                s.downloading_asset = None;
                            }
                            *forge_update_progress.lock().unwrap() = None;
                            ctx.request_repaint();
                            return;
                        }
                        log::warn!(
                            "A newer MaMo Forge build ({}) was published during download of {}; re-downloading latest build...",
                            latest_remote.name,
                            downloaded_asset.name
                        );
                        if staged_path.is_dir() {
                            let _ = std::fs::remove_dir_all(&staged_path);
                        } else {
                            let _ = std::fs::remove_file(&staged_path);
                        }
                        continue;
                    }
                }

                log::info!("MaMo Forge update downloaded — will install once Forge is closed");
                if let Ok(mut s) = forge_update_check.lock() {
                    s.staged = Some(StagedForgeUpdate { staged_path, asset: downloaded_asset });
                    s.busy = false;
                    s.downloading_asset = None;
                }
                *forge_update_progress.lock().unwrap() = None;
                break;
            }
            Err(e) if is_cancelled(&e) => {
                if let Ok(mut s) = forge_update_check.lock() {
                    s.busy = false;
                    s.downloading_asset = None;
                }
                *forge_update_progress.lock().unwrap() = None;
                break;
            }
            Err(e) => {
                let err_msg = format!("{e:#}");
                log::error!("MaMo Forge update download failed: {err_msg}");
                if let Ok(mut p) = forge_update_progress.lock() {
                    if let Some(ref mut prog) = *p {
                        prog.finished = true;
                        prog.error = Some(err_msg);
                    }
                }
                if let Ok(mut s) = forge_update_check.lock() {
                    s.busy = false;
                    s.downloading_asset = None;
                }
                break;
            }
        }
    }
    ctx.request_repaint();
}

/// Whether a MaMo Forge jar is already sitting in the download directory from a previous run.
fn forge_jar_already_downloaded() -> bool {
    let dir = forge_download_dir();
    dir.exists() && std::fs::read_dir(&dir)
        .map(|mut d| d.any(|e| e.ok().map(|e| {
            let n = e.file_name();
            let s = n.to_string_lossy();
            s.starts_with("forge-gui-desktop-") && s.ends_with("-jar-with-dependencies.jar")
        }).unwrap_or(false)))
        .unwrap_or(false)
}

/// Represents a requested Forge launch that may need a pre-launch version check
#[derive(Clone, Debug)]
enum PendingForgeLaunch {
    /// Plain launch without deck
    Plain,
    /// Account deck from MaMo (needs to be downloaded & launched)
    AccountDeck(crate::gamelog::UserDeck),
    /// Scenario deck + scenario json
    Scenario {
        deck_id: String,
        scenario_id: String,
        scenario_name: String,
    },
    /// Local deck stem with curated opponent
    LocalDeckWithCuratedOpponent {
        local_stem: String,
    },
    /// Deeplink action
    Deeplink(Deeplink),
}

/// State of the pre-launch Forge update check and prompt
#[derive(Clone)]
enum PreLaunchUpdateState {
    /// Asking MaMo which already-downloaded decks were edited since their last download
    CheckingDeckChanges {
        started_at: Instant,
        result_rx: Arc<Mutex<Option<Result<Vec<crate::gamelog::UserDeck>, String>>>>,
    },
    /// Some decks in Forge are older than on MaMo: ask whether to refresh them before launching.
    /// `selected[i]` is whether `decks[i]` is ticked for updating.
    ChangedDecksPrompt {
        decks: Vec<crate::gamelog::UserDeck>,
        selected: Vec<bool>,
    },
    /// Re-downloading the decks the user ticked; yields one (deck name, outcome) per deck
    UpdatingDecks {
        count: usize,
        result_rx: Arc<Mutex<Option<Vec<(String, Result<(), String>)>>>>,
    },
    /// Actively downloading/preparing the deck from MaMo before checking Forge updates
    PreparingDeck {
        deck_name: String,
        result_rx: Arc<Mutex<Option<Result<PendingForgeLaunch, String>>>>,
    },
    /// Forge is already running: prompt user to confirm whether to start an additional instance
    AlreadyRunningPrompt,
    /// Actively checking remote for an update
    Checking {
        started_at: Instant,
        result_rx: Arc<Mutex<Option<Result<Option<crate::download::ForgeAsset>, String>>>>,
    },
    /// Update is available (either staged locally already or remote asset to download)
    Prompt {
        asset: crate::download::ForgeAsset,
        is_staged: bool,
    },
    /// Update is currently downloading inside the modal
    Downloading {
        asset: crate::download::ForgeAsset,
        progress: Arc<Mutex<Option<DownloadProgress>>>,
        cancelled: Arc<AtomicBool>,
        result: Arc<Mutex<Option<Result<std::path::PathBuf, String>>>>,
    },
    /// Waiting for the shared background finalize (`ensure_forge_finalize_started`) to finish
    /// swapping the downloaded update into place — kept off the UI thread since the swap can
    /// take a while under antivirus real-time scanning.
    Finalizing {
        asset: crate::download::ForgeAsset,
    },
    /// Download or install failed
    Failed {
        error: String,
        asset: crate::download::ForgeAsset,
    },
}

/// Dialog state for pre-launch Forge update confirmation
#[derive(Clone)]
struct PreLaunchUpdateDialog {
    pub launch: PendingForgeLaunch,
    pub state: PreLaunchUpdateState,
}

/// State for the Play tab's scenario picker — the saved Starting Hand/Perfect Game scenarios
/// for whichever deck is currently selected in `selected_account_deck`.
#[derive(Clone, Default)]
struct ScenarioPickerState {
    /// Which deck `scenarios` belongs to — lets an in-flight fetch detect that the user has
    /// since selected a different deck and drop its (now stale) result instead of applying it.
    deck_id: Option<String>,
    /// Already filtered to Forge-playable scenarios (see `ScenarioSummary::playable_in_forge`)
    scenarios: Vec<crate::gamelog::ScenarioSummary>,
    is_loading: bool,
    error_message: Option<String>,
}

/// Interval before the next periodic auto-scan, given how many consecutive scans in a
/// row uploaded nothing and had failures (e.g. backend/DB unavailable). Doubles from the
/// normal 5-minute cadence up to a 1-hour ceiling, so a sustained backend outage doesn't
/// keep retrying the same failing files every 5 minutes indefinitely.
fn auto_scan_interval_secs(consecutive_failures: u32) -> u64 {
    const BASE_SECS: u64 = 5 * 60;
    const MAX_SECS: u64 = 60 * 60;
    BASE_SECS.saturating_mul(1u64 << consecutive_failures.min(4)).min(MAX_SECS)
}

/// How the taskbar button should flash for a finished action: a gentle flash for success, a more
/// insistent one for failure, so a result is noticed while the window is in the background.
fn attention_for(success: bool) -> egui::UserAttentionType {
    if success {
        egui::UserAttentionType::Informational
    } else {
        egui::UserAttentionType::Critical
    }
}

/// Makes the taskbar button flash until the window is focused. Safe to call from any thread.
fn flash_taskbar(ctx: &egui::Context, success: bool) {
    ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(attention_for(success)));
}

#[cfg(test)]
mod taskbar_flash_tests {
    use super::*;

    #[test]
    fn success_flashes_gently_and_failure_insistently() {
        assert_eq!(attention_for(true), egui::UserAttentionType::Informational);
        assert_eq!(attention_for(false), egui::UserAttentionType::Critical);
    }
}

#[cfg(test)]
mod auto_scan_backoff_tests {
    use super::*;

    #[test]
    fn backs_off_by_doubling_and_caps_at_one_hour() {
        assert_eq!(auto_scan_interval_secs(0), 5 * 60);
        assert_eq!(auto_scan_interval_secs(1), 10 * 60);
        assert_eq!(auto_scan_interval_secs(2), 20 * 60);
        assert_eq!(auto_scan_interval_secs(3), 40 * 60);
        assert_eq!(auto_scan_interval_secs(4), 60 * 60);
        // Stays capped rather than continuing to double (and never overflows).
        assert_eq!(auto_scan_interval_secs(10), 60 * 60);
        assert_eq!(auto_scan_interval_secs(u32::MAX), 60 * 60);
    }
}

/// State for the game log tab
#[derive(Clone, Default)]
#[allow(dead_code)]
struct GameLogState {
    /// Is a scan currently running
    is_scanning: bool,
    /// Is background scanning enabled
    background_enabled: bool,
    /// Directory input for editing
    directory_input: String,
    /// Is the directory valid
    directory_valid: bool,
    /// Number of files in directory
    file_count: Option<usize>,
    /// Status message
    status_message: Option<String>,
    /// Last scan results
    scan_results: Vec<GameLogProcessResult>,
    /// Summary from last scan
    last_scan_summary: Option<ScanSummary>,
    /// Consecutive periodic auto-scans that uploaded nothing and had at least one
    /// failure (e.g. backend/DB unavailable). Drives exponential backoff on the
    /// scan interval so a sustained outage doesn't retry every 5 minutes forever;
    /// reset to 0 as soon as a scan uploads something or has zero failures.
    consecutive_auto_scan_failures: u32,
    /// The Activity log already carries the "MaMo connection expired" hint, so repeated
    /// auto-scans (which keep failing the same way until the user reconnects) don't append
    /// the same red line every cycle. Cleared as soon as a scan no longer fails with it.
    auth_expired_logged: bool,
    /// Processed files set
    processed_files: HashSet<String>,
    /// User's decks from backend (for deck mapping)
    user_decks: Vec<crate::gamelog::UserDeck>,
    /// Is currently fetching decks
    is_fetching_decks: bool,
    /// Deck mappings (deck name from log -> MaMo deck ID)
    deck_mappings: crate::gamelog::DeckMappings,
    /// Show deck mapping dialog
    show_deck_mapping_dialog: bool,
    /// Currently selected deck name for mapping
    mapping_deck_name: Option<String>,
    /// Search filter for deck list
    deck_search_filter: String,
    /// Days filter - only upload logs from last N days (0 = no filter)
    days_filter: u32,
    /// Days filter input string for editing
    days_filter_input: String,
    /// Selected deck names to filter by (empty = all decks)
    selected_deck_filters: HashSet<String>,
    /// Show deck filter dropdown
    show_deck_filter_dropdown: bool,
    /// Preview scan results (files to be uploaded with detected decks)
    preview_results: Vec<FilePreviewInfo>,
    /// Is preview scan running
    is_previewing: bool,
    /// Is a reparse-failed request currently in flight
    is_retrying_failed: bool,
    /// Status message from the last reparse-failed call
    reparse_status: Option<String>,
}

/// State for the settings tab (includes Forge configuration)
#[allow(dead_code)]
#[derive(Clone, Default)]
struct SettingsState {
    /// Forge executable path input
    forge_path_input: String,
    /// Is the Forge path valid
    forge_path_valid: bool,
    /// Auto-launch Forge after deck download
    forge_auto_launch: bool,
    /// Path to the Forge scripts directory (run_commander_simulation.ps1 etc.)
    forge_scripts_path_input: String,
    /// MaMo API authentication token
    auth_token_input: String,
    /// Moxfield Bearer token for user deck sync
    moxfield_token_input: String,
    /// Status message
    status_message: Option<String>,
}

/// A single log entry for the activity log
#[derive(Clone)]
struct ActivityLogEntry {
    timestamp: String,
    message: String,
    is_error: bool,
    is_success: bool,
}

impl ActivityLogEntry {
    fn info(message: impl Into<String>) -> Self {
        Self {
            timestamp: Local::now().format("%H:%M:%S").to_string(),
            message: message.into(),
            is_error: false,
            is_success: false,
        }
    }
    
    fn success(message: impl Into<String>) -> Self {
        Self {
            timestamp: Local::now().format("%H:%M:%S").to_string(),
            message: message.into(),
            is_error: false,
            is_success: true,
        }
    }
    
    fn error(message: impl Into<String>) -> Self {
        Self {
            timestamp: Local::now().format("%H:%M:%S").to_string(),
            message: message.into(),
            is_error: true,
            is_success: false,
        }
    }
}

/// State for the activity log panel
#[derive(Clone, Default)]
struct ActivityLogState {
    /// Log entries (newest first)
    entries: Vec<ActivityLogEntry>,
    /// Maximum number of entries to keep
    max_entries: usize,
}

impl ActivityLogState {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            max_entries: 100,
        }
    }
    
    fn log(&mut self, entry: ActivityLogEntry) {
        self.entries.insert(0, entry);
        if self.entries.len() > self.max_entries {
            self.entries.truncate(self.max_entries);
        }
    }
    
    fn log_info(&mut self, message: impl Into<String>) {
        self.log(ActivityLogEntry::info(message));
    }
    
    fn log_success(&mut self, message: impl Into<String>) {
        self.log(ActivityLogEntry::success(message));
    }
    
    fn log_error(&mut self, message: impl Into<String>) {
        self.log(ActivityLogEntry::error(message));
    }
    
    fn clear(&mut self) {
        self.entries.clear();
    }
}

#[derive(Clone)]
#[allow(dead_code)]
struct AppState {
    registration: RegistrationOutcome,
    args: Vec<String>,
    deeplink: Option<Deeplink>,
    command_result: Option<CommandResult>,
}

/// Decodes the bundled window/taskbar icon (`res/app-icon.png`, this repo's own copy — not a
/// build-time dependency on the MaMoFrontend logo it was copied from). Falls back to egui's
/// blank default rather than panicking on a decode failure, per this repo's no-`unwrap`-in-
/// production-paths convention — a bad bundled asset would surface immediately on the very
/// first local `cargo run`, so this is a soft fallback for defense in depth, not the primary
/// way such a bug would be caught.
fn app_icon() -> egui::IconData {
    match eframe::icon_data::from_png_bytes(include_bytes!("../res/app-icon.png")) {
        Ok(icon) => icon,
        Err(e) => {
            log::warn!("Failed to decode bundled app icon: {e}");
            egui::IconData::default()
        }
    }
}

pub fn launch(
    registration: RegistrationOutcome,
    args: Vec<String>,
    deeplink: Option<Deeplink>,
    command_result: Option<CommandResult>,
) -> Result<()> {
    let state = AppState {
        registration,
        args,
        deeplink,
        command_result,
    };

    // Captured once, here, where we're guaranteed to be running inside the #[tokio::main]
    // runtime `main.rs` set up. Every background thread below reuses this handle instead of
    // constructing its own `Runtime::new()` — that pattern used to be able to panic the whole
    // app (out of threads/file descriptors) from inside a UI click handler; a cloned `Handle`
    // never fails and doesn't spin up a second reactor per click.
    let runtime_handle = tokio::runtime::Handle::current();

    let native_options = NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([800.0, 600.0])
            .with_min_inner_size([600.0, 400.0])
            .with_icon(app_icon()),
        ..Default::default()
    };
    
    eframe::run_native(
        "MaMo Connector",
        native_options,
        Box::new(move |cc| {
            // ponytail: light theme is forced regardless of OS setting, and the ~40 inline
            // Color32::from_rgb(...) fills/strokes scattered through this file's panels
            // (status pills, banners, group frames) are light-tuned literals, not roles drawn
            // from `colors`. A real dark theme needs both: (1) a light/dark role pair here and
            // wherever CentralPanel/Frame hardcode white — see the redundant-looking
            // `ui.visuals_mut().panel_fill = WHITE` reassertion a few dozen lines into
            // `update()`, which is left alone here specifically because it's untested whether
            // egui resets it independently of this context-level call — and (2) migrating those
            // ~40 literals onto the role pair so dark mode doesn't leave light-colored panels on
            // a dark canvas. Scoped out of this pass; flip `egui::Visuals::light()` below to
            // `dark()` only after both are done, not before.
            let mut visuals = egui::Visuals::light();
            visuals.override_text_color = Some(egui::Color32::BLACK);
            cc.egui_ctx.set_visuals(visuals);

            // Type scale, named by role instead of 5 independent literals. Keeps every existing
            // pixel value as-is (Caption/Small 14, Body/Button 18, Monospace 16, Heading 28) —
            // this app's sizes were already deliberately bumped up from egui's tiny defaults for
            // readability, and resizing them again isn't safe to do blind, without a way to
            // visually verify the result in this environment. The one real addition is
            // Subheading (22px): today there's nothing between Body and Heading, so anything
            // wanting a section title one step down from a full heading has had to reuse Body
            // and rely on `.strong()` alone to carry the hierarchy.
            let mut style = (*cc.egui_ctx.style()).clone();
            style.text_styles = [
                (egui::TextStyle::Small, egui::FontId::new(type_scale::CAPTION, egui::FontFamily::Proportional)),
                (egui::TextStyle::Body, egui::FontId::new(type_scale::BODY, egui::FontFamily::Proportional)),
                (egui::TextStyle::Button, egui::FontId::new(type_scale::BODY, egui::FontFamily::Proportional)),
                (egui::TextStyle::Monospace, egui::FontId::new(type_scale::MONOSPACE, egui::FontFamily::Monospace)),
                (egui::TextStyle::Heading, egui::FontId::new(type_scale::HEADING, egui::FontFamily::Proportional)),
            ].into();
            cc.egui_ctx.set_style(style);
            
            Ok(Box::new(LauncherApp::new(state.clone(), cc.egui_ctx.clone(), runtime_handle.clone())))
        }),
    ).map_err(|e| anyhow::anyhow!("Failed to run native app: {}", e))?;

    Ok(())
}

/// A transient notification shown over whichever tab is active, for background deeplink
/// completions the user might otherwise miss — the bottom Activity panel is always present, but
/// a floating toast draws the eye regardless of which tab someone's looking at.
struct Toast {
    text: String,
    is_error: bool,
    shown_at: Instant,
}

const TOAST_DURATION: std::time::Duration = std::time::Duration::from_secs(4);
/// A `pending_command.txt` older than this is a leftover, never replayed (see `check_pending_commands`).
const PENDING_COMMAND_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(120);

struct LauncherApp {
    state: AppState,
    /// Shared handle into the app's single tokio runtime (owned by `#[tokio::main] async fn
    /// main()`). Every background thread below blocks on this instead of constructing its own
    /// `Runtime::new()` — cloning a `Handle` is cheap and infallible, unlike spinning up a new
    /// runtime from inside a UI click handler.
    runtime_handle: tokio::runtime::Handle,
    url_input: String,
    current_tab: Tab,
    /// Set when something (e.g. the Play tab's "Reconnect" button) deep-links to the Setup tab's
    /// MaMo account section; the Setup scroll area jumps back to the top (where it lives) once.
    setup_scroll_to_account: bool,
    import_state: Arc<Mutex<ImportState>>,
    sync_state: Arc<Mutex<SyncState>>,
    gamelog_state: Arc<Mutex<GameLogState>>,
    settings_state: Arc<Mutex<SettingsState>>,
    activity_log: Arc<Mutex<ActivityLogState>>,
    /// Result of the last bulk deck import (e.g. "Sync All via Connector" for a creator) as
    /// `(message, success)`. Shown as a card above the Play tab's Activity timeline until
    /// dismissed, so the outcome is visible without opening the log at the bottom.
    deck_sync_notice: Arc<Mutex<Option<(String, bool)>>>,
    settings: Arc<Mutex<Settings>>,
    last_pending_check: Instant,
    /// Whether we have a pending initial deeplink to process (set once, consumed on first update)
    pending_initial_deeplink: Option<Deeplink>,
    /// A slot simulation deeplink to run on the next frame ("Try again" on the paused card)
    slot_resume_requested: Option<String>,
    /// PID of Forge launcher process (may exit quickly if forge.exe is a wrapper)
    forge_pid: Arc<Mutex<Option<u32>>>,
    /// When Forge monitoring started (for startup grace period)
    forge_monitoring_since: Arc<Mutex<Option<Instant>>>,
    /// Whether the Forge window has been observed open at least once during this monitoring session.
    /// Used to distinguish "window not yet open" from "window was open and now closed".
    forge_window_seen: bool,
    /// When the launcher PID first exited during this monitoring session.
    /// Used to debounce forge_window_seen: a window that appears for <10 s right after the
    /// launcher exits is treated as the launcher's own UI, not the real Java Forge window.
    forge_launcher_exited_at: Option<Instant>,
    /// Timestamp of last automatic gamelog scan
    last_auto_gamelog_scan: Option<Instant>,
    /// When the background "decks edited on MaMo" refresh last ran (None = not yet this session)
    last_changed_decks_refresh: Option<Instant>,
    /// True while that refresh runs, so two never overlap
    changed_decks_refresh_running: Arc<AtomicBool>,
    /// Set once closing is confirmed (or done by the app itself), so the "Forge is still
    /// running" prompt doesn't cancel that close again.
    close_confirmed: bool,
    /// Whether the bottom activity panel is collapsed
    activity_panel_collapsed: bool,
    /// Whether the Play tab's 6-card session timeline shows every step (true) or is narrowed to
    /// just the previous/active/next step (false, the default) — keeps "what's happening right
    /// now" visible without scrolling at the app's own default 800×600 window size.
    play_timeline_expanded: bool,
    /// Track entry count to auto-expand on new errors
    last_seen_entry_count: usize,
    /// Account deck (from MaMo, not necessarily downloaded yet) to pre-select when launching Forge
    selected_account_deck: Option<crate::gamelog::UserDeck>,
    /// Saved scenarios for `selected_account_deck`, shown in the Play tab's scenario picker
    scenario_picker: Arc<Mutex<ScenarioPickerState>>,
    /// Local `.dck` file names available in the Forge deck directory
    forge_local_decks: Vec<String>,
    /// Background version check result
    update_check: Arc<Mutex<UpdateCheckState>>,
    /// When the next Connector + MaMo Forge update check runs (every `UPDATE_POLL_SECS`)
    next_update_poll: Instant,
    /// Setup tab: local proxy-printing (print tool + Python venv) install state
    print_setup: Arc<Mutex<PrintSetupState>>,
    /// Live progress while an in-place Connector update download is running
    connector_update_progress: Arc<Mutex<Option<DownloadProgress>>>,
    /// Set by the Connector update banner's Cancel button
    connector_update_cancelled: Arc<AtomicBool>,
    /// Background MaMo Forge update check result
    forge_update_check: Arc<Mutex<ForgeUpdateCheckState>>,
    /// Live progress while an in-place Forge update download is running (Home tab banner)
    forge_update_progress: Arc<Mutex<Option<DownloadProgress>>>,
    /// Set by the banner's Cancel button; read by the update download task
    forge_update_cancelled: Arc<AtomicBool>,
    /// Outcome of the most recent background finalize kicked off by
    /// `ensure_forge_finalize_started`, polled by whichever caller is currently watching it
    /// (the periodic tick, or the pre-launch dialog's `Finalizing` state — never both at once,
    /// see `finalize_staged_forge_update_if_ready`).
    forge_finalize_result: Arc<Mutex<Option<(crate::download::ForgeAsset, Result<(), String>)>>>,
    /// Whether the setup wizard is currently visible
    show_setup_wizard: bool,
    /// State for the setup wizard
    wizard: SetupWizardState,
    /// Set by background threads when a Forge launch fails — checked in update()
    wizard_requested: Arc<AtomicBool>,
    /// Outcome of a command that finished before the window existed (e.g. an `auth` or
    /// `agent-access` link handled at startup); flashes the taskbar once on the first frame
    initial_flash: Option<bool>,
    /// Set right after a successful `auth` deeplink so the user's full MaMo deck list loads
    /// automatically — checked in update()
    decks_fetch_requested: Arc<AtomicBool>,
    /// Set after an account-deck download+launch completes, so the locally-known `.dck` list
    /// picks up the newly downloaded file — checked in update()
    forge_local_decks_refresh_requested: Arc<AtomicBool>,
    /// True while an account deck selected in the Home tab picker is being downloaded and launched
    is_launching_selected_deck: Arc<Mutex<bool>>,
    /// Play tab "Rematch with a change" form — see `RematchForm`
    rematch: RematchForm,
    /// Which destructive action is pending confirmation (None = no dialog showing)
    confirm_action: Option<ConfirmAction>,
    /// Current phase of the play session — see `PlaySession` doc comment
    play_session: Arc<Mutex<PlaySession>>,
    /// Coordinates the single gamelog-scan slot shared by the auto-scan and manual-scan paths —
    /// see `ScanSlot` doc comment
    scan_slot: ScanSlot,
    /// Pending pre-launch Forge update check or prompt dialog (None = no dialog active)
    prelaunch_update_dialog: Option<PreLaunchUpdateDialog>,
    /// Active toasts, newest last — see `Toast` doc comment. Written from the deeplink
    /// background thread, so it's behind a mutex like `activity_log`.
    toasts: Arc<Mutex<Vec<Toast>>>,
}

impl LauncherApp {
    fn new(state: AppState, _ctx: egui::Context, runtime_handle: tokio::runtime::Handle) -> Self {
        // Load settings
        let mut settings = Settings::load().unwrap_or_default();
        
        // Sync auth_token to gamelog_config if needed
        if settings.auth_token.is_some() && settings.gamelog_config.auth_token.is_none() {
            settings.gamelog_config.auth_token = settings.auth_token.clone();
        }
        
        // Load processed files for game log
        let processed_files = load_processed_files().unwrap_or_default();
        
        // Load deck mappings
        let deck_mappings = DeckMappings::load().unwrap_or_default();
        
        // Load cached user decks
        let cached_decks = load_cached_decks()
            .map(|c| c.decks)
            .unwrap_or_default();

        // Restore the deck picked before the last relaunch, if it's still in the cached list.
        let selected_account_deck = settings.last_selected_deck_id.as_ref().and_then(|id| {
            cached_decks.iter().find(|d| &d.deck_id == id).cloned()
        });

        // Initialize gamelog state with settings
        let gamelog_state = GameLogState {
            directory_input: settings.gamelog_config.watch_directory.clone(),
            directory_valid: validate_directory(&settings.gamelog_config.watch_directory).unwrap_or(false),
            background_enabled: settings.gamelog_config.background_scan_enabled,
            processed_files,
            deck_mappings,
            user_decks: cached_decks,
            ..Default::default()
        };
        
        // Initialize settings state with Forge config and auth token
        let settings_state = SettingsState {
            forge_path_input: settings.forge_path.clone().unwrap_or_default(),
            forge_path_valid: settings.forge_path.as_ref().map(|p| validate_forge_path(p)).unwrap_or(false),
            forge_auto_launch: settings.forge_auto_launch,
            forge_scripts_path_input: settings.forge_scripts_path.clone().unwrap_or_default(),
            auth_token_input: settings.auth_token.clone().unwrap_or_default(),
            moxfield_token_input: settings.moxfield_auth_token.clone().unwrap_or_default(),
            status_message: None,
        };
        
        // Initialize activity log with startup entry
        let mut activity_log = ActivityLogState::new();
        activity_log.log_info("MaMo Connector started");
        
        // Store deeplink for deferred processing with progress logging
        let started_with_deeplink = state.deeplink.is_some();
        let initial_flash = state
            .command_result
            .as_ref()
            .filter(|result| !result.opened_forge())
            .map(|result| result.is_success());
        let pending_initial_deeplink = state.deeplink.clone();
        
        // Log the command result if already present (pre-processed, e.g. auth)
        if let Some(ref result) = state.command_result {
            match result {
                CommandResult::DeckCreated(deck_result) => {
                    if deck_result.success {
                        activity_log.log_success(&deck_result.message);
                    } else {
                        activity_log.log_error(&deck_result.message);
                    }
                }
                CommandResult::DeckCreatedAndLaunched(deck_result, forge_result) => {
                    if deck_result.success {
                        activity_log.log_success(&deck_result.message);
                    } else {
                        activity_log.log_error(&deck_result.message);
                    }
                    if forge_result.already_running {
                        activity_log.log_success(&forge_result.message);
                    } else if forge_result.success {
                        activity_log.log_success(&forge_result.message);
                    } else {
                        activity_log.log_error(&forge_result.message);
                    }
                }
                CommandResult::ForgeLaunched(forge_result) => {
                    if forge_result.already_running {
                        activity_log.log_success(&forge_result.message);
                    } else if forge_result.success {
                        activity_log.log_success(&forge_result.message);
                    } else {
                        activity_log.log_error(&forge_result.message);
                    }
                }
                CommandResult::AuthTokenSaved(msg) | CommandResult::AgentTokenSaved(msg) => {
                    activity_log.log_success(msg);
                }
                CommandResult::Error(err) => {
                    activity_log.log_error(err);
                }
                CommandResult::UnknownAction(action) => {
                    activity_log.log_error(format!("Unknown action: {}", action));
                }
                CommandResult::MissingParameters(msg) => {
                    activity_log.log_error(format!("Missing parameters: {}", msg));
                }
                CommandResult::UserDecksImported(result) => {
                    activity_log.log_info(&result.message);
                }
                CommandResult::UserDecksList(decks) => {
                    activity_log.log_info(format!("Found {} decks", decks.len()));
                }
                CommandResult::ReplayGameLaunched(forge_result) => {
                    if forge_result.already_running {
                        activity_log.log_success(&forge_result.message);
                    } else if forge_result.success {
                        activity_log.log_success(&forge_result.message);
                    } else {
                        activity_log.log_error(&forge_result.message);
                    }
                }
                CommandResult::SimulationCompleted(sim_result) => {
                    if sim_result.success {
                        activity_log.log_success(&sim_result.message);
                    } else {
                        activity_log.log_error(&sim_result.message);
                    }
                }
                CommandResult::ReplayVerified(verify_result) => {
                    if verify_result.success {
                        activity_log.log_success(&verify_result.message);
                    } else {
                        activity_log.log_error(&verify_result.message);
                    }
                }
                CommandResult::ScenarioSynced(results) => {
                    activity_log.log_success(format!("Synchronized {} scenario(s) to MaMo", results.len()));
                }
                CommandResult::ProxyPrint(result) => {
                    if result.success {
                        activity_log.log_success(&result.message);
                    } else {
                        activity_log.log_error(&result.message);
                    }
                }
                CommandResult::DeckSynced(deck_result) => {
                    if deck_result.is_success() {
                        activity_log.log_success(&deck_result.message);
                    } else {
                        activity_log.log_error(&deck_result.message);
                    }
                }
            }
        }

        // Switch to Play tab (activity panel will auto-expand for deeplink progress)
        let initial_tab = Tab::Play;

        // Wizard: show on first run or when Forge is not configured
        let forge_not_configured = settings.forge_path.is_none();
        let wizard_requested = Arc::new(AtomicBool::new(false));
        let decks_fetch_requested = Arc::new(AtomicBool::new(false));
        let forge_local_decks_refresh_requested = Arc::new(AtomicBool::new(false));
        let wizard = SetupWizardState {
            step: WizardStep::Welcome,
            forge_path_input: settings.forge_path.clone().unwrap_or_default(),
            forge_path_valid: settings.forge_path.as_ref().map(|p| validate_forge_path(p)).unwrap_or(false),
            test_status: None,
            pending_test_result: None,
            download_progress: None,
            download_result: None,
            download_cancelled: None,
            java_status: None,
        };

        // Clean up any stale .old backup binaries or unfinished .staged files
        crate::download::cleanup_old_connector_backups();

        // Update checks (Connector and MaMo Forge) run from the periodic tick: first a few
        // seconds after start-up, then every UPDATE_POLL_SECS — see poll_for_updates.
        let update_check = Arc::new(Mutex::new(UpdateCheckState::default()));
        let connector_update_progress: Arc<Mutex<Option<DownloadProgress>>> = Arc::new(Mutex::new(None));
        let connector_update_cancelled = Arc::new(AtomicBool::new(false));
        let forge_update_check = Arc::new(Mutex::new(ForgeUpdateCheckState::default()));
        let forge_update_progress: Arc<Mutex<Option<DownloadProgress>>> = Arc::new(Mutex::new(None));
        let forge_update_cancelled = Arc::new(AtomicBool::new(false));
        let forge_finalize_result = Arc::new(Mutex::new(None));

        Self {
            state,
            runtime_handle,
            url_input: String::new(),
            current_tab: initial_tab,
            setup_scroll_to_account: false,
            import_state: Arc::new(Mutex::new(ImportState::default())),
            sync_state: Arc::new(Mutex::new(SyncState::default())),
            gamelog_state: Arc::new(Mutex::new(gamelog_state)),
            settings_state: Arc::new(Mutex::new(settings_state)),
            activity_log: Arc::new(Mutex::new(activity_log)),
            deck_sync_notice: Arc::new(Mutex::new(None)),
            settings: Arc::new(Mutex::new(settings)),
            last_pending_check: Instant::now(),
            pending_initial_deeplink,
            slot_resume_requested: None,
            forge_pid: Arc::new(Mutex::new(None)),
            forge_monitoring_since: Arc::new(Mutex::new(None)),
            forge_window_seen: false,
            forge_launcher_exited_at: None,
            last_auto_gamelog_scan: None,
            last_changed_decks_refresh: None,
            changed_decks_refresh_running: Arc::new(AtomicBool::new(false)),
            close_confirmed: false,
            activity_panel_collapsed: !started_with_deeplink,
            play_timeline_expanded: false,
            last_seen_entry_count: 0,
            selected_account_deck,
            scenario_picker: Arc::new(Mutex::new(ScenarioPickerState::default())),
            forge_local_decks: Vec::new(),
            update_check,
            next_update_poll: Instant::now() + std::time::Duration::from_secs(UPDATE_POLL_STARTUP_DELAY_SECS),
            print_setup: Arc::new(Mutex::new(PrintSetupState {
                ready: crate::proxy_setup::is_ready(),
                ..Default::default()
            })),
            connector_update_progress,
            connector_update_cancelled,
            forge_update_check,
            forge_update_progress,
            forge_update_cancelled,
            forge_finalize_result,
            show_setup_wizard: forge_not_configured,
            wizard,
            wizard_requested,
            initial_flash,
            decks_fetch_requested,
            forge_local_decks_refresh_requested,
            is_launching_selected_deck: Arc::new(Mutex::new(false)),
            rematch: RematchForm::default(),
            confirm_action: None,
            play_session: Arc::new(Mutex::new(PlaySession::default())),
            scan_slot: ScanSlot::default(),
            prelaunch_update_dialog: None,
            toasts: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl eframe::App for LauncherApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(success) = self.initial_flash.take() {
            flash_taskbar(ctx, success);
        }

        // Closing the Connector while Forge is open asks first: the game log of the game in
        // progress could no longer be uploaded, and Forge may close along with it.
        if ctx.input(|i| i.viewport().close_requested()) && !self.close_confirmed {
            let forge_running = self.forge_pid.lock().unwrap().is_some_and(crate::forge::is_process_running)
                || crate::forge::is_forge_window_open();
            if forge_running {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.confirm_action = Some(ConfirmAction::CloseWhileForgeRunning);
            }
        }

        // Launches that failed after they were already reported as started, e.g. Forge refusing a
        // deck with an unknown card once its card database has loaded (see spawn_and_verify).
        for message in crate::forge::take_late_launch_failures() {
            if let Ok(mut log) = self.activity_log.lock() {
                log.log_error(&message);
            }
            self.rematch.error = Some(message);
        }

        // A slot simulation paused for sign-in continues once the Connector is connected again,
        // or when its "Try again" button was clicked
        if let Some(link) = crate::slot_experiment::take_resume_deeplink().or_else(|| self.slot_resume_requested.take()) {
            if let Some(deeplink) = crate::deeplink::parse_deeplink_url(&link) {
                if let Ok(mut log) = self.activity_log.lock() {
                    log.log_info("Continuing the slot simulation…");
                }
                self.process_deeplink_with_progress(deeplink, ctx);
            }
        }

        // Process initial deeplink on first frame (with progress logging) - only after setup wizard is completed/closed
        if !self.show_setup_wizard {
            if let Some(deeplink) = self.pending_initial_deeplink.take() {
                self.process_deeplink_with_progress(deeplink, ctx);
            }
        }

        // Pick up wizard requests from background threads (e.g. forge launch failure)
        if self.wizard_requested.load(Ordering::Relaxed) {
            self.wizard_requested.store(false, Ordering::Relaxed);
            self.show_setup_wizard = true;
            self.wizard.step = WizardStep::ConfigureForge;
            // Clear any stale download state so DownloadForge doesn't show leftover errors
            self.wizard.download_progress = None;
            self.wizard.download_result = None;
            self.wizard.download_cancelled = None;
        }

        // Auto-load the user's full MaMo deck list right after a successful auth deeplink,
        // so the Home tab picker is ready without a manual "Load my decks" trip to the Decks tab
        if self.decks_fetch_requested.load(Ordering::Relaxed) {
            self.decks_fetch_requested.store(false, Ordering::Relaxed);
            self.fetch_my_mamo_decks(ctx);
        }

        // Pick up the local `.dck` list refresh after an account-deck download+launch
        if self.forge_local_decks_refresh_requested.load(Ordering::Relaxed) {
            self.forge_local_decks_refresh_requested.store(false, Ordering::Relaxed);
            self.forge_local_decks = list_forge_decks();
        }

        self.render_toasts(ctx);

        // Poll wizard test-launch result from background thread
        let wizard_test_done = if let Some(ref chan) = self.wizard.pending_test_result {
            chan.try_lock().ok().and_then(|mut g| g.take())
        } else {
            None
        };
        if let Some(result) = wizard_test_done {
            self.wizard.test_status = Some(result);
            self.wizard.pending_test_result = None;
        }

        // Poll Forge download result from background thread
        let download_done = if let Some(ref arc) = self.wizard.download_result {
            arc.try_lock().ok().and_then(|mut g| g.take())
        } else {
            None
        };
        if let Some(result) = download_done {
            self.wizard.download_result = None;
            match result {
                DownloadResult::Success { ref jar_dir } => {
                    let dir = jar_dir.clone();
                    self.wizard.forge_path_input = dir.clone();
                    self.wizard.forge_path_valid = validate_forge_path(&dir);
                    // Mark progress as finished cleanly
                    if let Some(ref p) = self.wizard.download_progress {
                        if let Ok(mut g) = p.lock() { g.finished = true; }
                    }
                    self.wizard.step = WizardStep::ConfigureForge;
                }
                DownloadResult::Failed(msg) => {
                    if let Some(ref p) = self.wizard.download_progress {
                        if let Ok(mut g) = p.lock() {
                            g.finished = true;
                            g.error = Some(msg);
                        }
                    }
                }
                DownloadResult::Cancelled => {
                    self.wizard.download_progress = None;
                    self.wizard.download_cancelled = None;
                }
            }
        }

        // Poll pre-launch Forge update check / download state
        let mut prelaunch_action: Option<PendingForgeLaunch> = None;
        // Set once the changed-decks step is done (nothing outdated, check failed, or updates
        // finished): the launch then continues with deck preparation and the Forge update check.
        let mut deck_check_done: Option<PendingForgeLaunch> = None;
        if let Some(ref mut dialog) = self.prelaunch_update_dialog {
            match &mut dialog.state {
                PreLaunchUpdateState::CheckingDeckChanges { started_at, result_rx } => {
                    let res = result_rx.lock().unwrap().take();
                    match res {
                        Some(Ok(decks)) if !decks.is_empty() => {
                            let selected = vec![true; decks.len()];
                            dialog.state = PreLaunchUpdateState::ChangedDecksPrompt { decks, selected };
                        }
                        Some(Ok(_)) => deck_check_done = Some(dialog.launch.clone()),
                        Some(Err(e)) => {
                            log::info!("Changed-decks check bypassed ({e}) — continuing launch");
                            deck_check_done = Some(dialog.launch.clone());
                        }
                        // Backstop for the in-thread 5 s cap
                        None if started_at.elapsed().as_secs() > 6 => {
                            log::info!("Changed-decks check timed out — continuing launch");
                            deck_check_done = Some(dialog.launch.clone());
                        }
                        None => {}
                    }
                }
                PreLaunchUpdateState::UpdatingDecks { result_rx, .. } => {
                    let results = result_rx.lock().unwrap().take();
                    if let Some(results) = results {
                        if let Ok(mut log) = self.activity_log.lock() {
                            for (deck_name, outcome) in &results {
                                match outcome {
                                    Ok(()) => log.log_success(format!("Updated deck '{deck_name}' from MaMo")),
                                    Err(e) => log.log_error(format!("Could not update deck '{deck_name}': {e}")),
                                }
                            }
                        }
                        deck_check_done = Some(dialog.launch.clone());
                    }
                }
                PreLaunchUpdateState::PreparingDeck { result_rx, .. } => {
                    let res = result_rx.lock().unwrap().take();
                    if let Some(res) = res {
                        match res {
                            Ok(prepared_launch) => {
                                self.prelaunch_update_dialog = None;
                                self.launch_forge_with_precheck(prepared_launch, ctx);
                            }
                            Err(e) => {
                                if let Ok(mut log) = self.activity_log.lock() {
                                    log.log_error(format!("Deck preparation failed: {e}"));
                                }
                                let launch = dialog.launch.clone();
                                self.prelaunch_update_dialog = None;
                                self.launch_forge_with_precheck(launch, ctx);
                            }
                        }
                    }
                }
                PreLaunchUpdateState::Checking { started_at, result_rx } => {
                    let res = result_rx.lock().unwrap().take();
                    if let Some(res) = res {
                        match res {
                            Ok(Some(asset)) => {
                                dialog.state = PreLaunchUpdateState::Prompt {
                                    asset,
                                    is_staged: false,
                                };
                            }
                            Ok(None) => {
                                // Already up to date! Proceed to launch directly
                                prelaunch_action = Some(dialog.launch.clone());
                            }
                            Err(e) => {
                                log::info!("Pre-launch Forge update check bypassed ({e}) — launching Forge");
                                prelaunch_action = Some(dialog.launch.clone());
                            }
                        }
                    } else if started_at.elapsed().as_secs() > 4 {
                        log::info!("Pre-launch Forge update check timed out — launching Forge");
                        prelaunch_action = Some(dialog.launch.clone());
                    }
                }
                PreLaunchUpdateState::Downloading { result, asset, .. } => {
                    let res = result.lock().unwrap().take();
                    if let Some(res) = res {
                        match res {
                            Ok(_staged_path) => {
                                // The download already populated the shared
                                // forge_update_check.staged (see action_start_download) —
                                // ensure_forge_finalize_started reads from there, so hand off to
                                // it instead of finalizing inline on the UI thread. Calling the
                                // free function (not the self.method() wrapper) since `dialog`
                                // still holds self.prelaunch_update_dialog mutably borrowed here.
                                ensure_forge_finalize_started(&self.forge_update_check, &self.forge_finalize_result, ctx);
                                dialog.state = PreLaunchUpdateState::Finalizing { asset: asset.clone() };
                            }
                            Err(e) if is_cancelled_error(&e) => {
                                // Cancelled
                                self.prelaunch_update_dialog = None;
                                *self.play_session.lock().unwrap() = PlaySession::Watching;
                            }
                            Err(e) => {
                                dialog.state = PreLaunchUpdateState::Failed {
                                    error: e,
                                    asset: asset.clone(),
                                };
                            }
                        }
                    } else if self.forge_update_check.lock().unwrap().staged.is_some() {
                        ensure_forge_finalize_started(&self.forge_update_check, &self.forge_finalize_result, ctx);
                        dialog.state = PreLaunchUpdateState::Finalizing { asset: asset.clone() };
                    } else if let Some(ref prog) = *self.forge_update_progress.lock().unwrap() {
                        if let Some(ref err) = prog.error {
                            dialog.state = PreLaunchUpdateState::Failed {
                                error: err.clone(),
                                asset: asset.clone(),
                            };
                        }
                    }
                }
                PreLaunchUpdateState::Finalizing { .. } => {
                    if let Some((asset, outcome)) = self.forge_finalize_result.lock().unwrap().take() {
                        match outcome {
                            Ok(()) => {
                                if let Ok(mut log) = self.activity_log.lock() {
                                    log.log_success(forge_update_success_message(&asset));
                                }
                                prelaunch_action = Some(dialog.launch.clone());
                            }
                            Err(e) => {
                                log::error!("Failed to finalize updated Forge jar: {e}");
                                dialog.state = PreLaunchUpdateState::Failed { error: e, asset };
                            }
                        }
                    }
                    // Still in flight — try again on the next tick. ensure_forge_finalize_started
                    // is idempotent, so no need to re-call it here.
                }
                _ => {}
            }
        }

        if let Some(launch) = deck_check_done {
            self.prelaunch_update_dialog = None;
            self.continue_forge_launch(launch, ctx);
        }

        if let Some(action) = prelaunch_action {
            self.prelaunch_update_dialog = None;
            self.execute_pending_forge_launch(action, ctx);
        }
        
        // Check for pending commands from secondary instances every 500ms - only after setup wizard is completed/closed
        let now = Instant::now();
        if !self.show_setup_wizard && now.duration_since(self.last_pending_check).as_millis() > 500 {
            self.last_pending_check = now;
            self.check_pending_commands(ctx);
            self.finalize_staged_forge_update_if_ready(ctx);
        }

        // Auto gamelog scanning after deeplink Forge launch
        // Two-phase detection: first track launcher PID, then switch to window-based
        // detection since forge.exe is a launcher that spawns java.exe and exits.
        let monitoring_since = *self.forge_monitoring_since.lock().unwrap();
        if let Some(start_time) = monitoring_since {
            // Guard against stale fields left by a previous session (e.g. when monitoring
            // was started by a spawned thread that cannot reset self fields directly).
            // forge_launcher_exited_at always predates start_time if it belongs to the
            // previous session, so we reset both fields when that is detected.
            if let Some(exited_at) = self.forge_launcher_exited_at {
                if exited_at < start_time {
                    self.forge_launcher_exited_at = None;
                    self.forge_window_seen = false;
                }
            }

            let forge_pid_value = *self.forge_pid.lock().unwrap();
            let pid_alive = forge_pid_value.map(|p| crate::forge::is_process_running(p)).unwrap_or(false);
            let window_open = crate::forge::is_forge_window_open();
            let forge_alive = pid_alive || window_open;
            let is_scanning = self.gamelog_state.lock().unwrap().is_scanning;
            let elapsed = now.duration_since(start_time);
            
            // Clear launcher PID once it exits (launcher is just a wrapper)
            if !pid_alive && forge_pid_value.is_some() {
                *self.forge_pid.lock().unwrap() = None;
                // Record the moment the launcher PID died so we can debounce the
                // forge_window_seen flag below.
                if self.forge_launcher_exited_at.is_none() {
                    self.forge_launcher_exited_at = Some(now);
                }
            }

            // Track if we've ever seen the REAL Forge game window.
            // The launcher (forge.exe) and any separate "Game Launcher" app may also
            // have a window titled "Forge …" that closes shortly after the launcher PID
            // exits. Only count a window as the real Forge game window if it is still
            // visible at least 10 s after the launcher PID exited — transient launcher
            // UIs disappear within 1-3 s, while the real Java Forge session stays open
            // for the entire game.
            if !self.forge_window_seen && window_open && !pid_alive {
                let secs_since_pid_exit = self.forge_launcher_exited_at
                    .map(|t| now.duration_since(t).as_secs())
                    .unwrap_or(0);
                if secs_since_pid_exit >= 10 {
                    self.forge_window_seen = true;
                }
            }
            
            if !forge_alive {
                // Determine whether to declare Forge truly closed:
                // - If the window was never observed: give up to 120 s for Java to start
                //   (launcher exits almost immediately, Java window can be slow to appear)
                // - If the window was observed before: only need the normal 20 s grace period
                //   so we don't delay the final scan unnecessarily
                let close_threshold = if self.forge_window_seen { 20 } else { 120 };
                if elapsed.as_secs() < close_threshold {
                    // Still within grace period - Java/Forge window may not have appeared yet
                } else {
                    // Forge is truly closed (no PID, no window, past grace period)
                    if !is_scanning {
                        if let Ok(mut log) = self.activity_log.lock() {
                            log.log_info("\u{1F3AE} Forge closed - triggering final gamelog scan");
                        }
                        *self.play_session.lock().unwrap() = PlaySession::Scanning;
                        self.start_auto_gamelog_scan(ctx, true);
                    }
                    *self.forge_monitoring_since.lock().unwrap() = None;
                    self.forge_window_seen = false;
                    self.forge_launcher_exited_at = None;
                    self.last_auto_gamelog_scan = None;
                }
            } else if !is_scanning {
                // Forge is running - handle periodic scans.
                // Only scan if the user has connected their MaMo account; otherwise
                // there's nothing to upload to, so don't spam the log with failures.
                let has_token = {
                    let s = self.settings.lock().unwrap();
                    s.auth_token.is_some() || s.gamelog_config.auth_token.is_some()
                };
                let should_scan = match self.last_auto_gamelog_scan {
                    None => {
                        self.last_auto_gamelog_scan = Some(now);
                        if let Ok(mut log) = self.activity_log.lock() {
                            if has_token {
                                log.log_info("\u{1F3AE} Forge running - auto gamelog scanning active (every 5 min)");
                            } else {
                                log.log_info("\u{1F3AE} Forge running - connect your MaMo account in Setup to auto-upload game logs");
                            }
                        }
                        false
                    }
                    Some(last) => {
                        let consecutive_failures =
                            self.gamelog_state.lock().unwrap().consecutive_auto_scan_failures;
                        now.duration_since(last).as_secs()
                            >= auto_scan_interval_secs(consecutive_failures)
                    }
                };

                if should_scan && has_token {
                    let (consecutive_failures, auth_expired_logged) = {
                        let state = self.gamelog_state.lock().unwrap();
                        (state.consecutive_auto_scan_failures, state.auth_expired_logged)
                    };
                    if let Ok(mut log) = self.activity_log.lock() {
                        if auth_expired_logged {
                            // The expiry notice already told the user to Reconnect; repeating
                            // "retrying after N failed attempts" every cycle is just noise.
                        } else if consecutive_failures > 0 {
                            log.log_info(format!(
                                "\u{1F504} Auto gamelog scan (retrying after {} failed attempt(s), backed off to {}m)",
                                consecutive_failures,
                                auto_scan_interval_secs(consecutive_failures) / 60
                            ));
                        } else {
                            log.log_info("\u{1F504} Auto gamelog scan (periodic 5 min)");
                        }
                    }
                    self.start_auto_gamelog_scan(ctx, false);
                    self.last_auto_gamelog_scan = Some(now);
                } else if should_scan {
                    // No token — defer silently so we don't re-check every frame.
                    self.last_auto_gamelog_scan = Some(now);
                }
            }
        }

        self.maybe_refresh_changed_decks(ctx);
        self.poll_for_updates(ctx);
        self.apply_connector_update_if_idle(ctx);

        // Request a repaint in 500ms to keep checking for pending commands
        ctx.request_repaint_after(std::time::Duration::from_millis(500));
        
        // Auto-expand activity panel when new errors arrive
        {
            if let Ok(log) = self.activity_log.lock() {
                let current_count = log.entries.len();
                if current_count > self.last_seen_entry_count {
                    // Check if any new entry is an error
                    let new_entries = current_count - self.last_seen_entry_count;
                    let has_new_error = log.entries.iter().take(new_entries).any(|e| e.is_error);
                    if has_new_error {
                        self.activity_panel_collapsed = false;
                    }
                    self.last_seen_entry_count = current_count;
                }
            }
        }
        
        // Confirm dialog for destructive actions (rendered as a floating window)
        if self.confirm_action.is_some() {
            self.render_confirm_dialog(ctx);
        }

        // Pre-launch Forge update check / prompt dialog
        if self.prelaunch_update_dialog.is_some() {
            self.render_prelaunch_update_dialog(ctx);
        }

        // Result of a bulk deck import (stays until dismissed)
        self.render_deck_sync_dialog(ctx);

        // Bottom panel: Activity Log (rendered BEFORE CentralPanel per egui rules)
        self.render_activity_panel(ctx);
        
        egui::CentralPanel::default()
            .frame(egui::Frame::default().fill(egui::Color32::WHITE))
            .show(ctx, |ui| {
                ui.visuals_mut().override_text_color = Some(egui::Color32::BLACK);
                ui.visuals_mut().panel_fill = egui::Color32::WHITE;

                // Install gate shared by the Connector and Forge banners below
                let auto_install = self.settings.lock().unwrap().auto_install_updates;
                let can_install_now = self.update_blockers().can_install();

                // Connector update banner (render even during setup wizard)
                let (update_ver, staged_path, is_downloading, update_err, already_dismissed) = {
                    let s = self.update_check.lock().unwrap();
                    (
                        s.available_version.clone(),
                        s.staged_path.clone(),
                        s.is_downloading,
                        s.error.clone(),
                        s.dismissed,
                    )
                };
                if !already_dismissed {
                    if let Some(ref staged) = staged_path {
                        let ver = update_ver.as_deref().unwrap_or("new");
                        egui::Frame::default()
                            .fill(egui::Color32::from_rgb(212, 237, 218))
                            .inner_margin(egui::Margin::symmetric(spacing::SPACE_8, spacing::SPACE_4))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let text = if can_install_now || !auto_install {
                                        format!("✨ Update v{ver} ready")
                                    } else {
                                        format!("✨ Update v{ver} ready — installs automatically once Forge is closed")
                                    };
                                    ui.label(
                                        egui::RichText::new(text)
                                            .color(egui::Color32::from_rgb(21, 87, 36))
                                            .small()
                                            .strong(),
                                    );
                                    if ui
                                        .add_enabled(can_install_now, egui::Button::new("Restart Now").small())
                                        .on_disabled_hover_text("Close Forge and wait for running games or simulations to finish first")
                                        .clicked()
                                    {
                                        if let Err(e) = crate::download::apply_connector_update_and_restart(staged) {
                                            log::error!("Failed to restart and apply update: {e}");
                                            if let Ok(mut s) = self.update_check.lock() {
                                                s.error = Some(format!("Restart failed: {e}"));
                                            }
                                        }
                                    }
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if ui.small_button("✕").clicked() {
                                            self.update_check.lock().unwrap().dismissed = true;
                                        }
                                    });
                                });
                            });
                        ui.add_space(spacing::SPACE_2);
                    } else if is_downloading {
                        let ver = update_ver.as_deref().unwrap_or("");
                        let status_text = self
                            .connector_update_progress
                            .lock()
                            .unwrap()
                            .as_ref()
                            .map(|p| p.status_text.clone())
                            .unwrap_or_else(|| "Downloading update…".to_string());
                        egui::Frame::default()
                            .fill(egui::Color32::from_rgb(226, 227, 229))
                            .inner_margin(egui::Margin::symmetric(spacing::SPACE_8, spacing::SPACE_4))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(
                                        egui::RichText::new(format!("⏳ v{ver}: {status_text}"))
                                            .color(egui::Color32::BLACK)
                                            .small(),
                                    );
                                    if ui.small_button("Cancel").clicked() {
                                        self.connector_update_cancelled.store(true, Ordering::SeqCst);
                                    }
                                });
                            });
                        ui.add_space(spacing::SPACE_2);
                    } else if let Some(ref err) = update_err {
                        egui::Frame::default()
                            .fill(egui::Color32::from_rgb(248, 215, 218))
                            .inner_margin(egui::Margin::symmetric(spacing::SPACE_8, spacing::SPACE_4))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(format!("⚠ Update error: {err}"))
                                            .color(egui::Color32::from_rgb(114, 28, 36))
                                            .small(),
                                    );
                                    if ui.small_button("Retry").clicked() {
                                        self.trigger_connector_update_download(ctx);
                                    }
                                    if ui.small_button("Browser Download").clicked() {
                                        let _ = std::process::Command::new("cmd")
                                            .args(["/c", "start", "https://github.com/killriam/mamo-Connector/releases/latest"])
                                            .spawn();
                                    }
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if ui.small_button("✕").clicked() {
                                            self.update_check.lock().unwrap().dismissed = true;
                                        }
                                    });
                                });
                            });
                        ui.add_space(spacing::SPACE_2);
                    } else if let Some(ref ver) = update_ver {
                        egui::Frame::default()
                            .fill(egui::Color32::from_rgb(255, 243, 205))
                            .inner_margin(egui::Margin::symmetric(spacing::SPACE_8, spacing::SPACE_4))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(format!("⬆ Update available: v{ver}"))
                                            .color(colors::WARNING)
                                            .small(),
                                    );
                                    if ui.small_button("Download & Install").clicked() {
                                        self.trigger_connector_update_download(ctx);
                                    }
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if ui.small_button("✕").clicked() {
                                            self.update_check.lock().unwrap().dismissed = true;
                                        }
                                    });
                                });
                            });
                        ui.add_space(spacing::SPACE_2);
                    }
                }

                if self.show_setup_wizard {
                    self.render_setup_wizard(ui, ctx);
                    return;
                }

                // Title with version info
                ui.horizontal(|ui| {
                    ui.heading("MaMo Connector");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.small(egui::RichText::new(format!("v{} ({})", env!("CARGO_PKG_VERSION"), env!("GIT_HASH")))
                            .color(egui::Color32::GRAY));
                    });
                });
                ui.separator();

                // MaMo Forge update banner — only ever populated for Connector-managed installs.
                // Fully automatic: an update starts downloading the moment it's detected, and
                // installs itself the moment Forge is confirmed closed (finalize_staged_forge_
                // update_if_ready). This banner is purely informational — its only interactive
                // controls are Cancel (mid-download) and dismiss (error only).
                let (forge_busy, forge_staged, forge_update_dismissed) = {
                    let s = self.forge_update_check.lock().unwrap();
                    (s.busy, s.staged.is_some(), s.dismissed)
                };
                let forge_update_progress = self.forge_update_progress.lock().unwrap().clone();
                if !forge_update_dismissed
                    && (forge_busy || forge_staged || forge_update_progress.is_some())
                {
                    egui::Frame::default()
                        .fill(egui::Color32::from_rgb(205, 232, 255))
                        .inner_margin(egui::Margin::symmetric(spacing::SPACE_8, spacing::SPACE_4))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                if let Some(ref prog) = forge_update_progress {
                                    if let Some(ref err) = prog.error {
                                        ui.label(
                                            egui::RichText::new(format!("✗ MaMo Forge update failed: {err}"))
                                                .color(colors::ERROR)
                                                .small(),
                                        );
                                    } else {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "⬆ {}", prog.status_text
                                            ))
                                            .color(colors::INFO)
                                            .small(),
                                        );
                                        if !prog.finished && ui.small_button("Cancel").clicked() {
                                            self.forge_update_cancelled.store(true, Ordering::Relaxed);
                                        }
                                    }
                                } else if forge_staged && !auto_install {
                                    ui.label(
                                        egui::RichText::new("⬆ MaMo Forge update ready")
                                            .color(colors::INFO)
                                            .small(),
                                    );
                                    if ui
                                        .add_enabled(can_install_now, egui::Button::new("Install now").small())
                                        .on_disabled_hover_text("Close Forge and wait for running games or simulations to finish first")
                                        .clicked()
                                    {
                                        self.forge_update_check.lock().unwrap().install_approved = true;
                                    }
                                } else if forge_staged {
                                    ui.label(
                                        egui::RichText::new("⬆ MaMo Forge update ready — installs automatically once Forge is closed")
                                            .color(colors::INFO)
                                            .small(),
                                    );
                                } else if forge_busy {
                                    ui.label(
                                        egui::RichText::new("🔄 Checking for a MaMo Forge update…")
                                            .color(egui::Color32::GRAY)
                                            .small(),
                                    );
                                }
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if forge_update_progress.as_ref().map(|p| p.error.is_some()).unwrap_or(false)
                                        && ui.small_button("✕").clicked()
                                    {
                                        self.forge_update_check.lock().unwrap().dismissed = true;
                                    }
                                });
                            });
                        });
                    ui.add_space(spacing::SPACE_2);
                }

                // Tab bar — 3 tabs, one per core journey: Play (start decks, launch Forge, watch
                // an active session), Get Decks (pull someone else's list in), Setup (MaMo
                // account + Forge + Connector updates + the rarer technical knobs, formerly
                // split into a separate Settings tab whose own copy admitted the split wasn't
                // obvious — see render_setup_tab).
                ui.horizontal(|ui| {
                    if ui.selectable_label(self.current_tab == Tab::Play, "▶ Play").clicked() {
                        self.current_tab = Tab::Play;
                    }
                    if ui.selectable_label(self.current_tab == Tab::Decks, "📥 Get Decks").clicked() {
                        self.current_tab = Tab::Decks;
                    }
                    if ui.selectable_label(self.current_tab == Tab::Setup, "🔧 Setup").clicked() {
                        self.current_tab = Tab::Setup;
                    }
                });
                ui.separator();

                // Persistent status strip — visible on every tab, not just Play, and never
                // blank, so it's always clear Connector needs to stay open to keep syncing.
                {
                    let ps = self.play_session.lock().unwrap().clone();
                    let (text, is_active) = play_session_strip(&ps);
                    let dot_color = if is_active {
                        egui::Color32::from_rgb(76, 92, 196)
                    } else {
                        egui::Color32::from_rgb(23, 145, 90)
                    };
                    egui::Frame::default()
                        .fill(egui::Color32::from_rgb(238, 236, 247))
                        .inner_margin(egui::Margin::symmetric(spacing::SPACE_10, spacing::SPACE_5))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let (rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                                ui.painter().circle_filled(rect.center(), 4.0, dot_color);
                                ui.label(egui::RichText::new(text).small().color(egui::Color32::from_rgb(70, 65, 105)));
                            });
                        });
                }
                ui.add_space(spacing::SPACE_4);
                render_slot_experiment_card(ui);
                if !crate::slot_experiment::RUNNING.load(Ordering::Relaxed) {
                    if let Some(link) = render_slot_experiment_paused_card(ui) {
                        self.slot_resume_requested = Some(link);
                    }
                }
                ui.separator();

                // Tab content
                match self.current_tab {
                    Tab::Play => self.render_play_tab(ui, ctx),
                    Tab::Decks => self.render_decks_tab(ui, ctx),
                    Tab::Setup => self.render_setup_tab(ui, ctx),
                }
            });
    }
}

impl LauncherApp {
    /// Process a deeplink with real-time progress logging to the Activity tab
    fn process_deeplink_with_progress(&mut self, deeplink: Deeplink, ctx: &egui::Context) {
        use log::info;
        
        info!("Processing deeplink with progress: {}", crate::deeplink::redact(&deeplink.raw));
        
        // Expand activity panel to show progress (visible on all tabs)
        self.activity_panel_collapsed = false;
        
        // Log the incoming command
        if let Ok(mut log) = self.activity_log.lock() {
            log.log_info(format!("Received command: {}", crate::deeplink::redact(&deeplink.raw)));
            log.log_info(format!("Processing action: {}", deeplink.action));
            if let Some(ref deck_id) = deeplink.deck_id {
                log.log_info(format!("Deck ID: {}", deck_id));
            }
            log.log_info("Starting command execution...");
        }

        // Request immediate repaint to show the initial logs
        ctx.request_repaint();

        // An evaluation launch (playtest/launch-forge/simulate) with no deck id means the
        // frontend didn't pin a deck — rather than silently starting Forge deck-less, send the
        // user to the Home tab picker (backed by their full MaMo account deck list) instead.
        if is_deckless_evaluation_action(&deeplink.action, deeplink_has_deck_reference(&deeplink)) {
            if let Ok(mut log) = self.activity_log.lock() {
                log.log_info("No deck specified — pick one below to launch Forge.");
            }
            self.current_tab = Tab::Play;
            self.decks_fetch_requested.store(true, Ordering::Relaxed);
            ctx.request_repaint();
            return;
        }

        if deeplink_starts_play_session(&deeplink.action) {
            self.request_forge_launch(PendingForgeLaunch::Deeplink(deeplink), ctx);
        } else {
            self.process_deeplink_with_progress_direct(deeplink, ctx);
        }
    }

    /// Directly execute a deeplink without checking for Forge updates (e.g. after update prompt is resolved)
    fn process_deeplink_with_progress_direct(&mut self, deeplink: Deeplink, ctx: &egui::Context) {
        use crate::commands::{self, SharedLogCollector};

        if deeplink_starts_play_session(&deeplink.action) {
            *self.play_session.lock().unwrap() = PlaySession::Launching;
        }

        // Snapshot which tab the user was on when this kicked off, so the background thread
        // can decide on completion whether a toast is worth showing (the bottom Activity panel
        // is always visible, but only Play shows the richer step-by-step timeline — from any
        // other tab a background deeplink's result is otherwise easy to miss).
        let originating_tab_was_play = self.current_tab == Tab::Play;
        let toasts = Arc::clone(&self.toasts);

        // Handle the command in a background thread
        let settings = self.settings.clone();
        let settings_state = self.settings_state.clone();
        let activity_log = self.activity_log.clone();
        let activity_log_for_polling = self.activity_log.clone();
        let deck_sync_notice = Arc::clone(&self.deck_sync_notice);
        let forge_pid = self.forge_pid.clone();
        let forge_monitoring_since = self.forge_monitoring_since.clone();
        let play_session = Arc::clone(&self.play_session);
        let ctx_clone = ctx.clone();
        let ctx_for_polling = ctx.clone();
        let wizard_requested = Arc::clone(&self.wizard_requested);
        let decks_fetch_requested = Arc::clone(&self.decks_fetch_requested);
        let runtime_handle = self.runtime_handle.clone();

        // Create a log collector for the command handler
        let log_collector: SharedLogCollector = Arc::new(Mutex::new(Vec::new()));
        let log_collector_for_command = log_collector.clone();

        std::thread::spawn(move || {
            let result = runtime_handle.block_on(async {
                // Spawn a polling task to transfer logs to activity_log in real-time
                let collector_for_polling = log_collector.clone();
                let poll_handle = tokio::spawn(async move {
                    let mut last_len = 0;
                    loop {
                        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                        if let Ok(logs) = collector_for_polling.lock() {
                            let current_len = logs.len();
                            if current_len > last_len {
                                if let Ok(mut activity) = activity_log_for_polling.lock() {
                                    for i in last_len..current_len {
                                        activity.log_info(&logs[i]);
                                    }
                                }
                                ctx_for_polling.request_repaint();
                                last_len = current_len;
                            }
                        }
                    }
                });
                
                let result = commands::handle_command_with_logger(&deeplink, Some(log_collector_for_command)).await;
                
                // Stop the polling task
                poll_handle.abort();
                
                result
            });
            
            // Log the final result
            if let Ok(mut log) = activity_log.lock() {
                match &result {
                    commands::CommandResult::DeckCreated(deck_result) => {
                        if deck_result.success {
                            log.log_success(&deck_result.message);
                        } else {
                            log.log_error(&deck_result.message);
                        }
                    }
                    commands::CommandResult::DeckCreatedAndLaunched(deck_result, forge_result) => {
                        if deck_result.success {
                            log.log_success(&deck_result.message);
                        } else {
                            log.log_error(&deck_result.message);
                        }
                        if forge_result.already_running {
                            log.log_success(&forge_result.message);
                        } else if forge_result.success {
                            log.log_success(&forge_result.message);
                        } else {
                            log.log_error(&forge_result.message);
                            wizard_requested.store(true, Ordering::Relaxed);
                        }
                    }
                    commands::CommandResult::ForgeLaunched(forge_result) => {
                        if forge_result.already_running {
                            log.log_success(&forge_result.message);
                        } else if forge_result.success {
                            log.log_success(&forge_result.message);
                        } else {
                            log.log_error(&forge_result.message);
                            wizard_requested.store(true, Ordering::Relaxed);
                        }
                    }
                    commands::CommandResult::AuthTokenSaved(msg) | commands::CommandResult::AgentTokenSaved(msg) => {
                        log.log_success(msg);
                    }
                    commands::CommandResult::Error(err) => {
                        log.log_error(err);
                    }
                    commands::CommandResult::UnknownAction(action) => {
                        log.log_error(format!("Unknown action: {}", action));
                    }
                    commands::CommandResult::MissingParameters(msg) => {
                        log.log_error(format!("Missing parameters: {}", msg));
                    }
                    commands::CommandResult::UserDecksImported(result) => {
                        log.log_info(&result.message);
                        if let Ok(mut notice) = deck_sync_notice.lock() {
                            *notice = Some((result.message.clone(), result.success));
                        }
                    }
                    commands::CommandResult::UserDecksList(decks) => {
                        log.log_info(format!("Found {} decks", decks.len()));
                    }
                    commands::CommandResult::ReplayGameLaunched(forge_result) => {
                        if forge_result.already_running {
                            log.log_success(&forge_result.message);
                        } else if forge_result.success {
                            log.log_success(&forge_result.message);
                        } else {
                            log.log_error(&forge_result.message);
                            wizard_requested.store(true, Ordering::Relaxed);
                        }
                    }
                    commands::CommandResult::SimulationCompleted(sim_result) => {
                        if sim_result.success {
                            log.log_success(&sim_result.message);
                        } else {
                            log.log_error(&sim_result.message);
                        }
                    }
                    commands::CommandResult::ReplayVerified(verify_result) => {
                        if verify_result.success {
                            log.log_success(&verify_result.message);
                        } else {
                            log.log_error(&verify_result.message);
                        }
                    }
                    commands::CommandResult::ScenarioSynced(results) => {
                        log.log_success(format!("Synchronized {} scenario(s) to MaMo", results.len()));
                    }
                    commands::CommandResult::ProxyPrint(result) => {
                        if result.success {
                            log.log_success(&result.message);
                        } else {
                            log.log_error(&result.message);
                        }
                    }
                    commands::CommandResult::DeckSynced(deck_result) => {
                        if deck_result.is_success() {
                            log.log_success(&deck_result.message);
                        } else {
                            log.log_error(&deck_result.message);
                        }
                    }
                }
            }

            // Track Forge PID for auto gamelog scanning, and move the play session forward
            match &result {
                commands::CommandResult::DeckCreatedAndLaunched(_, forge_result) if forge_result.success => {
                    if let Some(pid) = forge_result.pid {
                        *forge_pid.lock().unwrap() = Some(pid);
                        *forge_monitoring_since.lock().unwrap() = Some(Instant::now());
                    }
                    *play_session.lock().unwrap() = if forge_result.already_running { PlaySession::Watching } else { PlaySession::Playing };
                }
                commands::CommandResult::ForgeLaunched(forge_result) if forge_result.success => {
                    if let Some(pid) = forge_result.pid {
                        *forge_pid.lock().unwrap() = Some(pid);
                        *forge_monitoring_since.lock().unwrap() = Some(Instant::now());
                    }
                    *play_session.lock().unwrap() = if forge_result.already_running { PlaySession::Watching } else { PlaySession::Playing };
                }
                commands::CommandResult::ReplayGameLaunched(forge_result) if forge_result.success => {
                    if let Some(pid) = forge_result.pid {
                        *forge_pid.lock().unwrap() = Some(pid);
                        *forge_monitoring_since.lock().unwrap() = Some(Instant::now());
                    }
                    *play_session.lock().unwrap() = if forge_result.already_running { PlaySession::Watching } else { PlaySession::Playing };
                }
                _ => {
                    *play_session.lock().unwrap() = PlaySession::Watching;
                }
            }

            // Handle auth token saved result
            if let commands::CommandResult::AuthTokenSaved(ref token) = result {
                log::info!("Auth token saved via deeplink: {}",
                    if token.len() > 20 { format!("{}...", &token[..20]) } else { token.clone() });
                
                // Reload settings from disk to get the updated auth_token
                if let Ok(reloaded_settings) = crate::settings::Settings::load() {
                    let auth_token = reloaded_settings.auth_token.clone();
                    
                    if let Ok(mut settings_guard) = settings.lock() {
                        *settings_guard = reloaded_settings;
                    }
                    
                    if let Some(token) = auth_token {
                        if let Ok(mut state_guard) = settings_state.lock() {
                            state_guard.auth_token_input = token;
                            state_guard.status_message = Some("✓ Connected to MaMo".to_string());
                        }
                    }
                }

                // Load the user's full MaMo deck list automatically now that we're connected
                decks_fetch_requested.store(true, Ordering::Relaxed);
            }

            if !originating_tab_was_play {
                if let Ok(mut toasts) = toasts.lock() {
                    toasts.push(Toast {
                        text: result.get_message(),
                        is_error: !result.is_success(),
                        shown_at: Instant::now(),
                    });
                }
            }

            // A successful Forge launch is its own feedback, and Forge keeps the focus, so a flash
            // here would blink for the whole game.
            if !result.opened_forge() {
                flash_taskbar(&ctx_clone, result.is_success());
            }
            ctx_clone.request_repaint();
        });
    }

    /// Check if secondary instances sent a command via pending_command.txt
    fn check_pending_commands(&mut self, ctx: &egui::Context) {
        let pending_path = crate::get_pending_command_path();
        if pending_path.exists() {
            // The running Connector picks this file up within half a second, so an old one is a
            // leftover (e.g. written while no Connector was running), not a click the user is
            // waiting on. Replaying it would start Forge on a plain Connector start.
            let age = std::fs::metadata(&pending_path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok());
            if age.is_some_and(|a| a > PENDING_COMMAND_MAX_AGE) {
                log::info!("Ignoring stale pending command ({}s old)", age.map_or(0, |a| a.as_secs()));
                let _ = std::fs::remove_file(&pending_path);
                return;
            }
            if let Ok(content) = std::fs::read_to_string(&pending_path) {
                let content = content.trim();
                if !content.is_empty() {
                    if let Some(deeplink) = crate::deeplink::parse_deeplink(&[content.to_string()], "mamoConnector://") {
                        self.process_deeplink_with_progress(deeplink, ctx);
                    }
                    let _ = std::fs::remove_file(&pending_path);
                }
            }
        }
    }

    // ==================== Toasts ====================

    /// Drops expired toasts and paints whatever's left, stacked bottom-right above every other
    /// panel. See the `Toast` doc comment for why this exists alongside the always-visible
    /// Activity panel. Each toast fades in over its first 200ms and fades out over its last
    /// 300ms — motion here is cheap to get right (nothing else depends on toast timing) unlike
    /// animating the tab switch or Activity log, so this is the one place this pass adds it.
    fn render_toasts(&mut self, ctx: &egui::Context) {
        const FADE_IN: std::time::Duration = std::time::Duration::from_millis(200);
        const FADE_OUT: std::time::Duration = std::time::Duration::from_millis(300);

        let active: Vec<(usize, String, bool, f32)> = {
            let mut toasts = self.toasts.lock().unwrap();
            toasts.retain(|t| t.shown_at.elapsed() < TOAST_DURATION);
            toasts.iter().enumerate()
                .map(|(i, t)| {
                    let elapsed = t.shown_at.elapsed();
                    let remaining = TOAST_DURATION.saturating_sub(elapsed);
                    let fade_in = (elapsed.as_secs_f32() / FADE_IN.as_secs_f32()).min(1.0);
                    let fade_out = (remaining.as_secs_f32() / FADE_OUT.as_secs_f32()).min(1.0);
                    let opacity = fade_in.min(fade_out).clamp(0.0, 1.0);
                    (i, t.text.clone(), t.is_error, opacity)
                })
                .collect()
        };

        if active.is_empty() {
            return;
        }

        // Still-live toasts fade and age out on their own next frame; keep repainting so that
        // happens smoothly without waiting for unrelated input.
        ctx.request_repaint();

        egui::Area::new(egui::Id::new("toast_area"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -40.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                ui.vertical(|ui| {
                    for (i, text, is_error, opacity) in &active {
                        let (fill, stroke) = if *is_error {
                            (egui::Color32::from_rgb(253, 232, 232), colors::ERROR)
                        } else {
                            (egui::Color32::from_rgb(220, 245, 225), colors::SUCCESS)
                        };
                        ui.scope(|ui| {
                            ui.set_opacity(*opacity);
                            egui::Frame::default()
                                .fill(fill)
                                .stroke(egui::Stroke::new(1.0, stroke))
                                .inner_margin(egui::Margin::symmetric(spacing::SPACE_10, spacing::SPACE_8))
                                .rounding(spacing::SPACE_6)
                                .show(ui, |ui| {
                                    ui.set_max_width(320.0);
                                    ui.label(egui::RichText::new(text).color(stroke));
                                });
                        });
                        if *i != active.len() - 1 {
                            ui.add_space(spacing::SPACE_5);
                        }
                    }
                });
            });
    }

    // ==================== Activity Bottom Panel ====================

    fn render_activity_panel(&mut self, ctx: &egui::Context) {
        let panel_id = egui::Id::new("activity_panel");

        if self.activity_panel_collapsed {
            // Collapsed: single-line status bar
            egui::TopBottomPanel::bottom(panel_id)
                .resizable(false)
                .min_height(28.0)
                .max_height(28.0)
                .frame(egui::Frame::default()
                    .fill(egui::Color32::from_rgb(245, 245, 250))
                    .inner_margin(egui::Margin::symmetric(spacing::SPACE_8, spacing::SPACE_4))
                    .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(220, 220, 230))))
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        if ui.small_button("Show Activity").clicked() {
                            self.activity_panel_collapsed = false;
                        }
                        // Show latest entry inline
                        if let Ok(log) = self.activity_log.lock() {
                            if let Some(entry) = log.entries.first() {
                                let (text_color, prefix) = if entry.is_error {
                                    (colors::ERROR, "[ERR]")
                                } else if entry.is_success {
                                    (colors::SUCCESS, "[OK]")
                                } else {
                                    (egui::Color32::GRAY, "[INFO]")
                                };
                                
                                ui.label(egui::RichText::new(format!("{} {} {}", entry.timestamp, prefix, entry.message))
                                    .small().color(text_color));
                            }
                        }
                    });
                });
        } else {
            // Expanded: scrollable log area
            egui::TopBottomPanel::bottom(panel_id)
                .resizable(true)
                .min_height(60.0)
                .max_height(250.0)
                .default_height(150.0)
                .frame(egui::Frame::default()
                    .fill(egui::Color32::from_rgb(245, 245, 250))
                    .inner_margin(egui::Margin::symmetric(spacing::SPACE_8, spacing::SPACE_4))
                    .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(220, 220, 230))))
                .show(ctx, |ui| {
                    // Header row
                    ui.horizontal(|ui| {
                        if ui.small_button("Hide Activity").clicked() {
                            self.activity_panel_collapsed = true;
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("Clear").clicked() {
                                if let Ok(mut log) = self.activity_log.lock() {
                                    log.clear();
                                    self.last_seen_entry_count = 0;
                                }
                            }
                        });
                    });

                    // Scrollable log entries
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .stick_to_bottom(false)
                        .show(ui, |ui| {
                            if let Ok(log) = self.activity_log.lock() {
                                if log.entries.is_empty() {
                                    ui.label(egui::RichText::new("No activity yet").italics().color(egui::Color32::GRAY).small());
                                } else {
                                    for entry in &log.entries {
                                        ui.horizontal(|ui| {
                                            ui.label(egui::RichText::new(&entry.timestamp)
                                                .monospace().small()
                                                .color(egui::Color32::GRAY));

                                            let (color, prefix) = if entry.is_error {
                                                (colors::ERROR, "[ERR] ")
                                            } else if entry.is_success {
                                                (colors::SUCCESS, "[OK] ")
                                            } else {
                                                (egui::Color32::BLACK, "[INFO] ")
                                            };

                                            ui.label(egui::RichText::new(format!("{}{}", prefix, &entry.message))
                                                .small().color(color));
                                        });
                                    }
                                }
                            }
                        });
                });
        }
    }

    // ==================== Pre-Launch Forge Update Check & Prompt ====================

    /// Check whether a requested launch needs a deck download from MaMo before launching Forge.
    fn launch_deck_download_needed(launch: &PendingForgeLaunch) -> Option<String> {
        match launch {
            PendingForgeLaunch::Plain => None,
            PendingForgeLaunch::LocalDeckWithCuratedOpponent { .. } => None,
            PendingForgeLaunch::AccountDeck(deck) => Some(deck.deck_name.clone()),
            PendingForgeLaunch::Scenario { scenario_name, .. } => Some(scenario_name.clone()),
            PendingForgeLaunch::Deeplink(deeplink) => {
                let action = deeplink.action.as_str();
                if matches!(action, "launch-forge" | "launchforge" | "playtest") {
                    let deck_id = deeplink.deck_id.clone()
                        .or_else(|| crate::commands::get_parameter(&deeplink.params, "id"))
                        .or_else(|| crate::commands::get_parameter(&deeplink.params, "deck_id"))
                        .or_else(|| crate::commands::get_parameter(&deeplink.params, "deckId"));
                    let skip_download = crate::commands::get_parameter(&deeplink.params, "skip_download")
                        .map(|s| s == "true" || s == "1")
                        .unwrap_or(false);
                    if deck_id.is_some() && !skip_download {
                        Some("Deck".to_string())
                    } else {
                        None
                    }
                } else if action == "playtest-scenario" {
                    Some("Scenario Deck".to_string())
                } else {
                    None
                }
            }
        }
    }

    /// Prepare (download and save to disk) the deck for a launch upfront, so the .dck file is
    /// safely stored in Forge's deck folder even if an update check is prompted and cancelled.
    async fn prepare_launch_deck(launch: PendingForgeLaunch) -> Result<PendingForgeLaunch, String> {
        match launch {
            PendingForgeLaunch::AccountDeck(deck) => {
                let res = crate::deck::create_deck_from_mamo(&deck.deck_id).await.map_err(|e| format!("{e:#}"))?;
                if !res.success {
                    return Err(res.message);
                }
                if let Some(path) = res.deck_path {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        return Ok(PendingForgeLaunch::LocalDeckWithCuratedOpponent {
                            local_stem: stem.to_string(),
                        });
                    }
                }
                Ok(PendingForgeLaunch::AccountDeck(deck))
            }
            PendingForgeLaunch::Scenario { deck_id, scenario_id, scenario_name } => {
                let res = crate::deck::create_deck_and_scenario_for_forge(&deck_id, &scenario_id).await.map_err(|e| format!("{e:#}"))?;
                if !res.success {
                    return Err(res.message);
                }
                Ok(PendingForgeLaunch::Scenario { deck_id, scenario_id, scenario_name })
            }
            PendingForgeLaunch::Deeplink(mut deeplink) => {
                let action = deeplink.action.clone();
                if matches!(action.as_str(), "launch-forge" | "launchforge" | "playtest") {
                    let deck_id = deeplink.deck_id.clone()
                        .or_else(|| crate::commands::get_parameter(&deeplink.params, "id"))
                        .or_else(|| crate::commands::get_parameter(&deeplink.params, "deck_id"))
                        .or_else(|| crate::commands::get_parameter(&deeplink.params, "deckId"));
                    if let Some(id) = deck_id {
                        let res = crate::deck::create_deck_from_mamo(&id).await.map_err(|e| format!("{e:#}"))?;
                        if !res.success {
                            return Err(res.message);
                        }
                        if let Some(path) = res.deck_path {
                            let path_str = path.to_string_lossy().to_string();
                            deeplink.params.retain(|(k, _)| k != "skip_download" && k != "deck_path");
                            deeplink.params.push(("skip_download".to_string(), "true".to_string()));
                            deeplink.params.push(("deck_path".to_string(), path_str));
                        }
                    }
                } else if action == "playtest-scenario" {
                    let deck_id = deeplink.deck_id.clone()
                        .or_else(|| crate::commands::get_parameter(&deeplink.params, "deckId"))
                        .or_else(|| crate::commands::get_parameter(&deeplink.params, "deck_id"));
                    let scenario_id = crate::commands::get_parameter(&deeplink.params, "scenarioId")
                        .or_else(|| crate::commands::get_parameter(&deeplink.params, "scenario_id"));
                    if let (Some(d), Some(s)) = (deck_id, scenario_id) {
                        let res = crate::deck::create_deck_and_scenario_for_forge(&d, &s).await.map_err(|e| format!("{e:#}"))?;
                        if !res.success {
                            return Err(res.message);
                        }
                    }
                }
                Ok(PendingForgeLaunch::Deeplink(deeplink))
            }
            other => Ok(other),
        }
    }

    /// The MaMo deck id a launch downloads fresh anyway, so the outdated-decks prompt doesn't
    /// list it. Scenario launches write a separate scenario-ordered deck, so their regular deck
    /// can still be outdated and is not excluded.
    fn launch_downloads_deck_id(launch: &PendingForgeLaunch) -> Option<String> {
        match launch {
            PendingForgeLaunch::AccountDeck(deck) => Some(deck.deck_id.clone()),
            PendingForgeLaunch::Deeplink(deeplink) if Self::launch_deck_download_needed(launch).is_some() => {
                deeplink.deck_id.clone()
                    .or_else(|| crate::commands::get_parameter(&deeplink.params, "id"))
                    .or_else(|| crate::commands::get_parameter(&deeplink.params, "deck_id"))
                    .or_else(|| crate::commands::get_parameter(&deeplink.params, "deckId"))
            }
            _ => None,
        }
    }

    /// Request a Forge launch. When signed in to MaMo, first checks whether any decks already in
    /// Forge were edited on MaMo since they were downloaded and offers to refresh them; then
    /// continues with `continue_forge_launch`. Replays play back a recorded game, so they skip it.
    fn request_forge_launch(&mut self, launch: PendingForgeLaunch, ctx: &egui::Context) {
        let is_replay = matches!(&launch, PendingForgeLaunch::Deeplink(d) if matches!(d.action.as_str(), "replay-game" | "replaygame"));
        let config = self.settings.lock().unwrap().gamelog_config.clone();
        if is_replay || config.auth_token.is_none() {
            self.continue_forge_launch(launch, ctx);
            return;
        }

        let exclude_deck_id = Self::launch_downloads_deck_id(&launch);
        let result_rx = Arc::new(Mutex::new(None));
        let result_rx_bg = Arc::clone(&result_rx);
        let ctx_bg = ctx.clone();
        let runtime_handle = self.runtime_handle.clone();

        std::thread::spawn(move || {
            let res = runtime_handle.block_on(async {
                // Capped like the Forge update check, so a slow backend never holds up a launch
                tokio::select! {
                    res = crate::user_decks::find_decks_changed_since_download(&config, exclude_deck_id.as_deref()) => {
                        res.map_err(|e| format!("{e:#}"))
                    }
                    _ = tokio::time::sleep(tokio::time::Duration::from_secs(5)) => {
                        Err("Deck change check timed out".to_string())
                    }
                }
            });
            *result_rx_bg.lock().unwrap() = Some(res);
            ctx_bg.request_repaint();
        });

        self.prelaunch_update_dialog = Some(PreLaunchUpdateDialog {
            launch,
            state: PreLaunchUpdateState::CheckingDeckChanges {
                started_at: Instant::now(),
                result_rx,
            },
        });
        ctx.request_repaint();
    }

    /// Keeps Forge's copies of the user's MaMo decks current without waiting for a launch: on
    /// startup and every few minutes, re-downloads decks edited on MaMo since the Connector last
    /// wrote them. Only decks already in Forge's deck folder are touched (see
    /// `find_decks_changed_since_download`). A Forge that is already open keeps its in-memory copy
    /// until it is restarted.
    fn maybe_refresh_changed_decks(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        if !changed_decks_refresh_due(self.last_changed_decks_refresh, now)
            || self.changed_decks_refresh_running.load(Ordering::SeqCst)
            // The launch flow runs the same check itself; don't race it.
            || self.prelaunch_update_dialog.is_some()
        {
            return;
        }
        self.last_changed_decks_refresh = Some(now);

        let (enabled, config) = {
            let s = self.settings.lock().unwrap();
            (s.auto_update_mamo_decks, s.gamelog_config.clone())
        };
        if !enabled || config.auth_token.is_none() {
            return;
        }

        self.changed_decks_refresh_running.store(true, Ordering::SeqCst);
        let running = Arc::clone(&self.changed_decks_refresh_running);
        let refresh_requested = Arc::clone(&self.forge_local_decks_refresh_requested);
        let activity_log = Arc::clone(&self.activity_log);
        let runtime_handle = self.runtime_handle.clone();
        let ctx_bg = ctx.clone();

        std::thread::spawn(move || {
            runtime_handle.block_on(async {
                let decks = match crate::user_decks::find_decks_changed_since_download(&config, None).await {
                    Ok(decks) => decks,
                    Err(e) => {
                        // Offline or signed out: quietly try again next interval.
                        log::info!("Background changed-decks check skipped: {e:#}");
                        return;
                    }
                };
                for deck in decks {
                    let outcome = match crate::deck::create_deck_from_mamo(&deck.deck_id).await {
                        Ok(r) if r.success => Ok(()),
                        Ok(r) => Err(r.message),
                        Err(e) => Err(format!("{e:#}")),
                    };
                    if let Ok(mut log) = activity_log.lock() {
                        match outcome {
                            Ok(()) => log.log_success(format!(
                                "\u{1F504} Deck '{}' changed on MaMo — updated in Forge's deck folder",
                                deck.deck_name
                            )),
                            Err(e) => log.log_error(format!("Could not update deck '{}' from MaMo: {e}", deck.deck_name)),
                        }
                    }
                    refresh_requested.store(true, Ordering::Relaxed);
                }
            });
            running.store(false, Ordering::SeqCst);
            ctx_bg.request_repaint();
        });
    }

    /// Re-download the ticked decks from MaMo in the background, then continue the launch.
    fn start_updating_changed_decks(&mut self, launch: PendingForgeLaunch, decks: Vec<crate::gamelog::UserDeck>, ctx: &egui::Context) {
        let count = decks.len();
        if let Ok(mut log) = self.activity_log.lock() {
            log.log_info(format!("Updating {count} changed deck(s) from MaMo before launching Forge…"));
        }
        let result_rx = Arc::new(Mutex::new(None));
        let result_rx_bg = Arc::clone(&result_rx);
        let ctx_bg = ctx.clone();
        let runtime_handle = self.runtime_handle.clone();

        std::thread::spawn(move || {
            let results = runtime_handle.block_on(async {
                let mut results = Vec::with_capacity(decks.len());
                for deck in decks {
                    let outcome = match crate::deck::create_deck_from_mamo(&deck.deck_id).await {
                        Ok(r) if r.success => Ok(()),
                        Ok(r) => Err(r.message),
                        Err(e) => Err(format!("{e:#}")),
                    };
                    results.push((deck.deck_name, outcome));
                }
                results
            });
            *result_rx_bg.lock().unwrap() = Some(results);
            ctx_bg.request_repaint();
        });

        self.prelaunch_update_dialog = Some(PreLaunchUpdateDialog {
            launch,
            state: PreLaunchUpdateState::UpdatingDecks { count, result_rx },
        });
        ctx.request_repaint();
    }

    /// Continue a Forge launch after the changed-decks check: ensures the launch's own deck is
    /// downloaded upfront before any Forge update check.
    fn continue_forge_launch(&mut self, launch: PendingForgeLaunch, ctx: &egui::Context) {
        if let Some(deck_name) = Self::launch_deck_download_needed(&launch) {
            let result_rx = Arc::new(Mutex::new(None));
            let result_rx_bg = Arc::clone(&result_rx);
            let ctx_bg = ctx.clone();
            let launch_clone = launch.clone();
            let runtime_handle = self.runtime_handle.clone();

            if let Ok(mut log) = self.activity_log.lock() {
                log.log_info(format!("Downloading deck '{deck_name}' before launching Forge…"));
            }

            std::thread::spawn(move || {
                let res = runtime_handle.block_on(async {
                    Self::prepare_launch_deck(launch_clone).await
                });
                *result_rx_bg.lock().unwrap() = Some(res);
                ctx_bg.request_repaint();
            });

            self.prelaunch_update_dialog = Some(PreLaunchUpdateDialog {
                launch,
                state: PreLaunchUpdateState::PreparingDeck {
                    deck_name,
                    result_rx,
                },
            });
            ctx.request_repaint();
            return;
        }

        self.launch_forge_with_precheck(launch, ctx);
    }

    /// Perform pre-launch checks: Forge already running, Connector-managed, staged update, or update download in progress.
    fn launch_forge_with_precheck(&mut self, launch: PendingForgeLaunch, ctx: &egui::Context) {
        // If Forge is already open — or is currently starting up (monitoring active but window
        // not yet visible because the JVM hasn't finished booting) — prompt before spawning
        // a second instance. is_forge_window_open() alone isn't enough: the Java window can
        // take several seconds to appear, so during that gap the check returns false even
        // though Forge is already on its way up.
        let forge_starting = self.forge_monitoring_since.lock().unwrap().is_some();
        if forge_starting || crate::forge::is_forge_window_open() {
            self.prelaunch_update_dialog = Some(PreLaunchUpdateDialog {
                launch,
                state: PreLaunchUpdateState::AlreadyRunningPrompt,
            });
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            ctx.request_repaint();
            return;
        }

        // Only Connector-managed installs can be auto-checked & updated
        let forge_path = {
            let s = self.settings.lock().unwrap();
            s.forge_path.clone().unwrap_or_default()
        };
        if !is_connector_managed_forge(&forge_path, &forge_download_dir()) {
            self.execute_pending_forge_launch(launch, ctx);
            return;
        }

        // Check if an update is already staged and ready to install
        let staged = self.forge_update_check.lock().unwrap().staged.clone();
        if let Some(staged) = staged {
            self.prelaunch_update_dialog = Some(PreLaunchUpdateDialog {
                launch,
                state: PreLaunchUpdateState::Prompt {
                    asset: staged.asset,
                    is_staged: true,
                },
            });
            ctx.request_repaint();
            return;
        }

        // Check if an update download is ALREADY in progress (e.g. background auto-updater)
        let (is_downloading, downloading_asset) = {
            let s = self.forge_update_check.lock().unwrap();
            (s.busy && self.forge_update_progress.lock().unwrap().is_some(), s.downloading_asset.clone())
        };
        if is_downloading {
            if let Some(asset) = downloading_asset {
                self.prelaunch_update_dialog = Some(PreLaunchUpdateDialog {
                    launch,
                    state: PreLaunchUpdateState::Downloading {
                        asset,
                        progress: Arc::clone(&self.forge_update_progress),
                        cancelled: Arc::clone(&self.forge_update_cancelled),
                        result: Arc::new(Mutex::new(None)),
                    },
                });
                ctx.request_repaint();
                return;
            }
        }

        // Start background check with result_rx
        let result_rx = Arc::new(Mutex::new(None));
        let result_rx_bg = Arc::clone(&result_rx);
        let ctx_bg = ctx.clone();
        let runtime_handle = self.runtime_handle.clone();

        std::thread::spawn(move || {
            let res = runtime_handle.block_on(async {
                // Cap update check to 4 seconds so a slow network/GitHub doesn't hang launch
                tokio::select! {
                    res = check_forge_update_available() => res,
                    _ = tokio::time::sleep(tokio::time::Duration::from_secs(4)) => {
                        Err("Update check timed out".to_string())
                    }
                }
            });
            *result_rx_bg.lock().unwrap() = Some(res);
            ctx_bg.request_repaint();
        });

        self.prelaunch_update_dialog = Some(PreLaunchUpdateDialog {
            launch,
            state: PreLaunchUpdateState::Checking {
                started_at: Instant::now(),
                result_rx,
            },
        });
        ctx.request_repaint();
    }

    /// Execute the requested Forge launch directly
    fn execute_pending_forge_launch(&mut self, launch: PendingForgeLaunch, ctx: &egui::Context) {
        match launch {
            PendingForgeLaunch::Plain => {
                let result = launch_forge_from_settings(None, None);
                self.apply_forge_launch_result(result);
            }
            PendingForgeLaunch::AccountDeck(deck) => {
                self.launch_account_deck_async(deck, ctx);
            }
            PendingForgeLaunch::Scenario { deck_id, scenario_id, scenario_name } => {
                self.launch_scenario_async(deck_id, scenario_id, scenario_name, ctx);
            }
            PendingForgeLaunch::LocalDeckWithCuratedOpponent { local_stem } => {
                self.launch_local_deck_with_curated_opponent_async(local_stem, ctx);
            }
            PendingForgeLaunch::Deeplink(deeplink) => {
                self.process_deeplink_with_progress_direct(deeplink, ctx);
            }
        }
    }

    /// Render pre-launch Forge update confirmation modal
    fn render_prelaunch_update_dialog(&mut self, ctx: &egui::Context) {
        let Some(ref mut dialog) = self.prelaunch_update_dialog else { return; };
        
        let title = match &dialog.state {
            PreLaunchUpdateState::CheckingDeckChanges { .. } => "Checking Your Decks…",
            PreLaunchUpdateState::ChangedDecksPrompt { .. } => "🔄 Decks Changed on MaMo",
            PreLaunchUpdateState::UpdatingDecks { .. } => "📥 Updating Decks…",
            PreLaunchUpdateState::PreparingDeck { .. } => "📥 Preparing Deck…",
            PreLaunchUpdateState::AlreadyRunningPrompt => "🎮 Forge is Already Open",
            PreLaunchUpdateState::Checking { .. } => "Checking for Updates…",
            PreLaunchUpdateState::Prompt { is_staged: true, .. } => "✨ MaMo Forge Update Ready",
            PreLaunchUpdateState::Prompt { is_staged: false, .. } => "⬆ MaMo Forge Update Available",
            PreLaunchUpdateState::Downloading { .. } => "⏳ Updating MaMo Forge…",
            PreLaunchUpdateState::Finalizing { .. } => "⏳ Installing MaMo Forge Update…",
            PreLaunchUpdateState::Failed { .. } => "⚠ Update Failed",
        };

        let mut action_launch_anyway = false;
        let mut action_cancel = false;
        let mut action_start_download = false;
        let mut action_apply_staged = false;
        // Update Forge but don't launch it: the download keeps going in the background and
        // `finalize_staged_forge_update_if_ready` installs it once Forge is closed.
        let mut action_update_only = false;
        // Changed-decks step: continue the launch without (further) deck updates
        let mut action_skip_deck_updates = false;
        let mut action_update_decks = false;
        let mut toggled_deck: Option<usize> = None;

        // Gentle ~1.3 Hz pulse (0..=1) so the update prompt draws the eye without strobing.
        // Only the "update available/ready" prompt pulses; other states stay static.
        let is_update_prompt = matches!(dialog.state, PreLaunchUpdateState::Prompt { .. });
        let pulse = if is_update_prompt {
            ctx.request_repaint_after(std::time::Duration::from_millis(33));
            let t = ctx.input(|i| i.time) as f32;
            (t * std::f32::consts::TAU * 1.3).sin() * 0.5 + 0.5
        } else {
            0.0
        };
        let mut frame = egui::Frame::window(&ctx.style());
        if is_update_prompt {
            let glow = colors::PRIMARY_ACTION.gamma_multiply(0.35 + 0.65 * pulse);
            frame = frame.stroke(egui::Stroke::new(1.0 + 2.5 * pulse, glow));
        }

        egui::Window::new(title)
            .frame(frame)
            .collapsible(false)
            .resizable(false)
            .vscroll(true)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_min_width(400.0);
                match &dialog.state {
                    PreLaunchUpdateState::CheckingDeckChanges { .. } => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(egui::RichText::new("Checking whether your decks changed on MaMo since they were downloaded…").small());
                        });
                        ui.add_space(spacing::SPACE_14);
                        ui.horizontal(|ui| {
                            if ui.button("Cancel").clicked() {
                                action_cancel = true;
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.button("Skip Check").clicked() {
                                    action_skip_deck_updates = true;
                                }
                            });
                        });
                    }
                    PreLaunchUpdateState::ChangedDecksPrompt { decks, selected } => {
                        let selected_count = selected.iter().filter(|s| **s).count();
                        ui.label(
                            egui::RichText::new(if decks.len() == 1 {
                                "1 deck in Forge was changed on MaMo since it was last downloaded:".to_string()
                            } else {
                                format!("{} decks in Forge were changed on MaMo since they were last downloaded:", decks.len())
                            })
                            .strong(),
                        );
                        ui.add_space(spacing::SPACE_8);
                        egui::ScrollArea::vertical()
                            .max_height(240.0)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                for (i, deck) in decks.iter().enumerate() {
                                    ui.horizontal(|ui| {
                                        let mut checked = selected[i];
                                        if ui.checkbox(&mut checked, &deck.deck_name).changed() {
                                            toggled_deck = Some(i);
                                        }
                                        if let Some(edited) = deck.updated_at.as_deref().and_then(format_local_timestamp) {
                                            ui.label(
                                                egui::RichText::new(format!("edited {edited}"))
                                                    .small()
                                                    .color(egui::Color32::GRAY),
                                            );
                                        }
                                    });
                                }
                            });
                        ui.add_space(spacing::SPACE_12);
                        ui.label("Update the selected decks before starting Forge?");
                        ui.add_space(spacing::SPACE_16);
                        ui.horizontal(|ui| {
                            if ui.button("Cancel").clicked() {
                                action_cancel = true;
                            }
                            if ui.button("Launch Without Updating").clicked() {
                                action_skip_deck_updates = true;
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let label = if selected_count == 1 {
                                    "Update 1 Deck & Launch".to_string()
                                } else {
                                    format!("Update {selected_count} Decks & Launch")
                                };
                                if ui.add_enabled(
                                    selected_count > 0,
                                    egui::Button::new(egui::RichText::new(label).color(egui::Color32::WHITE).strong())
                                        .fill(colors::PRIMARY_ACTION),
                                ).clicked() {
                                    action_update_decks = true;
                                }
                            });
                        });
                    }
                    PreLaunchUpdateState::UpdatingDecks { count, .. } => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(egui::RichText::new(format!("Downloading {count} updated deck(s) from MaMo…")).small());
                        });
                        ui.add_space(spacing::SPACE_14);
                        ui.horizontal(|ui| {
                            if ui.button("Cancel").clicked() {
                                action_cancel = true;
                            }
                        });
                    }
                    PreLaunchUpdateState::PreparingDeck { deck_name, .. } => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(egui::RichText::new(format!("Downloading '{deck_name}' from MaMo…")).small());
                        });
                        ui.add_space(spacing::SPACE_14);
                        ui.horizontal(|ui| {
                            if ui.button("Cancel").clicked() {
                                action_cancel = true;
                            }
                        });
                    }
                    PreLaunchUpdateState::AlreadyRunningPrompt => {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("🎮").size(28.0));
                            ui.vertical(|ui| {
                                ui.label(egui::RichText::new("Forge is already running").strong());
                                match &dialog.launch {
                                    PendingForgeLaunch::AccountDeck(deck) => {
                                        ui.label(
                                            egui::RichText::new(format!("Deck: {}", deck.deck_name))
                                                .color(colors::INFO)
                                                .small(),
                                        );
                                    }
                                    PendingForgeLaunch::Scenario { scenario_name, .. } => {
                                        ui.label(
                                            egui::RichText::new(format!("Scenario: {}", scenario_name))
                                                .color(colors::INFO)
                                                .small(),
                                        );
                                    }
                                    PendingForgeLaunch::LocalDeckWithCuratedOpponent { local_stem } => {
                                        ui.label(
                                            egui::RichText::new(format!("Deck: {}", local_stem))
                                                .color(colors::INFO)
                                                .small(),
                                        );
                                    }
                                    _ => {}
                                }
                            });
                        });
                        ui.add_space(spacing::SPACE_12);
                        ui.label("A Forge window is already open. Would you like to start a new Forge instance?");
                        ui.add_space(spacing::SPACE_16);
                        ui.horizontal(|ui| {
                            if ui.button("Cancel").clicked() {
                                action_cancel = true;
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.add(
                                    egui::Button::new(egui::RichText::new("Start New Forge").color(egui::Color32::WHITE).strong())
                                        .fill(colors::PRIMARY_ACTION),
                                ).clicked() {
                                    action_launch_anyway = true;
                                }
                            });
                        });
                    }
                    PreLaunchUpdateState::Checking { .. } => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(egui::RichText::new("Checking if a newer Forge version is available…").small());
                        });
                        ui.add_space(spacing::SPACE_14);
                        ui.horizontal(|ui| {
                            if ui.button("Cancel").clicked() {
                                action_cancel = true;
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.button("Skip Check & Launch").clicked() {
                                    action_launch_anyway = true;
                                }
                            });
                        });
                    }
                    PreLaunchUpdateState::Prompt { asset, is_staged } => {
                        let is_staged = *is_staged;
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(if is_staged { "✨" } else { "⬆" }).size(28.0));
                            ui.vertical(|ui| {
                                if is_staged {
                                    ui.label(egui::RichText::new("A new MaMo Forge build is downloaded and ready to install.").strong());
                                } else {
                                    ui.label(egui::RichText::new("A new MaMo Forge build is available.").strong());
                                }
                                ui.label(
                                    egui::RichText::new(format!("Version: {}", asset.name))
                                        .color(colors::INFO)
                                        .small(),
                                );
                                if !asset.updated_at.is_empty() {
                                    ui.label(
                                        egui::RichText::new(format!("Released: {}", asset.updated_at))
                                            .color(egui::Color32::GRAY)
                                            .small(),
                                    );
                                }
                            });
                        });
                        ui.add_space(spacing::SPACE_12);
                        ui.label("Would you like to update before starting Forge?");
                        ui.add_space(spacing::SPACE_16);
                        ui.horizontal(|ui| {
                            if ui.button("Cancel").clicked() {
                                action_cancel = true;
                            }
                            if ui.button("Launch Without Updating").clicked() {
                                action_launch_anyway = true;
                            }
                            if ui
                                .button(if is_staged { "Install Only" } else { "Update Only" })
                                .on_hover_text("Get the new Forge version without starting Forge now")
                                .clicked()
                            {
                                action_update_only = true;
                                if !is_staged {
                                    action_start_download = true;
                                }
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let btn_text = if is_staged { "Install & Launch" } else { "Update & Launch" };
                                let btn_fill = colors::PRIMARY_ACTION.lerp_to_gamma(egui::Color32::from_rgb(90, 175, 255), pulse);
                                if ui.add(
                                    egui::Button::new(egui::RichText::new(btn_text).color(egui::Color32::WHITE).strong())
                                        .fill(btn_fill),
                                ).clicked() {
                                    if is_staged {
                                        action_apply_staged = true;
                                    } else {
                                        action_start_download = true;
                                    }
                                }
                            });
                        });
                    }
                    PreLaunchUpdateState::Downloading { progress, cancelled, .. } => {
                        let prog_guard = progress.lock().unwrap();
                        let (status_text, pct) = match prog_guard.as_ref() {
                            Some(p) => {
                                (p.status_text.clone(), p.fraction)
                            }
                            None => ("Starting download…".to_string(), 0.0),
                        };
                        drop(prog_guard);

                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(egui::RichText::new("Downloading Forge update…").strong());
                        });
                        ui.add_space(spacing::SPACE_8);
                        ui.add(egui::ProgressBar::new(pct).show_percentage());
                        ui.label(egui::RichText::new(status_text).small().color(egui::Color32::GRAY));
                        ui.add_space(spacing::SPACE_14);
                        ui.horizontal(|ui| {
                            if ui.button("Cancel").clicked() {
                                cancelled.store(true, Ordering::Relaxed);
                                action_cancel = true;
                            }
                            if ui
                                .button("Don't Launch")
                                .on_hover_text("Keep downloading in the background and install once Forge is closed, without starting Forge")
                                .clicked()
                            {
                                action_update_only = true;
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.button("Launch Current Version").clicked() {
                                    action_launch_anyway = true;
                                }
                            });
                        });
                    }
                    PreLaunchUpdateState::Finalizing { asset } => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(egui::RichText::new(format!("Installing {} — swapping Forge files into place…", asset.name)).small());
                        });
                        ui.add_space(spacing::SPACE_14);
                        ui.horizontal(|ui| {
                            if ui.button("Cancel").clicked() {
                                action_cancel = true;
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.button("Launch Current Version").clicked() {
                                    action_launch_anyway = true;
                                }
                            });
                        });
                    }
                    PreLaunchUpdateState::Failed { error, .. } => {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("✗").color(colors::ERROR).size(24.0));
                            ui.vertical(|ui| {
                                ui.label(egui::RichText::new("Failed to update MaMo Forge").strong());
                                ui.label(egui::RichText::new(error).small().color(colors::ERROR));
                            });
                        });
                        ui.add_space(spacing::SPACE_14);
                        ui.horizontal(|ui| {
                            if ui.button("Cancel").clicked() {
                                action_cancel = true;
                            }
                            if ui.button("Retry").clicked() {
                                action_start_download = true;
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.button("Launch Without Updating").clicked() {
                                    action_launch_anyway = true;
                                }
                            });
                        });
                    }
                }
            });

        if let Some(i) = toggled_deck {
            if let Some(PreLaunchUpdateDialog { state: PreLaunchUpdateState::ChangedDecksPrompt { selected, .. }, .. }) =
                self.prelaunch_update_dialog.as_mut()
            {
                if let Some(s) = selected.get_mut(i) {
                    *s = !*s;
                }
            }
        }

        if action_skip_deck_updates {
            if let Some(d) = self.prelaunch_update_dialog.take() {
                self.continue_forge_launch(d.launch, ctx);
            }
            return;
        }
        if action_update_decks {
            if let Some(d) = self.prelaunch_update_dialog.take() {
                if let PreLaunchUpdateState::ChangedDecksPrompt { decks, selected } = d.state {
                    let chosen: Vec<_> = decks
                        .into_iter()
                        .zip(selected)
                        .filter_map(|(deck, keep)| keep.then_some(deck))
                        .collect();
                    self.start_updating_changed_decks(d.launch, chosen, ctx);
                } else {
                    self.continue_forge_launch(d.launch, ctx);
                }
            }
            return;
        }

        if action_update_only && !action_start_download {
            self.close_prelaunch_dialog_update_only();
            return;
        }

        if action_cancel {
            if let Some(ref d) = self.prelaunch_update_dialog {
                if matches!(d.state, PreLaunchUpdateState::AlreadyRunningPrompt) {
                    if let Ok(mut log) = self.activity_log.lock() {
                        log.log_info("Forge launch cancelled — Forge is already open.");
                    }
                } else if matches!(d.state, PreLaunchUpdateState::PreparingDeck { .. }) {
                    if let Ok(mut log) = self.activity_log.lock() {
                        log.log_info("Forge launch cancelled while preparing deck.");
                    }
                } else {
                    if let Ok(mut log) = self.activity_log.lock() {
                        log.log_info("Forge launch cancelled by user.");
                    }
                }
            }
            self.prelaunch_update_dialog = None;
            *self.play_session.lock().unwrap() = PlaySession::Watching;
            *self.is_launching_selected_deck.lock().unwrap() = false;
        } else if action_launch_anyway {
            let launch = self.prelaunch_update_dialog.take().unwrap().launch;
            self.execute_pending_forge_launch(launch, ctx);
        } else if action_apply_staged {
            let dialog_data = self.prelaunch_update_dialog.take().unwrap();
            if let PreLaunchUpdateState::Prompt { asset, .. } = dialog_data.state {
                self.ensure_forge_finalize_started(ctx);
                self.prelaunch_update_dialog = Some(PreLaunchUpdateDialog {
                    launch: dialog_data.launch,
                    state: PreLaunchUpdateState::Finalizing { asset },
                });
                ctx.request_repaint();
            } else {
                self.execute_pending_forge_launch(dialog_data.launch, ctx);
            }
        } else if action_start_download {
            let (asset, launch) = match &self.prelaunch_update_dialog {
                Some(d) => match &d.state {
                    PreLaunchUpdateState::Prompt { asset, .. } | PreLaunchUpdateState::Failed { asset, .. } => (asset.clone(), d.launch.clone()),
                    _ => return,
                },
                None => return,
            };

            let is_busy = self.forge_update_check.lock().unwrap().busy;
            if is_busy {
                self.prelaunch_update_dialog = Some(PreLaunchUpdateDialog {
                    launch,
                    state: PreLaunchUpdateState::Downloading {
                        asset,
                        progress: Arc::clone(&self.forge_update_progress),
                        cancelled: Arc::clone(&self.forge_update_cancelled),
                        result: Arc::new(Mutex::new(None)),
                    },
                });
                if action_update_only {
                    self.close_prelaunch_dialog_update_only();
                }
                ctx.request_repaint();
                return;
            }

            let progress = Arc::clone(&self.forge_update_progress);
            let cancelled = Arc::clone(&self.forge_update_cancelled);
            let result: Arc<Mutex<Option<Result<std::path::PathBuf, String>>>> = Arc::new(Mutex::new(None));

            cancelled.store(false, Ordering::Relaxed);
            *progress.lock().unwrap() = Some(DownloadProgress::default());
            if let Ok(mut s) = self.forge_update_check.lock() {
                s.busy = true;
                s.downloading_asset = Some(asset.clone());
            }

            let progress_bg = Arc::clone(&progress);
            let cancelled_bg = Arc::clone(&cancelled);
            let result_bg = Arc::clone(&result);
            let ctx_bg = ctx.clone();
            let forge_update_check = Arc::clone(&self.forge_update_check);
            let downloaded_asset = asset.clone();
            let runtime_handle = self.runtime_handle.clone();

            std::thread::spawn(move || {
                let dest_dir = forge_download_dir();
                let ctx_callback = ctx_bg.clone();
                let progress_cb = Arc::clone(&progress_bg);
                let outcome = runtime_handle.block_on(async {
                    crate::download::download_forge_update_staged(
                        &dest_dir,
                        move |update| {
                            if let Ok(mut guard) = progress_cb.lock() {
                                let entry = guard.get_or_insert_with(DownloadProgress::default);
                                let (text, fraction) = format_download_update(&update);
                                entry.bytes_done = update.bytes_done;
                                entry.total_bytes = update.total_bytes;
                                entry.files_done = update.files_done;
                                entry.total_files = update.total_files;
                                entry.stage = Some(update.stage);
                                entry.fraction = fraction;
                                entry.status_text = text;
                            }
                            ctx_callback.request_repaint();
                        },
                        cancelled_bg,
                    )
                    .await
                });

                match outcome {
                    Ok((staged_path, _)) => {
                        if let Ok(mut s) = forge_update_check.lock() {
                            s.staged = Some(StagedForgeUpdate { staged_path: staged_path.clone(), asset: downloaded_asset });
                            s.busy = false;
                            s.downloading_asset = None;
                        }
                        *progress_bg.lock().unwrap() = None;
                        *result_bg.lock().unwrap() = Some(Ok(staged_path));
                    }
                    Err(e) if is_cancelled(&e) => {
                        if let Ok(mut s) = forge_update_check.lock() {
                            s.busy = false;
                            s.downloading_asset = None;
                        }
                        *progress_bg.lock().unwrap() = None;
                        *result_bg.lock().unwrap() = Some(Err("cancelled".to_string()));
                    }
                    Err(e) => {
                        let err_msg = format!("{e:#}");
                        log::error!("Pre-launch Forge update download failed: {err_msg}");
                        if let Ok(mut guard) = progress_bg.lock() {
                            if let Some(ref mut prog) = *guard {
                                prog.finished = true;
                                prog.error = Some(err_msg.clone());
                            }
                        }
                        if let Ok(mut s) = forge_update_check.lock() {
                            s.busy = false;
                            s.downloading_asset = None;
                        }
                        *result_bg.lock().unwrap() = Some(Err(err_msg));
                    }
                }
                ctx_bg.request_repaint();
            });

            self.prelaunch_update_dialog = Some(PreLaunchUpdateDialog {
                launch,
                state: PreLaunchUpdateState::Downloading {
                    asset,
                    progress,
                    cancelled,
                    result,
                },
            });
            if action_update_only {
                self.close_prelaunch_dialog_update_only();
            }
            ctx.request_repaint();
        }
    }

    // ==================== Home Tab ====================

    /// Modal shown after a bulk deck import (e.g. "Sync All via Connector"): says what happened
    /// and that the user should switch back to the MaMo website. It stays open on every tab until
    /// dismissed, so a sync that finishes while the window is minimized is not missed.
    fn render_deck_sync_dialog(&mut self, ctx: &egui::Context) {
        let notice = self.deck_sync_notice.lock().unwrap().clone();
        let Some((message, success)) = notice else { return };

        let mut dismiss = false;
        let mut open_website = false;
        egui::Window::new(if success { "✅ Deck sync finished" } else { "⚠ Deck sync finished with problems" })
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_min_width(420.0);
                ui.label(egui::RichText::new(&message).small());
                ui.add_space(spacing::SPACE_10);
                ui.label(
                    egui::RichText::new(if success {
                        "Switch back to the MaMo website to see your decks. The page reloads its \
                         deck list when you return to it (or use Refresh there)."
                    } else {
                        "Some decks were not added to MaMo (see above). Fix that, then run the \
                         sync again from the MaMo website."
                    })
                    .strong(),
                );
                ui.add_space(spacing::SPACE_14);
                ui.horizontal(|ui| {
                    if ui.button("Open MaMo website").clicked() {
                        open_website = true;
                    }
                    if ui.button("Dismiss").clicked() {
                        dismiss = true;
                    }
                });
            });

        if open_website {
            let url = format!("{}/ListOfDecks", MAMO_WEBSITE_URL);
            let _ = std::process::Command::new("cmd").args(["/c", "start", &url]).spawn();
            dismiss = true;
        }
        if dismiss {
            *self.deck_sync_notice.lock().unwrap() = None;
        }
    }

    fn render_confirm_dialog(&mut self, ctx: &egui::Context) {
        let action = match &self.confirm_action {
            Some(a) => a.clone(),
            None => return,
        };
        let (title, body, confirm_label, confirm_color) = match action {
            ConfirmAction::ResetFirstRun => (
                "Reset to First Run?",
                "This will:\n• Delete all settings (Forge path, auth token, saved links)\n• Show the setup wizard immediately\n\nThe mamoConnector:// URL scheme stays registered so deeplinks keep working.",
                "Reset",
                egui::Color32::from_rgb(230, 130, 0),
            ),
            ConfirmAction::Uninstall => (
                "Uninstall MaMo Connector?",
                "This will:\n• De-register the mamoConnector:// URL scheme\n• Delete all settings and data\n• Delete the application executable\n\nThis cannot be undone.",
                "Uninstall",
                colors::ERROR,
            ),
            ConfirmAction::LaunchWithoutDeck => (
                "Launch Forge without a deck?",
                "No deck is picked in \"Your decks\" above. Forge will open with nothing preloaded — you'll need to pick a deck yourself once it's running.\n\nPick a deck from the dropdown first if that's not what you meant to do.",
                "Launch Anyway",
                colors::PRIMARY_ACTION,
            ),
            ConfirmAction::CloseWhileForgeRunning => (
                "Close MaMo Connector while Forge is running?",
                "Forge is still open. Closing the Connector may close Forge too, and the game you're playing won't be uploaded to MaMo.\n\nFinish your game and close Forge first if you want it analysed.",
                "Close Anyway",
                colors::ERROR,
            ),
        };

        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .vscroll(true)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_min_width(340.0);
                ui.label(egui::RichText::new(body).color(egui::Color32::from_rgb(60, 60, 60)));
                ui.add_space(spacing::SPACE_16);
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        self.confirm_action = None;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(
                            egui::Button::new(egui::RichText::new(confirm_label).color(egui::Color32::WHITE))
                                .fill(confirm_color),
                        ).clicked() {
                            let action = self.confirm_action.take().unwrap();
                            match action {
                                ConfirmAction::ResetFirstRun => self.do_reset(),
                                ConfirmAction::Uninstall => self.do_uninstall(ctx),
                                ConfirmAction::LaunchWithoutDeck => {
                                    self.request_forge_launch(PendingForgeLaunch::Plain, ctx);
                                }
                                ConfirmAction::CloseWhileForgeRunning => {
                                    self.close_confirmed = true;
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                }
                            }
                        }
                    });
                });
            });
    }

    fn do_reset(&mut self) {
        use crate::settings::get_settings_dir;

        // Do NOT unregister the URL scheme — the connector is still running and deeplinks
        // must keep working so new playtest requests trigger the setup wizard.
        // Only do_uninstall() removes the OS registration.

        if let Ok(dir) = get_settings_dir() {
            let _ = std::fs::remove_dir_all(&dir);
        }

        // Reset in-memory state so the wizard shows immediately
        *self.settings.lock().unwrap() = crate::settings::Settings::default();
        {
            let mut ss = self.settings_state.lock().unwrap();
            ss.forge_path_input = String::new();
            ss.forge_path_valid = false;
            ss.auth_token_input = String::new();
            ss.status_message = Some("Reset complete. Setup wizard will appear on next launch.".to_string());
        }
        self.wizard = SetupWizardState::default();
        self.show_setup_wizard = true;
    }

    fn do_uninstall(&mut self, ctx: &egui::Context) {
        use crate::registration::unregister;
        use crate::settings::get_settings_dir;

        let _ = unregister(crate::SCHEME);

        if let Ok(dir) = get_settings_dir() {
            let _ = std::fs::remove_dir_all(&dir);
        }
        // The locally installed print tool (scripts + Python venv) lives outside the settings dir.
        if let Some(dir) = crate::proxy_setup::default_install_dir() {
            let _ = std::fs::remove_dir_all(&dir);
        }

        // Self-delete: spawn a script that waits for this process to exit, then deletes the exe
        #[cfg(windows)]
        {
            if let Ok(exe) = std::env::current_exe() {
                let exe_str = exe.to_string_lossy();
                let bat = format!(
                    "@echo off\r\nping -n 3 127.0.0.1 >nul\r\ndel /f /q \"{exe_str}\"\r\ndel /f /q \"%~f0\"\r\n"
                );
                let bat_path = std::env::temp_dir().join("mamo_uninstall.bat");
                if std::fs::write(&bat_path, bat).is_ok() {
                    let _ = std::process::Command::new("cmd")
                        .args(["/c", "start", "/min", &bat_path.to_string_lossy()])
                        .spawn();
                }
            }
        }

        self.close_confirmed = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// Start (or restart) the MaMo Forge portable-bundle download (JAR + `res/`) in the
    /// background, wiring up the wizard's progress state. Shared by the Welcome step's
    /// auto-start and the DownloadForge screen's manual "Download"/"Re-download" buttons.
    fn start_forge_download(&mut self, ctx: &egui::Context) {
        let forge_dir = forge_download_dir();

        let progress_arc: Arc<Mutex<DownloadProgress>> = Arc::new(Mutex::new(DownloadProgress::default()));
        let result_arc: Arc<Mutex<Option<DownloadResult>>> = Arc::new(Mutex::new(None));
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));

        self.wizard.download_progress = Some(Arc::clone(&progress_arc));
        self.wizard.download_result = Some(Arc::clone(&result_arc));
        self.wizard.download_cancelled = Some(Arc::clone(&cancelled));

        let ctx_progress = ctx.clone();
        let ctx_end = ctx.clone();
        let progress_bg = Arc::clone(&progress_arc);
        let result_bg = Arc::clone(&result_arc);
        let cancelled_bg = Arc::clone(&cancelled);
        let runtime_handle = self.runtime_handle.clone();

        std::thread::spawn(move || {
            let outcome = runtime_handle.block_on(async {
                crate::download::download_forge_portable(
                    &forge_dir,
                    move |update| {
                        if let Ok(mut p) = progress_bg.lock() {
                            let (text, fraction) = format_download_update(&update);
                            p.bytes_done = update.bytes_done;
                            p.total_bytes = update.total_bytes;
                            p.files_done = update.files_done;
                            p.total_files = update.total_files;
                            p.stage = Some(update.stage);
                            p.fraction = fraction;
                            p.status_text = text;
                        }
                        ctx_progress.request_repaint();
                    },
                    cancelled_bg,
                )
                .await
            });

            let terminal = match outcome {
                Ok(jar_path) => {
                    let dir = jar_path
                        .parent()
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_default();
                    DownloadResult::Success { jar_dir: dir }
                }
                Err(e) if is_cancelled(&e) => DownloadResult::Cancelled,
                Err(e) => DownloadResult::Failed(format!("{e:#}")),
            };
            *result_bg.lock().unwrap() = Some(terminal);
            ctx_end.request_repaint();
        });
    }

    /// Triggers an on-demand download of the latest MaMo Connector release in the background.
    fn trigger_connector_update_download(&mut self, ctx: &egui::Context) {
        let asset = {
            let mut s = self.update_check.lock().unwrap();
            if s.is_downloading {
                return;
            }
            s.is_downloading = true;
            s.error = None;
            s.asset.clone()
        };

        let Some(asset) = asset else {
            if let Ok(mut s) = self.update_check.lock() {
                s.is_downloading = false;
                s.error = Some("No update asset metadata found".to_string());
            }
            return;
        };

        self.connector_update_cancelled.store(false, Ordering::Relaxed);
        *self.connector_update_progress.lock().unwrap() = Some(DownloadProgress::default());

        let update_check_bg = Arc::clone(&self.update_check);
        let progress_bg = Arc::clone(&self.connector_update_progress);
        let cancelled_bg = Arc::clone(&self.connector_update_cancelled);
        let ctx_progress = ctx.clone();
        let runtime_handle = self.runtime_handle.clone();

        std::thread::spawn(move || {
            runtime_handle.block_on(async {
                let progress_cb = Arc::clone(&progress_bg);
                let ctx_cb = ctx_progress.clone();
                let outcome = crate::download::download_connector_update_staged(
                    &asset,
                    move |update| {
                        if let Ok(mut guard) = progress_cb.lock() {
                            let entry = guard.get_or_insert_with(DownloadProgress::default);
                            let (text, fraction) = format_download_update(&update);
                            entry.bytes_done = update.bytes_done;
                            entry.total_bytes = update.total_bytes;
                            entry.files_done = update.files_done;
                            entry.total_files = update.total_files;
                            entry.stage = Some(update.stage);
                            entry.fraction = fraction;
                            entry.status_text = text;
                        }
                        ctx_cb.request_repaint();
                    },
                    cancelled_bg,
                )
                .await;

                match outcome {
                    Ok(staged_path) => {
                        log::info!("MaMo Connector update downloaded to {:?}", staged_path);
                        if let Ok(mut s) = update_check_bg.lock() {
                            s.staged_path = Some(staged_path);
                            s.is_downloading = false;
                            s.error = None;
                        }
                        *progress_bg.lock().unwrap() = None;
                    }
                    Err(e) if is_cancelled(&e) => {
                        log::info!("MaMo Connector update download cancelled");
                        if let Ok(mut s) = update_check_bg.lock() {
                            s.is_downloading = false;
                        }
                        *progress_bg.lock().unwrap() = None;
                    }
                    Err(e) => {
                        let err_msg = format!("{e:#}");
                        log::error!("Failed to download MaMo Connector update: {err_msg}");
                        if let Ok(mut s) = update_check_bg.lock() {
                            s.is_downloading = false;
                            s.error = Some(err_msg);
                        }
                        *progress_bg.lock().unwrap() = None;
                    }
                }
                ctx_progress.request_repaint();
            });
        });
    }

    /// "Check now" — runs the same check-and-auto-download `LauncherApp::new`'s 5s-after-startup
    /// timer already runs, on demand. Guarded by `busy` so a click while one's already in
    /// flight (background or otherwise) doesn't start a second, redundant fetch.
    /// `user_initiated` is false for the 4-hourly background poll, which leaves a dismissed
    /// error banner dismissed.
    fn trigger_forge_update_check(&mut self, ctx: &egui::Context, user_initiated: bool) {
        {
            let mut s = self.forge_update_check.lock().unwrap();
            if s.busy {
                return;
            }
            s.busy = true;
            if user_initiated {
                s.dismissed = false;
            }
        }
        *self.forge_update_progress.lock().unwrap() = None;
        let forge_update_check = Arc::clone(&self.forge_update_check);
        let forge_update_progress = Arc::clone(&self.forge_update_progress);
        let cancelled = Arc::clone(&self.forge_update_cancelled);
        let ctx = ctx.clone();
        let runtime_handle = self.runtime_handle.clone();
        std::thread::spawn(move || {
            runtime_handle.block_on(run_forge_update_check_and_download(
                forge_update_check,
                forge_update_progress,
                cancelled,
                ctx,
            ));
        });
    }

    /// "Set up proxy printing": installs the bundled print tool, a private Python venv and its
    /// packages (and Python itself via winget when missing). Runs on a plain thread — it only
    /// shells out and writes files, so no async runtime is needed.
    fn trigger_print_setup(&mut self, ctx: &egui::Context) {
        {
            let mut s = self.print_setup.lock().unwrap();
            if s.busy {
                return;
            }
            s.busy = true;
            s.error = None;
            s.message = Some("Starting…".to_string());
        }
        let state = Arc::clone(&self.print_setup);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let progress_state = Arc::clone(&state);
            let progress_ctx = ctx.clone();
            let progress = move |msg: &str| {
                if let Ok(mut s) = progress_state.lock() {
                    s.message = Some(msg.to_string());
                }
                progress_ctx.request_repaint();
            };
            let result = crate::proxy_setup::setup(&progress, true);
            if let Ok(mut s) = state.lock() {
                s.busy = false;
                match result {
                    Ok(outcome) => {
                        s.ready = true;
                        s.message = Some(outcome.message);
                    }
                    Err(e) => {
                        log::error!("Proxy printing setup failed: {e:#}");
                        s.ready = crate::proxy_setup::is_ready();
                        s.message = None;
                        s.error = Some(format!("{e:#}"));
                    }
                }
            }
            ctx.request_repaint();
        });
    }

    /// MaMo Connector release check — the Setup tab's "Check now" (`user_initiated`) and the
    /// 4-hourly background poll. A background check only logs a failure (no error banner while
    /// offline) and re-shows a dismissed banner only for a version it hasn't announced yet.
    fn trigger_connector_update_check(&mut self, ctx: &egui::Context, user_initiated: bool) {
        {
            let mut s = self.update_check.lock().unwrap();
            if s.busy || s.is_downloading {
                return;
            }
            s.busy = true;
            s.error = None;
        }
        let update_check = Arc::clone(&self.update_check);
        let ctx = ctx.clone();
        let runtime_handle = self.runtime_handle.clone();
        std::thread::spawn(move || {
            runtime_handle.block_on(async {
                match crate::download::resolve_connector_release_asset().await {
                    Ok(asset) => {
                        let is_newer = is_newer_version(&asset.version, env!("CARGO_PKG_VERSION"));
                        if let Ok(mut s) = update_check.lock() {
                            s.busy = false;
                            if is_newer {
                                let already_downloaded = crate::download::find_already_downloaded_connector_update(
                                    &crate::download::connector_updates_dir(),
                                    &asset,
                                );
                                if already_downloaded.is_some() {
                                    s.staged_path = already_downloaded;
                                }
                                if user_initiated || s.available_version.as_deref() != Some(asset.version.as_str()) {
                                    s.dismissed = false;
                                }
                                s.available_version = Some(asset.version.clone());
                                s.asset = Some(asset);
                            } else {
                                s.available_version = None;
                                s.asset = None;
                            }
                        }
                    }
                    Err(e) => {
                        log::warn!("Connector update check failed: {e}");
                        if let Ok(mut s) = update_check.lock() {
                            s.busy = false;
                            if user_initiated {
                                s.error = Some(e.to_string());
                            }
                        }
                    }
                }
                ctx.request_repaint();
            });
        });
    }

    /// Method-call convenience wrapper around the free function of the same name (see its doc)
    /// — split out as a free function so it can be called while another field of `self` (e.g.
    /// `prelaunch_update_dialog`) is already mutably borrowed.
    fn ensure_forge_finalize_started(&self, ctx: &egui::Context) {
        ensure_forge_finalize_started(&self.forge_update_check, &self.forge_finalize_result, ctx);
    }

    /// "Update Only" in the pre-launch dialog: drop the pending launch but leave the update to
    /// the background path. A download already running (the dialog's own thread or the
    /// automatic one) keeps writing `forge_update_check.staged`, and
    /// `finalize_staged_forge_update_if_ready` installs it once the dialog is gone and Forge is
    /// closed. Nothing else reads the dialog's `result` slot, so dropping it here is safe.
    fn close_prelaunch_dialog_update_only(&mut self) {
        self.prelaunch_update_dialog = None;
        if let Ok(mut s) = self.play_session.lock() {
            *s = PlaySession::Watching;
        }
        if let Ok(mut l) = self.is_launching_selected_deck.lock() {
            *l = false;
        }
        let msg = if crate::forge::is_forge_window_open() {
            "Updating MaMo Forge without launching it — the update installs once Forge is closed."
        } else {
            "Updating MaMo Forge without launching it."
        };
        if let Ok(mut log) = self.activity_log.lock() {
            log.log_info(msg);
        }
    }

    /// What currently stops an update from being installed (see `UpdateBlockers`).
    fn update_blockers(&self) -> UpdateBlockers {
        let session_active = matches!(
            *self.play_session.lock().unwrap(),
            PlaySession::Launching | PlaySession::Playing | PlaySession::Scanning | PlaySession::Uploading
        );
        let forge = self.forge_update_check.lock().unwrap().clone();
        let connector_downloading = self.update_check.lock().unwrap().is_downloading;
        UpdateBlockers {
            forge_window_open: crate::forge::is_forge_window_open(),
            simulation_running: crate::slot_experiment::RUNNING.load(Ordering::Relaxed),
            session_active: session_active || self.forge_monitoring_since.lock().unwrap().is_some(),
            other_work: self.prelaunch_update_dialog.is_some()
                || self.show_setup_wizard
                || forge.busy
                || forge.finalizing
                || connector_downloading,
        }
    }

    /// Every `UPDATE_POLL_SECS` (first shortly after start-up): looks for a new Connector release
    /// and, for a Connector-managed Forge, a new MaMo Forge build. A Forge update found is
    /// downloaded right away (see `run_forge_update_check_and_download`); installing either one
    /// waits for an idle moment and, unless `auto_install_updates` is on, for a click.
    fn poll_for_updates(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        if now < self.next_update_poll {
            return;
        }
        self.next_update_poll = now + std::time::Duration::from_secs(UPDATE_POLL_SECS);

        let connector_staged = self.update_check.lock().unwrap().staged_path.is_some();
        if !connector_staged {
            self.trigger_connector_update_check(ctx, false);
        }

        let forge_path = self.settings.lock().unwrap().forge_path.clone().unwrap_or_default();
        let forge_pending = {
            let s = self.forge_update_check.lock().unwrap();
            // A staged build isn't installed yet, so a check would find it "missing" again
            // and download it a second time.
            s.staged.is_some() || s.finalizing
        };
        if is_connector_managed_forge(&forge_path, &forge_download_dir())
            && !forge_pending
            && self.prelaunch_update_dialog.is_none()
        {
            self.trigger_forge_update_check(ctx, false);
        }
    }

    /// With `auto_install_updates` on: downloads a newly found Connector release and, once it is
    /// downloaded and nothing is running (`UpdateBlockers::can_install`), restarts into it.
    fn apply_connector_update_if_idle(&mut self, ctx: &egui::Context) {
        if !self.settings.lock().unwrap().auto_install_updates {
            return;
        }
        let (available, staged, downloading, busy, has_error) = {
            let s = self.update_check.lock().unwrap();
            (s.available_version.clone(), s.staged_path.clone(), s.is_downloading, s.busy, s.error.is_some())
        };
        let Some(version) = available else { return };
        if downloading || busy {
            return;
        }
        let Some(staged) = staged else {
            // A failed download leaves `error` set; the next poll clears it and retries.
            if !has_error {
                self.trigger_connector_update_download(ctx);
            }
            return;
        };
        if !self.update_blockers().can_install() {
            return;
        }
        log::info!("Installing MaMo Connector v{version} automatically and restarting");
        if let Ok(mut log) = self.activity_log.lock() {
            log.log_info(format!("Installing MaMo Connector v{version} — restarting…"));
        }
        if let Err(e) = crate::download::apply_connector_update_and_restart(&staged) {
            log::error!("Failed to restart and apply update: {e}");
            if let Ok(mut s) = self.update_check.lock() {
                s.error = Some(format!("Restart failed: {e}"));
            }
        }
    }

    /// Swaps a fully-downloaded, staged MaMo Forge update into place the moment Forge is
    /// confirmed not running — called from the same 500ms tick `check_pending_commands` already
    /// runs on. Unlike the old click-triggered `start_forge_update` this replaced, downloading
    /// happens automatically the moment an update is detected (`run_forge_update_check_and_download`).
    /// Backs off entirely while the pre-launch dialog is open: that dialog owns the finalize (and
    /// polls `forge_finalize_result` itself) whenever the user is actively launching into a deck,
    /// so only one watcher is ever reading that shared slot at a time.
    fn finalize_staged_forge_update_if_ready(&mut self, ctx: &egui::Context) {
        if self.prelaunch_update_dialog.is_some() {
            return;
        }
        {
            let s = self.forge_update_check.lock().unwrap();
            if s.staged.is_none() {
                return;
            }
            // Ask mode: wait for the banner's "Install now" click. A finalize already in flight
            // still gets its result collected below.
            let auto = self.settings.lock().unwrap().auto_install_updates;
            if !auto && !s.install_approved && !s.finalizing {
                return;
            }
        }
        if crate::forge::is_forge_window_open() || crate::slot_experiment::RUNNING.load(Ordering::Relaxed) {
            return; // Forge (or a headless simulation) is using the jar — try again next tick
        }

        self.ensure_forge_finalize_started(ctx);

        if let Some((asset, outcome)) = self.forge_finalize_result.lock().unwrap().take() {
            match outcome {
                Ok(()) => {
                    if let Ok(mut log) = self.activity_log.lock() {
                        log.log_success(forge_update_success_message(&asset));
                    }
                }
                Err(e) => {
                    if let Ok(mut log) = self.activity_log.lock() {
                        log.log_error(format!("Failed to install downloaded MaMo Forge update: {e}"));
                    }
                }
            }
        }
    }

    fn render_setup_wizard(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(spacing::SPACE_20);

            match self.wizard.step.clone() {
                // ── Step 1: Welcome ───────────────────────────────────────────
                WizardStep::Welcome => {
                    ui.label(egui::RichText::new("🔌").size(48.0));
                    ui.add_space(spacing::SPACE_8);
                    ui.label(egui::RichText::new("Welcome to MaMo Connector").size(22.0).strong());
                    ui.add_space(spacing::SPACE_12);
                    ui.label(
                        egui::RichText::new(
                            "Before you can playtest in Forge, we need to find your\n\
                             Forge MTG installation. This only takes a moment."
                        )
                        .color(colors::NEUTRAL),
                    );
                    ui.add_space(spacing::SPACE_24);
                    if ui.add(egui::Button::new(
                        egui::RichText::new("Get Started →").size(16.0)
                    ).min_size(egui::vec2(160.0, 36.0))).clicked() {
                        self.wizard.step = WizardStep::ConnectAccount;
                    }
                }

                // ── Step 1a: Connect MaMo account ────────────────────────────
                WizardStep::ConnectAccount => {
                    ui.set_max_width(420.0);
                    ui.label(egui::RichText::new("🔗").size(40.0));
                    ui.add_space(spacing::SPACE_8);
                    ui.label(egui::RichText::new("Connect your MaMo account").size(20.0).strong());
                    ui.add_space(spacing::SPACE_8);
                    ui.label(
                        egui::RichText::new(
                            "So your game logs upload automatically and your MaMo decks show \
                             up in Play. You can also do this later from the Setup tab."
                        )
                        .color(colors::NEUTRAL),
                    );
                    ui.add_space(spacing::SPACE_16);

                    self.render_mamo_account_section(ui, ctx);

                    ui.add_space(spacing::SPACE_16);
                    let has_token = !self.settings_state.lock().unwrap().auth_token_input.is_empty();
                    if ui.add(egui::Button::new(
                        egui::RichText::new(if has_token { "Continue →" } else { "Continue without connecting →" }).size(15.0)
                    ).min_size(egui::vec2(160.0, 32.0))).clicked() {
                        self.wizard.step = WizardStep::DownloadForge;
                        // Combine setup into one flow: start fetching MaMo Forge immediately
                        // instead of waiting for a second, separate button click — unless it's
                        // already cached from a previous run (e.g. after Reset to First Run).
                        if !forge_jar_already_downloaded() {
                            self.start_forge_download(ctx);
                        }
                    }
                }

                // ── Step 1b: Download MaMo Forge ─────────────────────────────
                WizardStep::DownloadForge => {
                    ui.set_max_width(500.0);
                    ui.label(egui::RichText::new("⬇ Download MaMo Forge").size(20.0).strong());
                    ui.add_space(spacing::SPACE_4);
                    ui.add(egui::Label::new(
                        egui::RichText::new(
                            "MaMo uses a custom Forge build with replay recording, \
                             commander simulation, and MaMo integration. \
                             Download it automatically (~400 MB)."
                        )
                        .color(colors::NEUTRAL),
                    ).wrap());
                    ui.add_space(spacing::SPACE_16);

                    // Read current progress state
                    let (prog_fraction, prog_text, prog_finished, prog_error) = self
                        .wizard
                        .download_progress
                        .as_ref()
                        .and_then(|a| a.try_lock().ok())
                        .map(|p| (p.fraction, p.status_text.clone(), p.finished, p.error.clone()))
                        .unwrap_or_default();

                    let is_downloading = self.wizard.download_progress.is_some() && !prog_finished;

                    if is_downloading {
                        // ── Downloading / Extracting ──────────────────────────
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(egui::RichText::new(&prog_text).color(colors::INFO).strong());
                        });
                        ui.add_space(spacing::SPACE_6);
                        if prog_fraction > 0.0 {
                            ui.add(
                                egui::ProgressBar::new(prog_fraction)
                                    .show_percentage()
                                    .desired_width(380.0),
                            );
                        } else {
                            ui.add(egui::ProgressBar::new(0.0).animate(true).desired_width(380.0));
                        }
                    } else {
                        // ── Idle / error / already downloaded ────────────────
                        let forge_dir = forge_download_dir();

                        if forge_jar_already_downloaded() && prog_error.is_none() {
                            // Already downloaded — offer to reuse or re-download
                            ui.label(
                                egui::RichText::new("✓ MaMo Forge already downloaded")
                                    .color(colors::SUCCESS)
                                    .strong(),
                            );
                            ui.add_space(spacing::SPACE_10);
                            ui.horizontal(|ui| {
                                if ui.add(
                                    egui::Button::new(egui::RichText::new("Use Existing →").strong())
                                        .min_size(egui::vec2(130.0, 30.0)),
                                ).clicked() {
                                    let s = forge_dir.to_string_lossy().to_string();
                                    self.wizard.forge_path_valid = validate_forge_path(&s);
                                    self.wizard.forge_path_input = s;
                                    self.wizard.step = WizardStep::ConfigureForge;
                                }
                                if ui.button("Re-download").clicked() {
                                    self.start_forge_download(ctx);
                                }
                            });
                            ui.add_space(spacing::SPACE_6);
                        } else {
                            // Show any previous error
                            if let Some(ref err) = prog_error {
                                ui.label(
                                    egui::RichText::new(format!("✗ {err}"))
                                        .color(colors::ERROR)
                                        .small(),
                                );
                                ui.add_space(spacing::SPACE_6);
                            }

                            if ui.add(
                                egui::Button::new(egui::RichText::new("⬇ Download MaMo Forge").size(15.0))
                                    .min_size(egui::vec2(210.0, 36.0)),
                            ).clicked() {
                                self.start_forge_download(ctx);
                            }
                        }
                    }
                }

                // ── Step 2: Configure Forge path ─────────────────────────────
                WizardStep::ConfigureForge => {
                    ui.label(egui::RichText::new("🎮 Configure Forge").size(20.0).strong());
                    ui.add_space(spacing::SPACE_4);
                    ui.label(
                        egui::RichText::new("Point MaMo Connector to your Forge installation.")
                            .color(colors::NEUTRAL),
                    );
                    ui.add_space(spacing::SPACE_16);

                    // Path input row
                    ui.horizontal(|ui| {
                        let mut path = self.wizard.forge_path_input.clone();
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut path)
                                .desired_width(380.0)
                                .hint_text("Path to forge.exe, .jar, or Forge directory"),
                        );
                        if resp.changed() {
                            self.wizard.forge_path_valid = validate_forge_path(&path);
                            self.wizard.forge_path_input = path;
                            self.wizard.test_status = None;
                        }
                        if self.wizard.forge_path_input.is_empty() {
                            ui.label(egui::RichText::new("  ").weak());
                        } else if self.wizard.forge_path_valid {
                            ui.label(egui::RichText::new("✓").color(colors::SUCCESS).strong());
                        } else {
                            ui.label(egui::RichText::new("✗").color(colors::ERROR).strong());
                        }
                    });
                    ui.add_space(spacing::SPACE_8);

                    // Helper buttons
                    ui.horizontal(|ui| {
                        if ui.button("🔍 Auto-detect").clicked() {
                            if let Some(p) = get_default_forge_path() {
                                let s = p.to_string_lossy().to_string();
                                self.wizard.forge_path_valid = validate_forge_path(&s);
                                self.wizard.forge_path_input = s;
                                self.wizard.test_status = None;
                            }
                        }
                        if ui.button("📁 Browse…").clicked() {
                            let dialog = rfd::FileDialog::new()
                                .add_filter("Forge Executable", &["exe", "jar", "bat"])
                                .add_filter("All Files", &["*"])
                                .set_title("Select Forge Executable or Directory");
                            if let Some(path) = dialog.pick_file() {
                                let s = path.to_string_lossy().to_string();
                                self.wizard.forge_path_valid = validate_forge_path(&s);
                                self.wizard.forge_path_input = s;
                                self.wizard.test_status = None;
                            }
                        }
                        if ui.button("📂 Folder…").clicked() {
                            if let Some(folder) = rfd::FileDialog::new()
                                .set_title("Select Forge Directory")
                                .pick_folder()
                            {
                                let s = folder.to_string_lossy().to_string();
                                self.wizard.forge_path_valid = validate_forge_path(&s);
                                self.wizard.forge_path_input = s;
                                self.wizard.test_status = None;
                            }
                        }
                    });
                    ui.add_space(spacing::SPACE_12);

                    // Test launch row
                    ui.horizontal(|ui| {
                        let can_test = self.wizard.forge_path_valid
                            && !matches!(self.wizard.test_status, Some(WizardTestStatus::Testing));
                        if ui.add_enabled(can_test, egui::Button::new("▶ Test Launch")).clicked() {
                            self.wizard.test_status = Some(WizardTestStatus::Testing);
                            let path = self.wizard.forge_path_input.clone();
                            let settings_arc = self.settings.clone();
                            let ctx2 = ctx.clone();
                            let chan: Arc<Mutex<Option<WizardTestStatus>>> = Arc::new(Mutex::new(None));
                            self.wizard.pending_test_result = Some(Arc::clone(&chan));
                            std::thread::spawn(move || {
                                // Persist path temporarily so launch_forge_from_settings can read it
                                {
                                    let mut s = settings_arc.lock().unwrap();
                                    s.forge_path = Some(path);
                                    let _ = s.save();
                                }
                                let status = match launch_forge_from_settings(None, None) {
                                    Ok(r) if r.success || r.already_running => WizardTestStatus::Ok,
                                    Ok(r) => WizardTestStatus::Err(r.message),
                                    Err(e) => WizardTestStatus::Err(e.to_string()),
                                };
                                *chan.lock().unwrap() = Some(status);
                                ctx2.request_repaint();
                            });
                        }
                        match &self.wizard.test_status {
                            Some(WizardTestStatus::Testing) => {
                                ui.spinner();
                                ui.label(egui::RichText::new("Launching Forge…").weak());
                            }
                            Some(WizardTestStatus::Ok) => {
                                ui.label(egui::RichText::new("✓ Forge launched successfully").color(colors::SUCCESS));
                            }
                            Some(WizardTestStatus::Err(msg)) => {
                                ui.label(egui::RichText::new(format!("✗ {msg}")).color(colors::ERROR));
                            }
                            None => {}
                        }
                    });
                    ui.add_space(spacing::SPACE_16);

                    // Java runtime status — Forge needs Java 17+
                    if self.wizard.java_status.is_none() {
                        self.wizard.java_status = Some(crate::forge::detect_java());
                    }
                    match self.wizard.java_status.clone() {
                        Some(crate::forge::JavaStatus::Ok { major, path }) => {
                            let display_path = path.to_string_lossy();
                            ui.label(
                                egui::RichText::new(format!("✓ Java {major} detected ({display_path})"))
                                    .color(colors::SUCCESS)
                                    .small(),
                            );
                        }
                        Some(status) => {
                            let msg = match status {
                                crate::forge::JavaStatus::TooOld { major, .. } => format!(
                                    "⚠ Java {major} found, but Forge needs Java 17 or newer."
                                ),
                                _ => "⚠ Java 17 is required to run Forge, but none was found.".to_string(),
                            };
                            egui::Frame::default()
                                .fill(egui::Color32::from_rgb(255, 244, 224))
                                .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(230, 160, 60)))
                                .inner_margin(egui::Margin::same(spacing::SPACE_10))
                                .rounding(spacing::SPACE_6)
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new(msg)
                                            .color(colors::WARNING),
                                    );
                                    ui.add_space(spacing::SPACE_6);
                                    ui.horizontal(|ui| {
                                        if ui.button("📥 Download Java 17 (Adoptium)").clicked() {
                                            let _ = std::process::Command::new("cmd")
                                                .args(["/c", "start", crate::forge::JAVA_DOWNLOAD_URL])
                                                .spawn();
                                        }
                                        if ui.button("🔄 Re-check").clicked() {
                                            self.wizard.java_status = Some(crate::forge::detect_java());
                                        }
                                    });
                                    ui.add_space(spacing::SPACE_4);
                                    ui.label(
                                        egui::RichText::new(
                                            "After running the Java installer, click Re-check. \
                                             MaMo Connector will automatically scan standard \
                                             directories (like Program Files) and detect Java 17+."
                                        )
                                        .small()
                                        .color(colors::WARNING),
                                    );
                                });
                        }
                        None => {}
                    }
                    ui.add_space(spacing::SPACE_16);

                    ui.horizontal(|ui| {
                        let can_finish = self.wizard.forge_path_valid;
                        if ui.add_enabled(
                            can_finish,
                            egui::Button::new(egui::RichText::new("Save & Finish ✓").strong())
                                .min_size(egui::vec2(130.0, 28.0)),
                        ).clicked() {
                            // Persist the path
                            let path = self.wizard.forge_path_input.clone();
                            {
                                let mut settings = self.settings.lock().unwrap();
                                settings.forge_path = Some(path.clone());
                                let _ = settings.save();
                            }
                            // Sync into settings_state so the Setup tab shows it too
                            {
                                let mut ss = self.settings_state.lock().unwrap();
                                ss.forge_path_input = path;
                                ss.forge_path_valid = true;
                            }
                            self.wizard.step = WizardStep::Done;
                        }
                    });
                }

                // ── Step 3: Done ─────────────────────────────────────────────
                WizardStep::Done => {
                    let has_token = !self.settings_state.lock().unwrap().auth_token_input.is_empty();
                    ui.label(egui::RichText::new("✅").size(48.0));
                    ui.add_space(spacing::SPACE_8);
                    ui.label(egui::RichText::new(if has_token { "You're all set!" } else { "Forge is ready!" }).size(22.0).strong());
                    ui.add_space(spacing::SPACE_12);
                    if has_token {
                        ui.label(
                            egui::RichText::new(
                                "Forge is configured. Click any playtest button in MaMo\n\
                                 to launch Forge with your deck loaded."
                            )
                            .color(colors::NEUTRAL),
                        );
                    } else {
                        ui.label(
                            egui::RichText::new(
                                "Click any playtest button in MaMo to launch Forge with your\n\
                                 deck loaded. You're not connected to your MaMo account yet, so\n\
                                 game log uploads and the account deck picker won't work until\n\
                                 you connect from the Setup tab."
                            )
                            .color(colors::WARNING),
                        );
                    }
                    ui.add_space(spacing::SPACE_24);
                    if ui.add(egui::Button::new(
                        egui::RichText::new("Close").size(15.0)
                    ).min_size(egui::vec2(100.0, 32.0))).clicked() {
                        self.show_setup_wizard = false;
                    }
                }
            }
        });
        });
    }

    /// The user's full MaMo account deck list, sorted by name — every deck the user owns is
    /// pickable here, whether or not it has been downloaded locally yet (see
    /// `launch_account_deck_async`, which downloads on demand).
    fn account_decks(&self) -> Vec<crate::gamelog::UserDeck> {
        let mut decks = self.gamelog_state.lock().unwrap().user_decks.clone();
        decks.sort_by(|a, b| a.deck_name.to_lowercase().cmp(&b.deck_name.to_lowercase()));
        decks
    }

    /// Apply the outcome of a synchronous Forge launch (activity log + PID tracking), shared by
    /// every "launch with an already-local deck" code path in the Home tab.
    fn apply_forge_launch_result(&mut self, result: anyhow::Result<ForgeLaunchResult>) {
        match result {
            Ok(result) => {
                if let Ok(mut log) = self.activity_log.lock() {
                    if result.success {
                        log.log_success(&result.message);
                    } else {
                        log.log_info(&result.message);
                    }
                }
                // Track Forge PID for auto gamelog scanning
                if let Some(pid) = result.pid {
                    *self.forge_pid.lock().unwrap() = Some(pid);
                    *self.forge_monitoring_since.lock().unwrap() = Some(Instant::now());
                    self.forge_window_seen = false;
                    self.forge_launcher_exited_at = None;
                }
            }
            Err(e) => {
                if let Ok(mut log) = self.activity_log.lock() {
                    log.log_error(format!("Failed to launch Forge: {}", e));
                }
            }
        }
    }

    /// Download an account deck the user picked in the Home tab (but hasn't downloaded locally
    /// yet) and launch Forge with it once ready. Mirrors the deeplink-driven
    /// download-then-launch flow in `commands.rs::handle_launch_forge_with_logger`.
    fn launch_account_deck_async(&mut self, deck: crate::gamelog::UserDeck, ctx: &egui::Context) {
        *self.is_launching_selected_deck.lock().unwrap() = true;
        *self.play_session.lock().unwrap() = PlaySession::Launching;

        let activity_log = self.activity_log.clone();
        let forge_pid = self.forge_pid.clone();
        let forge_monitoring_since = self.forge_monitoring_since.clone();
        let is_launching = self.is_launching_selected_deck.clone();
        let refresh_requested = self.forge_local_decks_refresh_requested.clone();
        let play_session = Arc::clone(&self.play_session);
        let ctx_clone = ctx.clone();

        if let Ok(mut log) = self.activity_log.lock() {
            log.log_info(format!("Downloading '{}' before launching Forge…", deck.deck_name));
        }

        tokio::spawn(async move {
            let forge_result = match crate::deck::create_deck_from_mamo(&deck.deck_id).await {
                Ok(deck_result) if deck_result.success => {
                    if let Ok(mut log) = activity_log.lock() {
                        log.log_success(&deck_result.message);
                    }
                    let deck_path_str = deck_result.deck_path.as_ref()
                        .map(|p| p.to_string_lossy().to_string());
                    let deck2_path = resolve_curated_opponent_deck_path(&activity_log).await;
                    launch_forge_from_settings(deck_path_str.as_deref(), deck2_path.as_deref())
                }
                Ok(deck_result) => {
                    if let Ok(mut log) = activity_log.lock() {
                        log.log_error(format!("Deck download failed: {}", deck_result.message));
                    }
                    *is_launching.lock().unwrap() = false;
                    *play_session.lock().unwrap() = PlaySession::Watching;
                    ctx_clone.request_repaint();
                    return;
                }
                Err(e) => {
                    if let Ok(mut log) = activity_log.lock() {
                        log.log_error(format!("Failed to download deck: {}", e));
                    }
                    *is_launching.lock().unwrap() = false;
                    *play_session.lock().unwrap() = PlaySession::Watching;
                    ctx_clone.request_repaint();
                    return;
                }
            };

            match forge_result {
                Ok(result) => {
                    if let Ok(mut log) = activity_log.lock() {
                        if result.success {
                            log.log_success(&result.message);
                        } else {
                            log.log_info(&result.message);
                        }
                    }
                    if let Some(pid) = result.pid {
                        *forge_pid.lock().unwrap() = Some(pid);
                        *forge_monitoring_since.lock().unwrap() = Some(Instant::now());
                        // ponytail: forge_window_seen/forge_launcher_exited_at aren't reset here
                        // (they're plain, non-Arc fields owned by the UI thread) — worst case the
                        // window-open debounce is slightly off for this launch. Upgrade path: move
                        // those two fields behind Arc<Mutex<_>> like forge_pid if this becomes a
                        // real problem.
                    }
                    *play_session.lock().unwrap() = if result.success { PlaySession::Playing } else { PlaySession::Watching };
                }
                Err(e) => {
                    if let Ok(mut log) = activity_log.lock() {
                        log.log_error(format!("Failed to launch Forge: {}", e));
                    }
                    *play_session.lock().unwrap() = PlaySession::Watching;
                }
            }

            refresh_requested.store(true, Ordering::Relaxed);
            *is_launching.lock().unwrap() = false;
            ctx_clone.request_repaint();
        });
    }

    /// Download+launch a scenario picked from the Play tab's scenario list — the scenario
    /// counterpart to `launch_account_deck_async` above: same activity-log/PID/play-session
    /// bookkeeping and curated-opponent resolution, but prepares the scenario-ordered deck
    /// (`create_deck_and_scenario_for_forge`) instead of a plain deck download.
    fn launch_scenario_async(
        &mut self,
        deck_id: String,
        scenario_id: String,
        scenario_name: String,
        ctx: &egui::Context,
    ) {
        *self.is_launching_selected_deck.lock().unwrap() = true;
        *self.play_session.lock().unwrap() = PlaySession::Launching;

        let activity_log = self.activity_log.clone();
        let forge_pid = self.forge_pid.clone();
        let forge_monitoring_since = self.forge_monitoring_since.clone();
        let is_launching = self.is_launching_selected_deck.clone();
        let refresh_requested = self.forge_local_decks_refresh_requested.clone();
        let play_session = Arc::clone(&self.play_session);
        let ctx_clone = ctx.clone();

        if let Ok(mut log) = self.activity_log.lock() {
            log.log_info(format!("Preparing scenario '{}' before launching Forge…", scenario_name));
        }

        tokio::spawn(async move {
            let forge_result = match crate::deck::create_deck_and_scenario_for_forge(&deck_id, &scenario_id).await {
                Ok(deck_result) if deck_result.success => {
                    if let Ok(mut log) = activity_log.lock() {
                        log.log_success(&deck_result.message);
                    }
                    let deck_path_str = deck_result.deck_path.as_ref()
                        .map(|p| p.to_string_lossy().to_string());
                    let deck2_path = resolve_curated_opponent_deck_path(&activity_log).await;
                    launch_forge_from_settings(deck_path_str.as_deref(), deck2_path.as_deref())
                }
                Ok(deck_result) => {
                    if let Ok(mut log) = activity_log.lock() {
                        log.log_error(format!("Scenario preparation failed: {}", deck_result.message));
                    }
                    *is_launching.lock().unwrap() = false;
                    *play_session.lock().unwrap() = PlaySession::Watching;
                    ctx_clone.request_repaint();
                    return;
                }
                Err(e) => {
                    if let Ok(mut log) = activity_log.lock() {
                        log.log_error(format!("Failed to prepare scenario: {}", e));
                    }
                    *is_launching.lock().unwrap() = false;
                    *play_session.lock().unwrap() = PlaySession::Watching;
                    ctx_clone.request_repaint();
                    return;
                }
            };

            match forge_result {
                Ok(result) => {
                    if let Ok(mut log) = activity_log.lock() {
                        if result.success {
                            log.log_success(&result.message);
                        } else {
                            log.log_info(&result.message);
                        }
                    }
                    if let Some(pid) = result.pid {
                        *forge_pid.lock().unwrap() = Some(pid);
                        *forge_monitoring_since.lock().unwrap() = Some(Instant::now());
                    }
                    *play_session.lock().unwrap() = if result.success { PlaySession::Playing } else { PlaySession::Watching };
                }
                Err(e) => {
                    if let Ok(mut log) = activity_log.lock() {
                        log.log_error(format!("Failed to launch Forge: {}", e));
                    }
                    *play_session.lock().unwrap() = PlaySession::Watching;
                }
            }

            refresh_requested.store(true, Ordering::Relaxed);
            *is_launching.lock().unwrap() = false;
            ctx_clone.request_repaint();
        });
    }

    /// Launches Forge with a deck that's already downloaded locally, still resolving a curated
    /// opponent deck for `--deck2` first — the counterpart to `launch_account_deck_async` for
    /// when deck1 doesn't need downloading. Kept async (rather than the previous one-line
    /// synchronous `launch_forge_from_settings` call) purely because picking an opponent now
    /// means a network round-trip, which must never run on the UI thread.
    fn launch_local_deck_with_curated_opponent_async(&mut self, local_stem: String, ctx: &egui::Context) {
        *self.is_launching_selected_deck.lock().unwrap() = true;
        *self.play_session.lock().unwrap() = PlaySession::Launching;

        let activity_log = self.activity_log.clone();
        let forge_pid = self.forge_pid.clone();
        let forge_monitoring_since = self.forge_monitoring_since.clone();
        let is_launching = self.is_launching_selected_deck.clone();
        let refresh_requested = self.forge_local_decks_refresh_requested.clone();
        let play_session = Arc::clone(&self.play_session);
        let ctx_clone = ctx.clone();

        tokio::spawn(async move {
            let deck2_path = resolve_curated_opponent_deck_path(&activity_log).await;
            let forge_result = launch_forge_from_settings(Some(&local_stem), deck2_path.as_deref());

            match forge_result {
                Ok(result) => {
                    if let Ok(mut log) = activity_log.lock() {
                        if result.success {
                            log.log_success(&result.message);
                        } else {
                            log.log_info(&result.message);
                        }
                    }
                    if let Some(pid) = result.pid {
                        *forge_pid.lock().unwrap() = Some(pid);
                        *forge_monitoring_since.lock().unwrap() = Some(Instant::now());
                    }
                    *play_session.lock().unwrap() = if result.success { PlaySession::Playing } else { PlaySession::Watching };
                }
                Err(e) => {
                    if let Ok(mut log) = activity_log.lock() {
                        log.log_error(format!("Failed to launch Forge: {}", e));
                    }
                    *play_session.lock().unwrap() = PlaySession::Watching;
                }
            }

            refresh_requested.store(true, Ordering::Relaxed);
            *is_launching.lock().unwrap() = false;
            ctx_clone.request_repaint();
        });
    }

    /// "Rematch with a change": swap one main deck card of the last launched deck and start Forge
    /// again with the same opponents and seats (see `crate::rematch`). Hidden until the Connector
    /// has launched a deck in this run.
    fn render_rematch_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(last) = crate::rematch::last_launch() else { return; };

        // (Re)load the card list when a different deck was launched last.
        if self.rematch.loaded_for.as_deref() != Some(last.deck_path.as_str()) {
            let deck_file = crate::forge::resolve_deck_file(&last.deck_path);
            let cards = deck_file
                .as_ref()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .map(|c| crate::rematch::main_deck_card_names(&c))
                .unwrap_or_default();
            self.rematch = RematchForm {
                loaded_for: Some(last.deck_path.clone()),
                deck_file,
                cards,
                ..RematchForm::default()
            };
        }

        let session = self.play_session.lock().unwrap().clone();
        let forge_open = matches!(session, PlaySession::Playing);
        // An open Forge that takes launches over starts the rematch in its own window (it asks the
        // player before leaving a game in progress); an older one would only start a second Forge.
        let handoff = forge_open && crate::forge::forge_handoff_file_present();
        let forge_busy = matches!(session, PlaySession::Launching) || (forge_open && !handoff);
        let is_launching = *self.is_launching_selected_deck.lock().unwrap();

        ui.group(|ui| {
            ui.label(egui::RichText::new("Rematch with a change").strong());
            let deck_label = self
                .rematch
                .deck_file
                .as_ref()
                .and_then(|p| p.file_stem())
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| last.deck_path.clone());
            let opponents = last.opponent_paths.len();
            ui.label(
                egui::RichText::new(format!(
                    "Play {deck_label} again against the same {} with one card swapped. The swap is a local copy only — your MaMo deck stays as it is.",
                    if opponents == 1 { "opponent".to_string() } else { format!("{opponents} opponents") }
                ))
                .small()
                .color(egui::Color32::GRAY),
            );
            ui.add_space(spacing::SPACE_5);

            if self.rematch.cards.is_empty() {
                ui.label(
                    egui::RichText::new("The deck file of the last game can't be read any more, so no card can be swapped.")
                        .small()
                        .color(colors::WARNING),
                );
                return;
            }

            ui.horizontal(|ui| {
                let take_out = ui.label("Take out:");
                let selected = self.rematch.remove.clone().unwrap_or_else(|| "— pick a card —".to_string());
                egui::ComboBox::from_id_source("rematch_take_out")
                    .width(220.0)
                    .selected_text(selected)
                    .show_ui(ui, |ui| {
                        for card in &self.rematch.cards {
                            ui.selectable_value(&mut self.rematch.remove, Some(card.clone()), card);
                        }
                    })
                    .response
                    .labelled_by(take_out.id);
            });
            ui.horizontal(|ui| {
                let put_in = ui.label("Put in:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.rematch.add)
                        .hint_text("exact English card name")
                        .desired_width(220.0),
                )
                .labelled_by(put_in.id);
            });

            let ready = self.rematch.remove.is_some() && !self.rematch.add.trim().is_empty();
            ui.horizontal(|ui| {
                let label = if is_launching { "Launching…" } else { "Start rematch" };
                let button = ui.add_enabled(ready && !forge_busy && !is_launching, egui::Button::new(label));
                if button.clicked() {
                    self.start_rematch(last.clone(), ctx);
                }
                if forge_busy && !matches!(session, PlaySession::Launching) {
                    ui.label(
                        egui::RichText::new("Close Forge first — this Forge version doesn't pick up the changed deck. Update Forge to rematch without closing it.")
                            .small()
                            .color(colors::WARNING),
                    );
                } else if handoff {
                    ui.label(
                        egui::RichText::new("Forge is open: the rematch starts there. Forge asks before it leaves a game in progress.")
                            .small()
                            .color(egui::Color32::GRAY),
                    );
                }
            });
            if let Some(err) = &self.rematch.error {
                ui.label(egui::RichText::new(err).small().color(colors::ERROR));
            }
        });
        ui.add_space(spacing::SPACE_10);
    }

    /// Writes the rematch copy of the last deck and launches Forge with it and the last launch's
    /// opponents and seats. Skips the pre-launch "decks changed on MaMo" refresh on purpose: a
    /// refresh of this deck would delete the rematch copy it is about to play.
    fn start_rematch(&mut self, last: crate::rematch::LastLaunch, ctx: &egui::Context) {
        let (Some(deck_file), Some(remove)) = (self.rematch.deck_file.clone(), self.rematch.remove.clone()) else {
            return;
        };
        let rematch_path = match crate::rematch::write_rematch_deck(&deck_file, &remove, &self.rematch.add) {
            Ok(path) => path,
            Err(e) => {
                self.rematch.error = Some(format!("{e:#}"));
                return;
            }
        };
        self.rematch.error = None;
        if let Ok(mut log) = self.activity_log.lock() {
            log.log_info(format!("Rematch: {} out, {} in", remove, self.rematch.add.trim()));
        }

        *self.is_launching_selected_deck.lock().unwrap() = true;
        *self.play_session.lock().unwrap() = PlaySession::Launching;

        let activity_log = self.activity_log.clone();
        let forge_pid = self.forge_pid.clone();
        let forge_monitoring_since = self.forge_monitoring_since.clone();
        let is_launching = self.is_launching_selected_deck.clone();
        let refresh_requested = self.forge_local_decks_refresh_requested.clone();
        let play_session = Arc::clone(&self.play_session);
        let ctx_clone = ctx.clone();

        // spawn_blocking: the launch waits out Forge's start-up grace period (see spawn_and_verify).
        self.runtime_handle.spawn_blocking(move || {
            let deck = rematch_path.to_string_lossy().to_string();
            let opponents: Vec<&str> = last.opponent_paths.iter().map(String::as_str).collect();
            let seats: Vec<Option<&str>> = last.seat_names.iter().map(Option::as_deref).collect();
            let result = launch_forge_from_settings_with_named_seats(
                Some(&deck),
                &opponents,
                &seats,
                last.guarantee_cards_under_test,
            );
            match result {
                Ok(result) => {
                    if let Ok(mut log) = activity_log.lock() {
                        if result.success {
                            log.log_success(&result.message);
                        } else {
                            log.log_error(&result.message);
                        }
                    }
                    if let Some(pid) = result.pid {
                        *forge_pid.lock().unwrap() = Some(pid);
                        *forge_monitoring_since.lock().unwrap() = Some(Instant::now());
                    }
                    *play_session.lock().unwrap() = if result.success { PlaySession::Playing } else { PlaySession::Watching };
                }
                Err(e) => {
                    if let Ok(mut log) = activity_log.lock() {
                        log.log_error(format!("Failed to launch Forge: {e}"));
                    }
                    *play_session.lock().unwrap() = PlaySession::Watching;
                }
            }
            refresh_requested.store(true, Ordering::Relaxed);
            *is_launching.lock().unwrap() = false;
            ctx_clone.request_repaint();
        });
    }

    fn render_play_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            // Compact connection status — full account/Forge management lives in Setup now;
            // this is just enough to tell at a glance whether Play is ready to use.
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    let has_token = {
                        let state = self.settings_state.lock().unwrap();
                        !state.auth_token_input.is_empty()
                    };
                    if has_token {
                        ui.label(egui::RichText::new("Connected to MaMo").color(colors::SUCCESS));
                    } else {
                        ui.label(egui::RichText::new("Not connected to MaMo account").color(colors::ERROR));
                        if ui.small_button("Connect").clicked() {
                            let _ = std::process::Command::new("cmd")
                                .args(["/c", "start", MAMO_WEBSITE_URL])
                                .spawn();
                            self.current_tab = Tab::Setup;
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // Registration status (compact)
                        let reg_text = match self.state.registration.status {
                            RegistrationStatus::Registered => {
                                egui::RichText::new("Deeplink OK").small().color(colors::SUCCESS).strong()
                            }
                            RegistrationStatus::Failed => {
                                egui::RichText::new("Deeplink FAIL").small().color(colors::ERROR).strong()
                            }
                            RegistrationStatus::Skipped => {
                                egui::RichText::new("Deeplink N/A").small().color(colors::WARNING)
                            }
                        };
                        ui.label(reg_text);
                    });
                });
            });

            ui.add_space(spacing::SPACE_10);

            // Your decks — standalone start (pick a deck, launch Forge) plus manual log
            // upload/retry, independent of anything triggered from the website.
            ui.group(|ui| {
                ui.label(egui::RichText::new("Your decks").strong());
                ui.add_space(spacing::SPACE_5);

                // Lazy-load local Forge decks on first render
                if self.forge_local_decks.is_empty() {
                    self.forge_local_decks = list_forge_decks();
                }

                ui.horizontal(|ui| {
                    // Launch Forge button
                    let forge_configured = {
                        let state = self.settings_state.lock().unwrap();
                        state.forge_path_valid
                    };
                    if forge_configured {
                        let is_launching = *self.is_launching_selected_deck.lock().unwrap();
                        let label = if is_launching { "Launching…" } else { "Launch Forge" };
                        if ui.add_enabled(!is_launching, egui::Button::new(label)).clicked() {
                            match self.selected_account_deck.clone() {
                                None => {
                                    self.confirm_action = Some(ConfirmAction::LaunchWithoutDeck);
                                }
                                Some(deck) => {
                                    let mappings = self.gamelog_state.lock().unwrap().deck_mappings.clone();
                                    match find_local_deck_path(&deck, &self.forge_local_decks, Some(&mappings)) {
                                        Some(local_stem) => {
                                            self.request_forge_launch(PendingForgeLaunch::LocalDeckWithCuratedOpponent { local_stem }, ctx);
                                        }
                                        None => self.request_forge_launch(PendingForgeLaunch::AccountDeck(deck), ctx),
                                    }
                                }
                            }
                        }
                    } else {
                        ui.add_enabled(false, egui::Button::new("Launch Forge"));
                        if ui.small_button("Configure Forge →").clicked() {
                            self.current_tab = Tab::Setup;
                        }
                    }

                    // Upload Logs button
                    let (is_scanning, directory_valid, is_retrying_failed) = {
                        let state = self.gamelog_state.lock().unwrap();
                        (state.is_scanning, state.directory_valid, state.is_retrying_failed)
                    };
                    if ui.add_enabled(!is_scanning && directory_valid, egui::Button::new("Upload Logs")).clicked() {
                        self.start_gamelog_scan(ctx);
                    }
                    if is_scanning {
                        ui.spinner();
                        ui.label("Uploading...");
                    }

                    // Retry Failed button — triggers backend re-parse of parse_failed logs
                    if ui.add_enabled(!is_retrying_failed, egui::Button::new("Retry Failed")).clicked() {
                        self.start_reparse_failed(ctx);
                    }
                    if is_retrying_failed {
                        ui.spinner();
                        ui.label("Re-parsing...");
                    }
                    // Show result of last reparse
                    let reparse_status = self.gamelog_state.lock().unwrap().reparse_status.clone();
                    if let Some(ref msg) = reparse_status {
                        let color = if msg.starts_with("Error") {
                            colors::ERROR
                        } else {
                            colors::SUCCESS
                        };
                        ui.label(egui::RichText::new(msg).small().color(color));
                    }
                });

                // Deck pre-selection for Forge launch
                let forge_configured = {
                    let state = self.settings_state.lock().unwrap();
                    state.forge_path_valid
                };
                if forge_configured {
                    let deck_id_before = self.selected_account_deck.as_ref().map(|d| d.deck_id.clone());
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("Deck:").small());
                        let decks_snapshot = self.account_decks();
                        let local_decks = self.forge_local_decks.clone();
                        let mappings_snapshot = self.gamelog_state.lock().unwrap().deck_mappings.clone();
                        let label_for = |deck: &crate::gamelog::UserDeck| {
                            if find_local_deck_path(deck, &local_decks, Some(&mappings_snapshot)).is_some() {
                                deck.deck_name.clone()
                            } else {
                                format!("{} (download)", deck.deck_name)
                            }
                        };
                        let selected_label = self.selected_account_deck
                            .as_ref()
                            .map(|d| label_for(d))
                            .unwrap_or_else(|| "— none —".to_string());
                        egui::ComboBox::from_id_source("forge_launch_deck")
                            .width(220.0)
                            .selected_text(selected_label)
                            .show_ui(ui, |ui: &mut egui::Ui| {
                                ui.selectable_value(
                                    &mut self.selected_account_deck,
                                    None,
                                    "— none —",
                                );
                                for deck in &decks_snapshot {
                                    let label = label_for(deck);
                                    ui.selectable_value(
                                        &mut self.selected_account_deck,
                                        Some(deck.clone()),
                                        label,
                                    );
                                }
                            });
                        if decks_snapshot.is_empty() {
                            ui.label(egui::RichText::new("(no decks loaded yet)").small().color(egui::Color32::GRAY));
                        }
                        if ui.small_button("↺").on_hover_text("Refresh deck list (local files + MaMo account)").clicked() {
                            self.forge_local_decks = list_forge_decks();
                            self.fetch_my_mamo_decks(ctx);
                        }
                    });

                    // Selecting a different deck refreshes its scenario picker below and is
                    // remembered so the next relaunch doesn't forget it (see `runtime_handle`'s
                    // sibling `selected_account_deck` restore in `LauncherApp::new`).
                    let deck_id_after = self.selected_account_deck.as_ref().map(|d| d.deck_id.clone());
                    if deck_id_after != deck_id_before {
                        if let Ok(mut s) = self.settings.lock() {
                            s.last_selected_deck_id = deck_id_after.clone();
                            let _ = s.save();
                        }
                        match self.selected_account_deck.clone() {
                            Some(deck) => self.fetch_scenarios_for_deck(deck.deck_id, ctx),
                            None => *self.scenario_picker.lock().unwrap() = ScenarioPickerState::default(),
                        }
                    }

                    self.render_scenario_picker(ui, ctx);
                }
            });

            ui.add_space(spacing::SPACE_10);

            self.render_rematch_card(ui, ctx);

            let directory_valid = self.gamelog_state.lock().unwrap().directory_valid;
            if !directory_valid {
                ui.group(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("⚠ Game log folder not configured").color(colors::WARNING));
                        if ui.small_button("Configure →").clicked() {
                            self.current_tab = Tab::Setup;
                        }
                    });
                    ui.label(egui::RichText::new("Uploads (and the Activity below) can't work until this is set.").small().color(egui::Color32::GRAY));
                });
                ui.add_space(spacing::SPACE_10);
            }

            // Activity — the play-session timeline (journey 2's centerpiece). Always shows the
            // same six steps so the whole lifecycle is visible at a glance; the one matching
            // what's happening right now is highlighted, earlier ones are marked done, later
            // ones stay pending. This is the same story whether the session was started here or
            // from the MaMo website.
            ui.group(|ui| {
                ui.label(egui::RichText::new("Activity").strong());
                ui.label(
                    egui::RichText::new(
                        "Whatever you launch — from here or from the MaMo website — shows up \
                         here, through to the finished game analysis. This keeps going for as \
                         many games as you play in one sitting.",
                    )
                    .small()
                    .color(egui::Color32::GRAY),
                );
                ui.add_space(spacing::SPACE_6);

                let ps = self.play_session.lock().unwrap().clone();
                let current = play_session_step_index(&ps);
                let is_issue = matches!(ps, PlaySession::UploadIssue { .. });

                // Narrowed by default to previous/active/next so "what's happening right now"
                // stays visible without scrolling at the app's own default 800×600 window size
                // (the full 6-card list used to push the active card below the fold before a
                // game had even started). "Show all steps" reveals the rest on demand.
                let visible_range = if self.play_timeline_expanded {
                    0..=5
                } else {
                    current.saturating_sub(1)..=(current + 1).min(5)
                };

                // No leading glyph on these titles — egui's bundled font doesn't cover the
                // dotted-circle/circled-digit/dingbat characters that would naturally go here
                // (confirmed by a real screenshot: they rendered as tofu boxes), and the
                // colored frame below already carries the done/active/pending signal on its own.
                let steps: [(&str, &str); 6] = [
                    ("Watching for a game to start", "Nothing to do — launch a deck above, or start one from the MaMo website"),
                    ("Launching Forge", "Preparing your deck"),
                    ("Game in progress", "Forge is running — we'll pick this up when you're done"),
                    ("Scanning for your game log", "Forge closed — checking what you played"),
                    ("Uploading", "Sending your game log to MaMo"),
                    ("Uploaded — analysis ready", "Play a deck to see this update"),
                ];

                for (i, (title, default_sub)) in steps.into_iter().enumerate() {
                    if !visible_range.contains(&i) {
                        continue;
                    }
                    let (fill, stroke, text_color) = if is_issue && i == 4 {
                        (egui::Color32::from_rgb(251, 228, 226), egui::Color32::from_rgb(211, 55, 47), egui::Color32::from_rgb(140, 30, 25))
                    } else if i < current {
                        (egui::Color32::from_rgb(227, 247, 236), egui::Color32::from_rgb(23, 145, 90), egui::Color32::from_rgb(15, 90, 60))
                    } else if i == current {
                        (egui::Color32::from_rgb(226, 222, 250), egui::Color32::from_rgb(76, 92, 196), egui::Color32::BLACK)
                    } else {
                        (egui::Color32::from_rgb(246, 245, 250), egui::Color32::from_rgb(216, 211, 238), egui::Color32::GRAY)
                    };

                    egui::Frame::default()
                        .fill(fill)
                        .stroke(egui::Stroke::new(1.0, stroke))
                        .inner_margin(egui::Margin::same(spacing::SPACE_10))
                        .rounding(spacing::SPACE_6)
                        .show(ui, |ui| {
                            ui.label(egui::RichText::new(title).strong().color(text_color));
                            if is_issue && i == 4 {
                                if let PlaySession::UploadIssue { ref message, auth_expired } = ps {
                                    ui.label(egui::RichText::new(message).small().color(text_color));
                                    if auth_expired {
                                        ui.add_space(spacing::SPACE_4);
                                        if ui.button("🔗 Reconnect MaMo account").clicked() {
                                            self.current_tab = Tab::Setup;
                                            self.setup_scroll_to_account = true;
                                        }
                                    }
                                }
                            } else if i == 5 {
                                if let PlaySession::Uploaded { ref deck_id, ref deck_name, ref filename, ref stats } = ps {
                                    if let Some(name) = deck_name {
                                        ui.label(egui::RichText::new(name).small().strong().color(text_color));
                                    }
                                    let mut detail_parts = Vec::new();
                                    if let Some(turns) = stats.turns {
                                        detail_parts.push(format!("{turns} turns"));
                                    }
                                    if let Some(cards) = stats.cards_played {
                                        detail_parts.push(format!("{cards} cards played"));
                                    }
                                    if let Some(actions) = stats.actions {
                                        detail_parts.push(format!("{actions} actions"));
                                    }
                                    if !detail_parts.is_empty() {
                                        ui.label(egui::RichText::new(detail_parts.join(" · ")).small().color(text_color));
                                    }
                                    ui.label(egui::RichText::new(filename).small().color(egui::Color32::GRAY));
                                    if let Some(id) = deck_id {
                                        if ui.small_button("View analysis on MaMo").clicked() {
                                            let url = format!(
                                                "{}/DeckBuilding/playbook?deckId={}&tab=evaluation",
                                                MAMO_WEBSITE_URL, id
                                            );
                                            let _ = std::process::Command::new("cmd").args(["/c", "start", &url]).spawn();
                                        }
                                    } else {
                                        ui.label(
                                            egui::RichText::new("Couldn't match this to a deck — map it under Settings → Deck Mapping")
                                                .small()
                                                .color(egui::Color32::GRAY),
                                        );
                                    }
                                } else {
                                    ui.label(egui::RichText::new(default_sub).small().color(text_color));
                                }
                            } else {
                                ui.label(egui::RichText::new(default_sub).small().color(text_color));
                            }
                        });
                    ui.add_space(spacing::SPACE_6);
                }

                let hidden_steps = if self.play_timeline_expanded { 0 } else { 6 - visible_range.clone().count() };
                if hidden_steps > 0 || self.play_timeline_expanded {
                    let label = if self.play_timeline_expanded {
                        "Show fewer steps".to_string()
                    } else {
                        format!("Show all steps ({hidden_steps} more)")
                    };
                    if ui.small_button(label).clicked() {
                        self.play_timeline_expanded = !self.play_timeline_expanded;
                    }
                }
            });

            ui.add_space(spacing::SPACE_10);

            // Per-file detail for the last scan — secondary to the Activity timeline above
            // (which only ever reflects the single most relevant file), so a batch of several
            // logs found at once is still fully visible here, just tucked behind a disclosure.
            let scan_results: Vec<GameLogProcessResult> = {
                let state = self.gamelog_state.lock().unwrap();
                state.scan_results.clone()
            };

            if !scan_results.is_empty() {
                let successful = scan_results.iter().filter(|r| r.success).count();
                let failed = scan_results.len() - successful;
                ui.collapsing(format!("Recent uploads ({successful} uploaded, {failed} failed)"), |ui| {
                    egui::ScrollArea::vertical()
                        .id_source("home_scan_results")
                        .max_height(150.0)
                        .show(ui, |ui| {
                            for result in &scan_results {
                                ui.horizontal(|ui| {
                                    let (icon, color) = if result.success {
                                        ("✓", colors::SUCCESS)
                                    } else {
                                        ("✗", colors::ERROR)
                                    };
                                    ui.label(egui::RichText::new(icon).color(color));
                                    ui.label(egui::RichText::new(&result.filename).small());
                                    if !result.success {
                                        let (friendly, _) = friendly_upload_error(&result.message);
                                        ui.label(egui::RichText::new(&friendly).small().color(colors::ERROR));
                                    } else if let Some(ref deck) = result.deck_identifier {
                                        ui.label(egui::RichText::new(format!("→ {}", deck)).small().color(egui::Color32::from_rgb(100, 149, 237)));
                                    }
                                });
                            }
                        });
                });
                ui.add_space(spacing::SPACE_6);
            }

            ui.add_space(spacing::SPACE_4);

            // Build info (compact)
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(format!(
                    "v{}  ({})  {}",
                    env!("CARGO_PKG_VERSION"),
                    env!("GIT_HASH"),
                    env!("GIT_BRANCH")
                )).small().color(egui::Color32::GRAY));
            });
        });
    }

    // ==================== Decks Tab (merged Import + Sync) ====================

    fn render_decks_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.label(egui::RichText::new(format!("Deck folder: {}", get_deck_directory_display())).weak().small());
            ui.add_space(spacing::SPACE_5);

            // URL input section (from Import tab)
            self.render_import_tab(ui, ctx);

            ui.add_space(spacing::SPACE_10);
            ui.separator();
            ui.add_space(spacing::SPACE_5);

            // Sync section (from Sync tab)
            self.render_sync_tab(ui, ctx);
        });
    }

    fn detect_url_type(&self, url: &str) -> UrlType {
        let url = url.trim();
        
        if url.is_empty() {
            return UrlType::Empty;
        }
        
        // Moxfield user: https://moxfield.com/users/USERNAME
        if url.contains("moxfield.com/users/") {
            if let Some(username) = url.split("/users/").nth(1) {
                let username = username.split(&['/', '?', '#'][..]).next().unwrap_or(username);
                if !username.is_empty() {
                    return UrlType::MoxfieldUser(username.to_string());
                }
            }
        }
        
        // Moxfield deck: https://moxfield.com/decks/DECK_ID
        if url.contains("moxfield.com/decks/") {
            if let Some(deck_id) = url.split("/decks/").nth(1) {
                let deck_id = deck_id.split(&['/', '?', '#'][..]).next().unwrap_or(deck_id);
                if !deck_id.is_empty() {
                    return UrlType::MoxfieldDeck(deck_id.to_string());
                }
            }
        }
        
        // Archidekt: https://archidekt.com/decks/12345678/deck_name
        if let Some(deck_id) = parse_archidekt_url(url) {
            return UrlType::ArchidektDeck(deck_id);
        }
        
        // Deckstats: https://deckstats.net/decks/123456/7890123-deck_name
        if let Some((owner_id, deck_id)) = parse_deckstats_url(url) {
            return UrlType::DeckstatsDeck(owner_id, deck_id);
        }
        
        // MaMo user: https://ma-mo-frontend.vercel.app/user/USERNAME
        if let Some(username) = parse_mamo_user_url(url) {
            return UrlType::MamoUser(username);
        }
        
        // MaMo deck: https://ma-mo-frontend.vercel.app/deckId=UUID or similar
        if let Some(deck_uuid) = parse_mamo_url(url) {
            return UrlType::MamoDeck(deck_uuid);
        }
        
        // Plain Moxfield deck ID (no URL)
        if !url.contains("://") && !url.contains(".") && url.len() > 5 {
            return UrlType::MoxfieldDeck(url.to_string());
        }
        
        UrlType::Unknown
    }
    
    fn render_import_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.label(egui::RichText::new("Import Decks").strong());
        ui.add_space(spacing::SPACE_5);
        
        // Description
        ui.label("Paste a URL or username/deck ID to import decks. Supported sources:");
        ui.add_space(spacing::SPACE_3);
        
        egui::Grid::new("sources_grid")
            .num_columns(2)
            .spacing([20.0, 4.0])
            .show(ui, |ui| {
                ui.label(egui::RichText::new("Moxfield Deck:").strong());
                ui.label("https://moxfield.com/decks/DECK_ID or just the deck ID");
                ui.end_row();
                
                ui.label(egui::RichText::new("Moxfield User:").strong());
                ui.label("https://moxfield.com/users/USERNAME → lists all user decks");
                ui.end_row();
                
                ui.label(egui::RichText::new("Archidekt:").strong());
                ui.label("https://archidekt.com/decks/12345678/deck_name");
                ui.end_row();
                
                ui.label(egui::RichText::new("Deckstats:").strong());
                ui.label("https://deckstats.net/decks/123456/7890123-deck_name");
                ui.end_row();
                
                ui.label(egui::RichText::new("MaMo:").strong());
                ui.label("https://ma-mo-frontend.vercel.app/deckId=UUID");
                ui.end_row();
            });
        
        ui.add_space(spacing::SPACE_10);
        ui.separator();
        ui.add_space(spacing::SPACE_10);
        
        // URL input
        ui.horizontal(|ui| {
            ui.label("URL / ID:");
            let response = ui.add(egui::TextEdit::singleline(&mut self.url_input).desired_width(500.0));
            if response.changed() {
                // Clear any fetched Moxfield-profile results when the URL changes (matches the
                // pre-unification behavior, which only ever cleared the Moxfield list here —
                // a fetched MaMo-profile list is left alone until its own fetch runs again).
                let mut state = self.import_state.lock().unwrap();
                let (kept_decks, kept_selected): (Vec<_>, Vec<_>) = state.remote_decks.iter().cloned()
                    .zip(state.selected.iter().cloned())
                    .filter(|(d, _)| d.origin != DeckOrigin::Moxfield)
                    .unzip();
                state.remote_decks = kept_decks;
                state.selected = kept_selected;
                state.result_message = None;
            }
        });
        
        ui.add_space(spacing::SPACE_10);
        
        // Detect URL type
        let url_type = self.detect_url_type(&self.url_input);
        
        // Show detection result
        match &url_type {
            UrlType::MoxfieldDeck(id) => {
                ui.label(egui::RichText::new(format!("✓ Moxfield Deck: {}", id)).color(colors::SUCCESS));
            }
            UrlType::MoxfieldUser(username) => {
                ui.label(egui::RichText::new(format!("✓ Moxfield User: {} → will list all decks", username)).color(colors::SUCCESS));
            }
            UrlType::ArchidektDeck(id) => {
                ui.label(egui::RichText::new(format!("✓ Archidekt Deck: {}", id)).color(colors::SUCCESS));
            }
            UrlType::DeckstatsDeck(owner, deck) => {
                ui.label(egui::RichText::new(format!("✓ Deckstats Deck: {}/{}", owner, deck)).color(colors::SUCCESS));
            }
            UrlType::MamoDeck(uuid) => {
                ui.label(egui::RichText::new(format!("✓ MaMo Deck: {}", uuid)).color(colors::SUCCESS));
            }
            UrlType::MamoUser(username) => {
                ui.label(egui::RichText::new(format!("✓ MaMo User: {} → will list all decks", username)).color(colors::SUCCESS));
            }
            UrlType::Unknown => {
                ui.label(egui::RichText::new("⚠ Unknown URL format").color(egui::Color32::from_rgb(200, 100, 0)));
            }
            UrlType::Empty => {}
        }
        
        ui.add_space(spacing::SPACE_10);
        
        // Snapshot unified remote-deck state, split by origin for display. Both can be
        // populated at once — fetching one source doesn't clear the other's already-fetched
        // list, matching the pre-unification behavior of the two separate state fields this
        // replaced.
        let (is_loading, result_message, mamo_rows, moxfield_rows) = {
            let state = self.import_state.lock().unwrap();
            let mamo_rows: Vec<(usize, RemoteDeck, bool)> = state.remote_decks.iter().enumerate()
                .filter(|(_, d)| d.origin == DeckOrigin::Mamo)
                .map(|(i, d)| (i, d.clone(), state.selected.get(i).copied().unwrap_or(false)))
                .collect();
            let moxfield_rows: Vec<(usize, RemoteDeck, bool)> = state.remote_decks.iter().enumerate()
                .filter(|(_, d)| d.origin == DeckOrigin::Moxfield)
                .map(|(i, d)| (i, d.clone(), state.selected.get(i).copied().unwrap_or(false)))
                .collect();
            (state.is_loading, state.result_message.clone(), mamo_rows, moxfield_rows)
        };
        let has_mamo_decks = !mamo_rows.is_empty();
        let has_moxfield_decks = !moxfield_rows.is_empty();

        // Main action button based on URL type
        match &url_type {
            UrlType::MoxfieldUser(username) => {
                if !has_moxfield_decks {
                    // Show "Fetch Decks" button
                    if ui.add_enabled(!is_loading, egui::Button::new("Fetch User Decks")).clicked() {
                        self.fetch_user_decks_for(UserDeckSource::MoxfieldProfile(username.clone()), ctx);
                    }
                }
            }
            UrlType::MamoUser(username) => {
                if !has_mamo_decks {
                    // Show "Fetch MaMo Decks" button
                    if ui.add_enabled(!is_loading, egui::Button::new("Fetch MaMo User Decks")).clicked() {
                        self.fetch_user_decks_for(UserDeckSource::MamoProfile(username.clone()), ctx);
                    }
                }
            }
            UrlType::MoxfieldDeck(_) | UrlType::ArchidektDeck(_) | UrlType::DeckstatsDeck(_, _) | UrlType::MamoDeck(_) => {
                if ui.add_enabled(!is_loading, egui::Button::new("Import Deck")).clicked() {
                    self.import_single_deck(&url_type, ctx);
                }
            }
            _ => {}
        }
        
        if is_loading {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading...");
            });
        }
        
        // Show MaMo user decks list if available
        if has_mamo_decks {
            ui.separator();
            ui.add_space(spacing::SPACE_5);
            ui.label(egui::RichText::new("MaMo User Decks").strong());

            // Selection controls
            ui.horizontal(|ui| {
                if ui.button("Select All").clicked() {
                    self.set_selected_for_origin(DeckOrigin::Mamo, true);
                }
                if ui.button("Select None").clicked() {
                    self.set_selected_for_origin(DeckOrigin::Mamo, false);
                }

                let selected_count = mamo_rows.iter().filter(|(_, _, s)| *s).count();
                ui.label(format!("{}/{} selected", selected_count, mamo_rows.len()));
            });

            ui.add_space(spacing::SPACE_5);

            // MaMo Deck list with scrolling
            let available_height = if ui.available_height().is_finite() {
                (ui.available_height() - 60.0) / 2.0
            } else {
                200.0
            };
            egui::ScrollArea::vertical()
                .id_source("mamo_decks_scroll")
                .max_height(available_height.clamp(100.0, 300.0))
                .show(ui, |ui: &mut egui::Ui| {
                    for (i, deck, is_selected) in &mamo_rows {
                        let mut selected = *is_selected;
                        ui.horizontal(|ui| {
                            if ui.checkbox(&mut selected, "").changed() {
                                let mut state = self.import_state.lock().unwrap();
                                if let Some(s) = state.selected.get_mut(*i) {
                                    *s = selected;
                                }
                            }

                            // Status indicator
                            let status_text = match &deck.local_status {
                                Some(DeckStatus::New) => egui::RichText::new("●").color(colors::SUCCESS),
                                Some(DeckStatus::NeedsUpdate) => egui::RichText::new("●").color(colors::WARNING),
                                Some(DeckStatus::UpToDate) => egui::RichText::new("●").color(colors::NEUTRAL),
                                None => egui::RichText::new("●").color(colors::SUCCESS),
                            };
                            ui.label(status_text);

                            ui.label(&deck.name);
                            if let Some(fmt) = &deck.format {
                                ui.label(egui::RichText::new(format!("[{}]", fmt)).weak());
                            }
                            if let Some(cmdr) = &deck.commander {
                                ui.label(egui::RichText::new(format!("({})", cmdr)).weak());
                            }
                        });
                    }
                });

            // Import button for MaMo decks
            let selected_count = mamo_rows.iter().filter(|(_, _, s)| *s).count();
            if selected_count > 0 {
                if ui.add_enabled(!is_loading, egui::Button::new(format!("Import {} MaMo Deck(s)", selected_count))).clicked() {
                    self.import_selected_remote_decks(ctx);
                }
            }
        }
        
        // Show Moxfield user decks list if available
        if has_moxfield_decks {
            ui.separator();
            ui.add_space(spacing::SPACE_5);
            ui.label(egui::RichText::new("Moxfield User Decks").strong());

            // Selection controls
            ui.horizontal(|ui| {
                if ui.button("Select All").clicked() {
                    self.set_selected_for_origin(DeckOrigin::Moxfield, true);
                }
                if ui.button("Select None").clicked() {
                    self.set_selected_for_origin(DeckOrigin::Moxfield, false);
                }
                if ui.button("Select New/Updated").clicked() {
                    let mut state = self.import_state.lock().unwrap();
                    let indices_to_select: Vec<usize> = state.remote_decks.iter().enumerate()
                        .filter(|(_, d)| d.origin == DeckOrigin::Moxfield && d.local_status.as_ref() != Some(&DeckStatus::UpToDate))
                        .map(|(i, _)| i)
                        .collect();
                    for i in indices_to_select {
                        if let Some(s) = state.selected.get_mut(i) {
                            *s = true;
                        }
                    }
                }

                let selected_count = moxfield_rows.iter().filter(|(_, _, s)| *s).count();
                ui.label(format!("{}/{} selected", selected_count, moxfield_rows.len()));
            });

            // Status legend
            ui.horizontal(|ui| {
                ui.label("Status: ");
                ui.label(egui::RichText::new("● New").color(colors::SUCCESS));
                ui.label(egui::RichText::new("● Needs Update").color(colors::WARNING));
                ui.label(egui::RichText::new("● Up to date").color(colors::NEUTRAL));
            });

            ui.add_space(spacing::SPACE_5);

            // Deck list with scrolling
            let available_height = if ui.available_height().is_finite() {
                ui.available_height() - 60.0
            } else {
                250.0
            };
            egui::ScrollArea::vertical()
                .id_source("moxfield_decks_scroll")
                .max_height(available_height.clamp(100.0, 300.0))
                .show(ui, |ui: &mut egui::Ui| {
                    for (i, deck, is_selected) in &moxfield_rows {
                        let mut selected = *is_selected;
                        ui.horizontal(|ui| {
                            if ui.checkbox(&mut selected, "").changed() {
                                let mut state = self.import_state.lock().unwrap();
                                if let Some(s) = state.selected.get_mut(*i) {
                                    *s = selected;
                                }
                            }

                            // Status indicator
                            let (status_char, status_color) = match &deck.local_status {
                                Some(DeckStatus::New) => ("●", colors::SUCCESS),
                                Some(DeckStatus::NeedsUpdate) => ("●", colors::WARNING),
                                Some(DeckStatus::UpToDate) => ("●", colors::NEUTRAL),
                                None => ("?", egui::Color32::GRAY),
                            };
                            ui.label(egui::RichText::new(status_char).color(status_color));

                            ui.label(&deck.name);
                            let format_str = deck.format.as_deref().unwrap_or("Unknown");
                            ui.label(egui::RichText::new(format!("[{}]", format_str)).weak());

                            if let Some(mox_date) = &deck.remote_date {
                                ui.label(egui::RichText::new(format!("Moxfield: {}", mox_date)).weak().small());
                            }
                            if let Some(loc_date) = &deck.local_date {
                                ui.label(egui::RichText::new(format!("Local: {}", loc_date)).weak().small());
                            }
                        });
                    }
                });

            ui.add_space(spacing::SPACE_10);

            // Import selected button
            let selected_count = moxfield_rows.iter().filter(|(_, _, s)| *s).count();
            if ui.add_enabled(selected_count > 0 && !is_loading, egui::Button::new(format!("Import {} Selected Decks", selected_count))).clicked() {
                self.import_selected_remote_decks(ctx);
            }
        }
        
        // Show result message
        if let Some(msg) = result_message {
            ui.separator();
            let color = if msg.starts_with("Error") || msg.contains("failed") {
                colors::ERROR
            } else if msg.contains("Successfully") || msg.contains("Imported") {
                colors::SUCCESS
            } else {
                egui::Color32::DARK_GRAY
            };
            ui.label(egui::RichText::new(msg).color(color));
        }
    }
    
    /// Fetches decks for `source` and merges them into `ImportState.remote_decks`, replacing
    /// any previous results for that same origin while leaving the other origin's list (if
    /// populated) untouched. Collapses what used to be three separate fetch methods
    /// (`fetch_user_decks`, `fetch_mamo_user_decks`, plus deeplink-only backend paths) into one,
    /// backed by `user_decks::fetch`.
    fn fetch_user_decks_for(&mut self, source: UserDeckSource, ctx: &egui::Context) {
        let origin = match &source {
            UserDeckSource::MoxfieldProfile(_) => DeckOrigin::Moxfield,
            UserDeckSource::MamoProfile(_) | UserDeckSource::MamoMine => DeckOrigin::Mamo,
        };
        let state_clone = Arc::clone(&self.import_state);
        let settings_clone = Arc::clone(&self.settings);
        let ctx_clone = ctx.clone();

        {
            let mut state = self.import_state.lock().unwrap();
            state.is_loading = true;
            state.result_message = None;
            let (kept_decks, kept_selected): (Vec<_>, Vec<_>) = state.remote_decks.iter().cloned()
                .zip(state.selected.iter().cloned())
                .filter(|(d, _)| d.origin != origin)
                .unzip();
            state.remote_decks = kept_decks;
            state.selected = kept_selected;
        }

        tokio::spawn(async move {
            let settings_snapshot = settings_clone.lock().unwrap().clone();
            let api_base_url = if settings_snapshot.gamelog_config.api_url.is_empty() {
                crate::deck::MAMO_API_URL.to_string()
            } else {
                settings_snapshot.gamelog_config.api_url.clone()
            };
            let result = crate::user_decks::fetch(&source, &api_base_url, &settings_snapshot).await;

            let mut state = state_clone.lock().unwrap();
            state.is_loading = false;

            match result {
                Ok(decks) => {
                    let label = match &source {
                        UserDeckSource::MoxfieldProfile(u) => format!("Found {} decks for {}", decks.len(), u),
                        UserDeckSource::MamoProfile(u) => format!("Found {} MaMo decks for {}", decks.len(), u),
                        UserDeckSource::MamoMine => format!("Found {} MaMo decks", decks.len()),
                    };
                    state.result_message = Some(label);
                    state.selected.extend(std::iter::repeat(false).take(decks.len()));
                    state.remote_decks.extend(decks);
                }
                Err(e) => {
                    state.result_message = Some(format!("Error: Failed to fetch decks: {}", e));
                }
            }

            ctx_clone.request_repaint();
        });
    }

    /// Sets every deck of `origin` in `ImportState.selected` to `value` — shared by the "Select
    /// All"/"Select None" buttons in both the MaMo and Moxfield sections.
    fn set_selected_for_origin(&mut self, origin: DeckOrigin, value: bool) {
        let mut state = self.import_state.lock().unwrap();
        let indices: Vec<usize> = state.remote_decks.iter().enumerate()
            .filter(|(_, d)| d.origin == origin)
            .map(|(i, _)| i)
            .collect();
        for i in indices {
            if let Some(s) = state.selected.get_mut(i) {
                *s = value;
            }
        }
    }
    
    fn import_single_deck(&mut self, url_type: &UrlType, ctx: &egui::Context) {
        let url_type = url_type.clone();
        let state_clone = Arc::clone(&self.import_state);
        let ctx_clone = ctx.clone();
        
        {
            let mut state = self.import_state.lock().unwrap();
            state.is_loading = true;
            state.result_message = Some("Fetching deck...".to_string());
        }
        
        tokio::spawn(async move {
            let result = match url_type {
                UrlType::MoxfieldDeck(deck_id) => {
                    create_deck_from_moxfield(&deck_id).await
                }
                UrlType::ArchidektDeck(deck_id) => {
                    create_deck_from_archidekt(&deck_id).await
                }
                UrlType::DeckstatsDeck(owner_id, deck_id) => {
                    create_deck_from_deckstats(&owner_id, &deck_id).await
                }
                UrlType::MamoDeck(deck_uuid) => {
                    create_deck_from_mamo(&deck_uuid).await
                }
                _ => Err(anyhow::anyhow!("Invalid URL type for single deck import"))
            };
            
            let mut state = state_clone.lock().unwrap();
            state.is_loading = false;
            
            match result {
                Ok(deck_result) => {
                    state.result_message = Some(deck_result.message);
                }
                Err(e) => {
                    state.result_message = Some(format!("Error: {}", e));
                }
            }
            
            ctx_clone.request_repaint();
        });
    }
    
    /// Imports every currently-selected deck in `ImportState.remote_decks`, regardless of
    /// origin — dispatching each to `create_deck_from_moxfield` or `create_deck_from_mamo` as
    /// appropriate. Replaces the old `import_selected_decks` (Moxfield-only) and
    /// `import_selected_mamo_decks` (MaMo-only, and the only one of the two that actually
    /// checked `DeckCreationResult.success` rather than just `Ok(_)`  — that stricter check is
    /// now used for both origins).
    fn import_selected_remote_decks(&mut self, ctx: &egui::Context) {
        let selected: Vec<RemoteDeck> = {
            let state = self.import_state.lock().unwrap();
            state.remote_decks.iter().enumerate()
                .filter(|(i, _)| state.selected.get(*i).copied().unwrap_or(false))
                .map(|(_, d)| d.clone())
                .collect()
        };

        if selected.is_empty() {
            return;
        }

        let state_clone = Arc::clone(&self.import_state);
        let ctx_clone = ctx.clone();
        let total = selected.len();

        {
            let mut state = self.import_state.lock().unwrap();
            state.is_loading = true;
            state.result_message = Some(format!("Importing {} decks...", total));
        }

        tokio::spawn(async move {
            let mut success_count = 0;
            let mut fail_count = 0;

            for deck in &selected {
                let result = match deck.origin {
                    DeckOrigin::Moxfield => create_deck_from_moxfield(&deck.id).await,
                    DeckOrigin::Mamo => create_deck_from_mamo(&deck.id).await,
                };

                match result {
                    Ok(r) if r.success => success_count += 1,
                    Ok(_) => fail_count += 1,
                    Err(e) => {
                        log::warn!("Failed to import deck '{}': {}", deck.name, e);
                        fail_count += 1;
                    }
                }
            }

            let mut state = state_clone.lock().unwrap();
            state.is_loading = false;
            state.result_message = Some(format!(
                "Imported {} of {} decks ({} failed)",
                success_count, total, fail_count
            ));

            ctx_clone.request_repaint();
        });
    }

    // ==================== Sync Tab ====================

    fn render_sync_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.label(egui::RichText::new("Deck Synchronization").strong());
        ui.add_space(spacing::SPACE_5);
        ui.label(egui::RichText::new(format!("Deck folder: {}", get_deck_directory_display())).weak().small());
        ui.add_space(spacing::SPACE_10);
        
        // Get current state
        let (is_syncing, sync_message, sync_results) = {
            let state = self.sync_state.lock().unwrap();
            (state.is_syncing, state.sync_message.clone(), state.sync_results.clone())
        };
        
        let (show_add_dialog, edit_link_id) = {
            let state = self.sync_state.lock().unwrap();
            (state.show_add_dialog, state.edit_link_id.clone())
        };
        
        // Main sync button
        ui.horizontal(|ui| {
            if ui.add_enabled(!is_syncing, egui::Button::new("🔄 Sync All Decks")).clicked() {
                self.sync_all_decks(ctx);
            }
            
            if ui.button("➕ Add Link").clicked() {
                let mut state = self.sync_state.lock().unwrap();
                state.show_add_dialog = true;
                state.add_url_input.clear();
                state.add_name_input.clear();
            }
            
            if is_syncing {
                ui.spinner();
                ui.label("Syncing...");
            }
        });

        ui.add_space(spacing::SPACE_4);
        let mut sync_as_ref = {
            let settings = self.settings.lock().unwrap();
            settings.sync_as_reference_decks
        };
        if ui.checkbox(&mut sync_as_ref, "Import & update synced decks as Reference Decks in MaMo")
            .on_hover_text("Automatically registers synced decks in MaMo under Reference Decks and tracks new revisions when cards change")
            .changed()
        {
            let mut settings = self.settings.lock().unwrap();
            settings.sync_as_reference_decks = sync_as_ref;
            let _ = settings.save();
        }

        let mut auto_update = self.settings.lock().unwrap().auto_update_mamo_decks;
        if ui.checkbox(&mut auto_update, "Keep my MaMo decks in Forge up to date automatically")
            .on_hover_text("Every 5 minutes, re-downloads your MaMo decks that are already in Forge's deck folder when you've edited them on MaMo. Restart Forge to see changes if it is already open.")
            .changed()
        {
            let mut settings = self.settings.lock().unwrap();
            settings.auto_update_mamo_decks = auto_update;
            let _ = settings.save();
            if auto_update {
                // Check right away instead of waiting out the interval
                self.last_changed_decks_refresh = None;
            }
        }

        if ui
            .add_enabled(!is_syncing, egui::Button::new("📤 Push local decks to MaMo as Reference"))
            .on_hover_text("Registers .dck files from your Forge deck folder that MaMo does not know yet as Reference Decks, so they can be picked as an archenemy / playtest opponent")
            .clicked()
        {
            self.push_local_decks(ctx);
        }
        
        // Add dialog
        if show_add_dialog {
            self.render_add_link_dialog(ui, ctx);
        }
        
        ui.add_space(spacing::SPACE_10);
        ui.separator();
        
        // Saved links list
        ui.label(egui::RichText::new("Saved Links").strong());
        ui.add_space(spacing::SPACE_5);
        
        let saved_links: Vec<SavedLink> = {
            let settings = self.settings.lock().unwrap();
            settings.saved_links.clone()
        };
        
        if saved_links.is_empty() {
            ui.label(egui::RichText::new("No saved links yet. Add a deck or user link to enable sync.").weak());
        } else {
            let available_height = if ui.available_height().is_finite() {
                if !sync_results.is_empty() { 
                    ui.available_height() / 2.0 - 30.0 
                } else { 
                    ui.available_height() - 100.0 
                }
            } else {
                200.0
            };
            
            egui::ScrollArea::vertical()
                .id_source("saved_links_scroll")
                .max_height(available_height.clamp(100.0, 300.0))
                .show(ui, |ui: &mut egui::Ui| {
                    let mut link_to_delete: Option<String> = None;
                    
                    for link in &saved_links {
                        let is_editing = edit_link_id.as_ref() == Some(&link.id);
                        
                        ui.horizontal(|ui: &mut egui::Ui| {
                            // Enable/disable checkbox
                            let mut enabled = link.enabled;
                            if ui.checkbox(&mut enabled, "").changed() {
                                let mut settings = self.settings.lock().unwrap();
                                settings.update_link(&link.id, link.name.clone(), enabled);
                                let _ = settings.save();
                            }
                            
                            // Type icon
                            let type_icon = match link.link_type {
                                SavedLinkType::MoxfieldDeck => "🃏",
                                SavedLinkType::MoxfieldUser => "👤",
                                SavedLinkType::ArchidektDeck => "📚",
                                SavedLinkType::DeckstatsDeck => "📊",
                                SavedLinkType::MamoDeck => "🎯",
                            };
                            ui.label(type_icon);
                            
                            if is_editing {
                                // Edit mode
                                let mut edit_name = {
                                    let state = self.sync_state.lock().unwrap();
                                    state.edit_link_name.clone()
                                };
                                
                                let response = ui.add(egui::TextEdit::singleline(&mut edit_name).desired_width(200.0));
                                
                                if response.changed() {
                                    let mut state = self.sync_state.lock().unwrap();
                                    state.edit_link_name = edit_name.clone();
                                }
                                
                                if ui.button("✓").clicked() {
                                    let mut settings = self.settings.lock().unwrap();
                                    settings.update_link(&link.id, edit_name, link.enabled);
                                    let _ = settings.save();
                                    
                                    let mut state = self.sync_state.lock().unwrap();
                                    state.edit_link_id = None;
                                }
                                
                                if ui.button("✗").clicked() {
                                    let mut state = self.sync_state.lock().unwrap();
                                    state.edit_link_id = None;
                                }
                            } else {
                                // Display mode
                                ui.label(&link.name);
                                ui.label(egui::RichText::new(format!("[{}]", link.link_type.display_name())).weak().small());
                                
                                if let Some(last_synced) = &link.last_synced {
                                    ui.label(egui::RichText::new(format!("Last sync: {}", last_synced)).weak().small());
                                }
                                
                                // Edit button
                                if ui.small_button("✏").clicked() {
                                    let mut state = self.sync_state.lock().unwrap();
                                    state.edit_link_id = Some(link.id.clone());
                                    state.edit_link_name = link.name.clone();
                                }
                                
                                // Delete button
                                if ui.small_button("🗑").clicked() {
                                    link_to_delete = Some(link.id.clone());
                                }
                            }
                        });
                    }
                    
                    // Process delete outside the loop
                    if let Some(id) = link_to_delete {
                        let mut settings = self.settings.lock().unwrap();
                        settings.remove_link(&id);
                        let _ = settings.save();
                    }
                });
        }
        
        // Sync results
        if !sync_results.is_empty() {
            ui.add_space(spacing::SPACE_10);
            ui.separator();
            ui.label(egui::RichText::new("Sync Results").strong());
            
            let updated = sync_results.iter().filter(|r| r.status == SyncStatus::Updated).count();
            let new = sync_results.iter().filter(|r| r.status == SyncStatus::NewDownloaded).count();
            let up_to_date = sync_results.iter().filter(|r| r.status == SyncStatus::AlreadyUpToDate).count();
            let failed = sync_results.iter().filter(|r| r.status == SyncStatus::Failed).count();
            
            ui.horizontal(|ui| {
                if updated > 0 {
                    ui.label(egui::RichText::new(format!("📥 {} updated", updated)).color(colors::SUCCESS));
                }
                if new > 0 {
                    ui.label(egui::RichText::new(format!("🆕 {} new", new)).color(colors::INFO));
                }
                if up_to_date > 0 {
                    ui.label(egui::RichText::new(format!("✓ {} up to date", up_to_date)).color(egui::Color32::GRAY));
                }
                if failed > 0 {
                    ui.label(egui::RichText::new(format!("❌ {} failed", failed)).color(colors::ERROR));
                }
            });
            
            egui::ScrollArea::vertical()
                .id_source("sync_results_scroll")
                .max_height(150.0)
                .show(ui, |ui: &mut egui::Ui| {
                    for result in &sync_results {
                        let (icon, color) = match result.status {
                            SyncStatus::Updated => ("📥", colors::SUCCESS),
                            SyncStatus::NewDownloaded => ("🆕", colors::INFO),
                            SyncStatus::AlreadyUpToDate => ("✓", egui::Color32::GRAY),
                            SyncStatus::Failed => ("❌", colors::ERROR),
                            SyncStatus::Skipped => ("⏭", egui::Color32::from_rgb(150, 150, 0)),
                        };
                        ui.label(egui::RichText::new(format!("{} {}", icon, result.message)).color(color).small());
                    }
                });
        }
        
        // Show sync message
        if let Some(msg) = sync_message {
            ui.add_space(spacing::SPACE_5);
            let color = if msg.contains("Error") || msg.contains("failed") {
                colors::ERROR
            } else {
                colors::SUCCESS
            };
            ui.label(egui::RichText::new(msg).color(color));
        }
    }

    fn render_add_link_dialog(&mut self, ui: &mut egui::Ui, _ctx: &egui::Context) {
        egui::Frame::default()
            .fill(egui::Color32::from_rgb(245, 245, 245))
            .inner_margin(10.0)
            .rounding(spacing::SPACE_5)
            .stroke(egui::Stroke::new(1.0, egui::Color32::GRAY))
            .show(ui, |ui| {
                ui.label(egui::RichText::new("Add New Link").strong());
                ui.add_space(spacing::SPACE_5);
                
                // URL input
                ui.horizontal(|ui| {
                    ui.label("URL / ID:");
                    let mut url = {
                        let state = self.sync_state.lock().unwrap();
                        state.add_url_input.clone()
                    };
                    if ui.add(egui::TextEdit::singleline(&mut url).desired_width(400.0)).changed() {
                        let mut state = self.sync_state.lock().unwrap();
                        state.add_url_input = url;
                    }
                });
                
                // Detect URL type
                let url_type = {
                    let state = self.sync_state.lock().unwrap();
                    self.detect_url_type(&state.add_url_input)
                };
                
                // Show detected type
                match &url_type {
                    UrlType::MoxfieldDeck(id) => {
                        ui.label(egui::RichText::new(format!("✓ Moxfield Deck: {}", id)).color(colors::SUCCESS));
                    }
                    UrlType::MoxfieldUser(username) => {
                        ui.label(egui::RichText::new(format!("✓ Moxfield User: {} (all decks)", username)).color(colors::SUCCESS));
                    }
                    UrlType::ArchidektDeck(id) => {
                        ui.label(egui::RichText::new(format!("✓ Archidekt Deck: {}", id)).color(colors::SUCCESS));
                    }
                    UrlType::DeckstatsDeck(owner, deck) => {
                        ui.label(egui::RichText::new(format!("✓ Deckstats Deck: {}/{}", owner, deck)).color(colors::SUCCESS));
                    }
                    UrlType::MamoDeck(uuid) => {
                        ui.label(egui::RichText::new(format!("✓ MaMo Deck: {}", uuid)).color(colors::SUCCESS));
                    }
                    UrlType::MamoUser(username) => {
                        ui.label(egui::RichText::new(format!("✓ MaMo User: {} (all decks)", username)).color(colors::SUCCESS));
                    }
                    UrlType::Unknown => {
                        ui.label(egui::RichText::new("⚠ Unknown URL format").color(egui::Color32::from_rgb(200, 100, 0)));
                    }
                    UrlType::Empty => {}
                }
                
                // Name input
                ui.horizontal(|ui| {
                    ui.label("Name:");
                    let mut name = {
                        let state = self.sync_state.lock().unwrap();
                        state.add_name_input.clone()
                    };
                    if ui.add(egui::TextEdit::singleline(&mut name).desired_width(300.0).hint_text("Optional - auto-detected if empty")).changed() {
                        let mut state = self.sync_state.lock().unwrap();
                        state.add_name_input = name;
                    }
                });
                
                ui.add_space(spacing::SPACE_5);
                
                // Buttons
                ui.horizontal(|ui| {
                    let can_add = !matches!(url_type, UrlType::Empty | UrlType::Unknown);
                    
                    if ui.add_enabled(can_add, egui::Button::new("Add")).clicked() {
                        self.add_saved_link(&url_type);
                    }
                    
                    if ui.button("Cancel").clicked() {
                        let mut state = self.sync_state.lock().unwrap();
                        state.show_add_dialog = false;
                    }
                });
            });
    }

    fn add_saved_link(&mut self, url_type: &UrlType) {
        let (name_input, _url_input) = {
            let state = self.sync_state.lock().unwrap();
            (state.add_name_input.clone(), state.add_url_input.clone())
        };
        
        let link = match url_type {
            UrlType::MoxfieldDeck(id) => {
                let name = if name_input.is_empty() { 
                    format!("Moxfield Deck {}", id) 
                } else { 
                    name_input 
                };
                SavedLink::new(name, SavedLinkType::MoxfieldDeck, id.clone())
            }
            UrlType::MoxfieldUser(username) => {
                let name = if name_input.is_empty() { 
                    format!("Moxfield User: {}", username) 
                } else { 
                    name_input 
                };
                SavedLink::new(name, SavedLinkType::MoxfieldUser, username.clone())
            }
            UrlType::ArchidektDeck(id) => {
                let name = if name_input.is_empty() { 
                    format!("Archidekt Deck {}", id) 
                } else { 
                    name_input 
                };
                SavedLink::new(name, SavedLinkType::ArchidektDeck, id.clone())
            }
            UrlType::DeckstatsDeck(owner, deck) => {
                let name = if name_input.is_empty() { 
                    format!("Deckstats Deck {}", deck) 
                } else { 
                    name_input 
                };
                SavedLink::new_deckstats(name, owner.clone(), deck.clone())
            }
            UrlType::MamoDeck(uuid) => {
                let name = if name_input.is_empty() { 
                    format!("MaMo Deck {}", &uuid[..8]) 
                } else { 
                    name_input 
                };
                SavedLink::new(name, SavedLinkType::MamoDeck, uuid.clone())
            }
            _ => return,
        };
        
        {
            let mut settings = self.settings.lock().unwrap();
            settings.add_link(link);
            let _ = settings.save();
        }
        
        {
            let mut state = self.sync_state.lock().unwrap();
            state.show_add_dialog = false;
            state.add_url_input.clear();
            state.add_name_input.clear();
        }
    }

    fn push_local_decks(&mut self, ctx: &egui::Context) {
        let sync_state_clone = Arc::clone(&self.sync_state);
        let ctx_clone = ctx.clone();
        {
            let mut state = self.sync_state.lock().unwrap();
            state.is_syncing = true;
            state.sync_message = Some("Pushing local decks to MaMo...".to_string());
        }
        tokio::spawn(async move {
            let message = match crate::deck::push_local_decks_as_reference().await {
                Ok(summary) => summary.message(),
                Err(e) => format!("Push failed: {}", e),
            };
            {
                let mut state = sync_state_clone.lock().unwrap();
                state.is_syncing = false;
                state.sync_message = Some(message);
            }
            ctx_clone.request_repaint();
        });
    }

    fn sync_all_decks(&mut self, ctx: &egui::Context) {
        let settings_clone = Arc::clone(&self.settings);
        let sync_state_clone = Arc::clone(&self.sync_state);
        let ctx_clone = ctx.clone();
        
        // Get enabled links
        let links: Vec<SavedLink> = {
            let settings = self.settings.lock().unwrap();
            settings.get_enabled_links().iter().map(|l| (*l).clone()).collect()
        };
        
        if links.is_empty() {
            let mut state = self.sync_state.lock().unwrap();
            state.sync_message = Some("No enabled links to sync".to_string());
            return;
        }
        
        {
            let mut state = self.sync_state.lock().unwrap();
            state.is_syncing = true;
            state.sync_results.clear();
            state.sync_message = Some(format!("Syncing {} link(s)...", links.len()));
        }
        
        tokio::spawn(async move {
            let mut all_results = Vec::new();
            
            for link in &links {
                let results = match link.link_type {
                    SavedLinkType::MoxfieldDeck => {
                        match sync_moxfield_deck(&link.url).await {
                            Ok(result) => vec![result],
                            Err(e) => vec![DeckSyncResult::failed(link.name.clone(), e.to_string())],
                        }
                    }
                    SavedLinkType::MoxfieldUser => {
                        match sync_moxfield_user_decks(&link.url).await {
                            Ok(results) => results,
                            Err(e) => vec![DeckSyncResult::failed(link.name.clone(), e.to_string())],
                        }
                    }
                    SavedLinkType::ArchidektDeck => {
                        match sync_archidekt_deck(&link.url).await {
                            Ok(result) => vec![result],
                            Err(e) => vec![DeckSyncResult::failed(link.name.clone(), e.to_string())],
                        }
                    }
                    SavedLinkType::DeckstatsDeck => {
                        let owner_id = link.owner_id.as_deref().unwrap_or("");
                        match sync_deckstats_deck(owner_id, &link.url).await {
                            Ok(result) => vec![result],
                            Err(e) => vec![DeckSyncResult::failed(link.name.clone(), e.to_string())],
                        }
                    }
                    SavedLinkType::MamoDeck => {
                        match sync_mamo_deck(&link.url).await {
                            Ok(result) => vec![result],
                            Err(e) => vec![DeckSyncResult::failed(link.name.clone(), e.to_string())],
                        }
                    }
                };
                
                all_results.extend(results);
                
                // Mark link as synced
                {
                    let mut settings = settings_clone.lock().unwrap();
                    settings.mark_link_synced(&link.id);
                    let _ = settings.save();
                }
            }
            
            let updated = all_results.iter().filter(|r| r.status == SyncStatus::Updated).count();
            let new = all_results.iter().filter(|r| r.status == SyncStatus::NewDownloaded).count();
            let failed = all_results.iter().filter(|r| r.status == SyncStatus::Failed).count();

            let push_local = settings_clone.lock().unwrap().sync_as_reference_decks;
            let local_note = if push_local {
                match crate::deck::push_local_decks_as_reference().await {
                    Ok(summary) => format!(" | {}", summary.message()),
                    Err(e) => format!(" | Local deck push failed: {}", e),
                }
            } else {
                String::new()
            };
            
            {
                let mut state = sync_state_clone.lock().unwrap();
                state.is_syncing = false;
                state.sync_results = all_results;
                state.sync_message = Some(format!(
                    "Sync complete: {} updated, {} new, {} failed{}",
                    updated, new, failed, local_note
                ));
            }
            
            ctx_clone.request_repaint();
        });
    }

    fn save_gamelog_directory(&mut self) {
        let directory_input = {
            let state = self.gamelog_state.lock().unwrap();
            state.directory_input.clone()
        };
        
        // Validate and save
        let valid = validate_directory(&directory_input).unwrap_or(false);
        
        {
            let mut state = self.gamelog_state.lock().unwrap();
            state.directory_valid = valid;
            
            if valid {
                // Update file count
                let config = GameLogConfig {
                    watch_directory: directory_input.clone(),
                    ..Default::default()
                };
                state.file_count = scan_directory(&config).ok().map(|f| f.len());
            }
        }
        
        // Save to settings
        {
            let mut settings = self.settings.lock().unwrap();
            settings.gamelog_config.watch_directory = directory_input;
            let _ = settings.save();
        }
        
        let mut state = self.gamelog_state.lock().unwrap();
        if valid {
            state.status_message = Some("Directory saved successfully".to_string());
        } else {
            state.status_message = Some("Error: Directory is not valid or accessible".to_string());
        }
    }

    fn start_gamelog_scan(&mut self, ctx: &egui::Context) {
        // Claim the shared scan slot — if the auto-scan path already holds it, don't spawn a
        // second concurrent process_new_logs_with_filter call (that used to cause duplicate
        // overlapping scans and nondeterministic play_session flicker). Our intent to resolve
        // play_session is still recorded, so whichever scan is currently running will honor it.
        if !self.scan_slot.try_begin(true) {
            let mut state = self.gamelog_state.lock().unwrap();
            state.status_message = Some("A scan is already running — it'll finish shortly.".to_string());
            return;
        }

        let gamelog_state = Arc::clone(&self.gamelog_state);
        let settings = Arc::clone(&self.settings);
        let play_session = Arc::clone(&self.play_session);
        let scan_slot = self.scan_slot.clone();
        let ctx_clone = ctx.clone();

        // Get filter options
        let filter_options = {
            let state = gamelog_state.lock().unwrap();
            GameLogFilterOptions {
                days_filter: state.days_filter,
                deck_filter: state.selected_deck_filters.clone(),
            }
        };

        // Mark as scanning
        {
            let mut state = gamelog_state.lock().unwrap();
            state.is_scanning = true;
            state.status_message = Some("Scanning for new game logs...".to_string());
            state.scan_results.clear();
        }
        *play_session.lock().unwrap() = PlaySession::Uploading;

        tokio::spawn(async move {
            let config = {
                let settings = settings.lock().unwrap();
                settings.gamelog_config.clone()
            };

            let processed_files = {
                let state = gamelog_state.lock().unwrap();
                Arc::new(Mutex::new(state.processed_files.clone()))
            };

            let result = process_new_logs_with_filter(&config, &processed_files, &filter_options).await;
            let should_resolve = scan_slot.finish();

            {
                let mut state = gamelog_state.lock().unwrap();
                state.is_scanning = false;

                match result {
                    Ok(summary) => {
                        // Clone results before moving
                        let results = summary.results.clone();
                        state.scan_results = results;

                        // Update processed files
                        let new_processed = processed_files.lock().unwrap().clone();
                        state.processed_files = new_processed.clone();

                        // Save processed files to disk
                        let _ = save_processed_files(&new_processed);

                        if summary.new_files == 0 {
                            state.status_message = Some("No new files to process".to_string());
                        } else {
                            state.status_message = Some(format!(
                                "Scan complete: {} new files, {} uploaded, {} failed",
                                summary.new_files, summary.successfully_uploaded, summary.failed_uploads
                            ));
                        }

                        if should_resolve {
                            *play_session.lock().unwrap() = if let Some(uploaded) =
                                summary.results.iter().find(|r| r.success)
                            {
                                PlaySession::Uploaded {
                                    deck_id: uploaded.resolved_deck_id.clone(),
                                    deck_name: uploaded.deck_identifier.clone(),
                                    filename: uploaded.filename.clone(),
                                    stats: uploaded.stats.clone(),
                                }
                            } else if let Some(failed) = summary.results.iter().find(|r| !r.success) {
                                PlaySession::upload_issue(failed.message.clone())
                            } else {
                                PlaySession::Watching
                            };
                        }

                        state.last_scan_summary = Some(summary);
                    }
                    Err(e) => {
                        state.status_message = Some(format!("Error: {}", e));
                        if should_resolve {
                            *play_session.lock().unwrap() = PlaySession::upload_issue(e.to_string());
                        }
                    }
                }
            }

            ctx_clone.request_repaint();
        });
    }

    /// Trigger backend re-parse of all parse_failed game logs for the current user.
    fn start_reparse_failed(&mut self, ctx: &egui::Context) {
        let gamelog_state = Arc::clone(&self.gamelog_state);
        let settings = Arc::clone(&self.settings);
        let ctx_clone = ctx.clone();

        {
            let mut state = gamelog_state.lock().unwrap();
            state.is_retrying_failed = true;
            state.reparse_status = None;
        }

        let rt = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            rt.block_on(async move {
                let (api_url, auth_token) = {
                    let settings = settings.lock().unwrap();
                    (
                        settings.gamelog_config.api_url.clone(),
                        settings.gamelog_config.auth_token.clone(),
                    )
                };

                let result = match auth_token {
                    Some(token) => crate::gamelog::reparse_failed_logs(&api_url, &token).await,
                    None => Err(anyhow::anyhow!("No auth token configured")),
                };

                {
                    let mut state = gamelog_state.lock().unwrap();
                    state.is_retrying_failed = false;
                    state.reparse_status = Some(match result {
                        Ok((reparsed, still_failed, total)) => {
                            if total == 0 {
                                "No failed logs found".to_string()
                            } else {
                                format!("Re-parsed {}/{} logs ({} still failed)", reparsed, total, still_failed)
                            }
                        }
                        Err(e) => format!("Error: {}", e),
                    });
                }

                ctx_clone.request_repaint();
            });
        });
    }

    /// Start an automatic gamelog scan (no filters, triggered by Forge process tracking)
    /// `is_final_scan` distinguishes the "Forge just closed" scan (which should drive the Play
    /// tab's timeline through Scanning/Uploading/Uploaded) from the periodic every-5-minutes
    /// scan that runs *while Forge is still open* — that one is incidental housekeeping for a
    /// multi-game sitting, not "the game just ended", so it must not yank the strip away from
    /// Playing while the game is still genuinely in progress.
    fn start_auto_gamelog_scan(&mut self, ctx: &egui::Context, is_final_scan: bool) {
        // Claim the shared scan slot. If a periodic scan already holds it when Forge closes
        // (is_final_scan=true), we don't spawn a second overlapping scan — but `is_final_scan`
        // is still recorded as a pending resolution, so the periodic scan already in flight
        // will resolve play_session with its own results when it finishes, instead of leaving
        // the Play tab's timeline stuck on "Scanning" forever.
        if !self.scan_slot.try_begin(is_final_scan) {
            return;
        }

        let gamelog_state = Arc::clone(&self.gamelog_state);
        let settings = Arc::clone(&self.settings);
        let activity_log = Arc::clone(&self.activity_log);
        let play_session = Arc::clone(&self.play_session);
        let scan_slot = self.scan_slot.clone();
        let ctx_clone = ctx.clone();

        // Mark as scanning
        {
            let mut state = gamelog_state.lock().unwrap();
            state.is_scanning = true;
        }

        // No filters for auto-scan - scan all new logs
        let filter_options = GameLogFilterOptions {
            days_filter: 0,
            deck_filter: HashSet::new(),
        };
        
        tokio::spawn(async move {
            let config = {
                let settings = settings.lock().unwrap();
                settings.gamelog_config.clone()
            };
            
            let processed_files = {
                let state = gamelog_state.lock().unwrap();
                Arc::new(Mutex::new(state.processed_files.clone()))
            };
            
            let result = process_new_logs_with_filter(&config, &processed_files, &filter_options).await;
            let scenario_syncs = if config.auth_token.is_some() {
                crate::gamelog::sync_all_scenario_files(&config).await.ok()
            } else {
                None
            };
            let should_resolve = scan_slot.finish();

            {
                let mut state = gamelog_state.lock().unwrap();
                state.is_scanning = false;

                match result {
                    Ok(summary) => {
                        state.scan_results = summary.results.clone();

                        // Back off the periodic interval when a scan uploads nothing and
                        // has failures (e.g. backend down); reset as soon as anything
                        // actually gets through, or a scan comes back clean.
                        if summary.failed_uploads > 0 && summary.successfully_uploaded == 0 {
                            state.consecutive_auto_scan_failures =
                                state.consecutive_auto_scan_failures.saturating_add(1);
                        } else {
                            state.consecutive_auto_scan_failures = 0;
                        }

                        // Update processed files
                        let new_processed = processed_files.lock().unwrap().clone();
                        state.processed_files = new_processed.clone();
                        let _ = save_processed_files(&new_processed);
                        
                        // Log to activity
                        let auth_expired = summary
                            .results
                            .iter()
                            .any(|r| !r.success && friendly_upload_error(&r.message).1);
                        let already_logged = state.auth_expired_logged;
                        state.auth_expired_logged = auth_expired;
                        if summary.auth_missing {
                            // Not connected — gentle hint, not a red error
                            if summary.new_files > 0 {
                                if let Ok(mut log) = activity_log.lock() {
                                    log.log_info(format!(
                                        "\u{1F4CB} {} game log(s) waiting — connect your MaMo account in Setup to upload",
                                        summary.new_files
                                    ));
                                }
                            }
                        } else if summary.new_files > 0 || summary.failed_uploads > 0 {
                            if let Ok(mut log) = activity_log.lock() {
                                if auth_expired {
                                    // Plain sentence + next step instead of the raw sentinel; once
                                    // per expiry, not once per scan cycle.
                                    if !already_logged {
                                        log.log_error(format!(
                                            "\u{1F511} Your MaMo connection expired — {} game log(s) are waiting. Open Setup and click Reconnect to upload them.",
                                            summary.failed_uploads.max(summary.new_files)
                                        ));
                                    }
                                } else if summary.failed_uploads > 0 && summary.successfully_uploaded == 0 {
                                    // All failed — find first distinct error message
                                    let first_error = summary.results.iter()
                                        .find(|r| !r.success)
                                        .map(|r| r.message.as_str())
                                        .unwrap_or("Unknown error");
                                    log.log_error(format!(
                                        "\u{1F4CB} Auto-scan: {} new files, 0 uploaded, {} failed — {}",
                                        summary.new_files, summary.failed_uploads, first_error
                                    ));
                                } else if summary.failed_uploads > 0 {
                                    // Partial failure
                                    let first_error = summary.results.iter()
                                        .find(|r| !r.success)
                                        .map(|r| r.message.as_str())
                                        .unwrap_or("Unknown error");
                                    log.log_success(format!(
                                        "\u{1F4CB} Auto-scan: {} new files, {} uploaded, {} failed — {}",
                                        summary.new_files, summary.successfully_uploaded, summary.failed_uploads, first_error
                                    ));
                                } else {
                                    log.log_success(format!(
                                        "\u{1F4CB} Auto-scan: {} new files, {} uploaded, {} failed",
                                        summary.new_files, summary.successfully_uploaded, summary.failed_uploads
                                    ));
                                }
                            }
                        }

                        // Also log synchronized Forge scenarios if any were processed
                        if let Some(syncs) = scenario_syncs {
                            if !syncs.is_empty() {
                                if let Ok(mut log) = activity_log.lock() {
                                    log.log_success(format!(
                                        "\u{1F3AE} Scenario Sync: {} scenario(s) synchronized back to MaMo",
                                        syncs.len()
                                    ));
                                }
                            }
                        }

                        if should_resolve {
                            *play_session.lock().unwrap() = if let Some(uploaded) =
                                summary.results.iter().find(|r| r.success)
                            {
                                PlaySession::Uploaded {
                                    deck_id: uploaded.resolved_deck_id.clone(),
                                    deck_name: uploaded.deck_identifier.clone(),
                                    filename: uploaded.filename.clone(),
                                    stats: uploaded.stats.clone(),
                                }
                            } else if let Some(failed) = summary.results.iter().find(|r| !r.success) {
                                PlaySession::upload_issue(failed.message.clone())
                            } else {
                                // Nothing new found this scan — back to idle.
                                PlaySession::Watching
                            };
                        }

                        state.last_scan_summary = Some(summary);
                    }
                    Err(e) => {
                        state.consecutive_auto_scan_failures =
                            state.consecutive_auto_scan_failures.saturating_add(1);
                        if let Ok(mut log) = activity_log.lock() {
                            log.log_error(format!("Auto-scan error: {}", e));
                        }
                        if should_resolve {
                            *play_session.lock().unwrap() = PlaySession::upload_issue(e.to_string());
                        }
                    }
                }
            }

            ctx_clone.request_repaint();
        });
    }

    fn clear_processed_history(&mut self) {
        {
            let mut state = self.gamelog_state.lock().unwrap();
            state.processed_files.clear();
            state.scan_results.clear();
            state.status_message = Some("Processed history cleared".to_string());
        }
        
        // Save empty set to disk
        let _ = save_processed_files(&HashSet::new());
    }

    // ==================== Deck Mapping ====================

    fn render_deck_mapping_section(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let (user_decks, is_fetching, deck_mappings, deck_search_filter) = {
            let state = self.gamelog_state.lock().unwrap();
            (
                state.user_decks.clone(),
                state.is_fetching_decks,
                state.deck_mappings.clone(),
                state.deck_search_filter.clone(),
            )
        };
        
        ui.group(|ui| {
            ui.label(egui::RichText::new("🎯 Deck Mapping").strong());
            ui.add_space(spacing::SPACE_5);
            ui.label(egui::RichText::new("Map deck names from game logs to your MaMo decks.").small().weak());
            ui.add_space(spacing::SPACE_5);
            
            ui.horizontal(|ui| {
                if ui.add_enabled(!is_fetching, egui::Button::new("🔄 Fetch My Decks")).clicked() {
                    self.fetch_my_mamo_decks(ctx);
                }
                
                if is_fetching {
                    ui.spinner();
                    ui.label("Fetching...");
                } else {
                    ui.label(format!("{} decks loaded", user_decks.len()));
                }
            });
            
            // Show all loaded decks in a collapsible section
            if !user_decks.is_empty() {
                egui::CollapsingHeader::new("📋 My Decks")
                    .default_open(false)
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(150.0)
                            .show(ui, |ui| {
                                for deck in &user_decks {
                                    let colors = deck.color_identity.as_ref()
                                        .map(|c| c.join(""))
                                        .unwrap_or_else(|| "C".to_string());
                                    ui.label(format!("• {} [{}]", deck.deck_name, colors));
                                }
                            });
                    });
            }
            
            // Show current mappings
            if !deck_mappings.mappings.is_empty() {
                ui.add_space(spacing::SPACE_5);
                ui.label(egui::RichText::new("Current Mappings:").small());
                
                egui::ScrollArea::vertical()
                    .max_height(100.0)
                    .show(ui, |ui| {
                        let mappings_to_remove: Vec<String> = {
                            let mut to_remove = Vec::new();
                            for (log_name, deck_id) in &deck_mappings.mappings {
                                ui.horizontal(|ui| {
                                    // Find deck name for this ID
                                    let deck_name = user_decks.iter()
                                        .find(|d| &d.deck_id == deck_id)
                                        .map(|d| d.deck_name.as_str())
                                        .unwrap_or("(Unknown deck)");
                                    
                                    ui.label(format!("\"{}\"", log_name));
                                    ui.label("→");
                                    ui.label(egui::RichText::new(deck_name).color(colors::SUCCESS));
                                    
                                    if ui.small_button("✕").clicked() {
                                        to_remove.push(log_name.clone());
                                    }
                                });
                            }
                            to_remove
                        };
                        
                        // Remove mappings outside the borrow
                        if !mappings_to_remove.is_empty() {
                            let mut state = self.gamelog_state.lock().unwrap();
                            for name in mappings_to_remove {
                                state.deck_mappings.remove_mapping(&name);
                            }
                            let _ = state.deck_mappings.save();
                        }
                    });
            }
            
            // Add new mapping section
            if !user_decks.is_empty() {
                ui.add_space(spacing::SPACE_5);
                ui.separator();
                ui.label(egui::RichText::new("Add New Mapping:").small());
                
                ui.horizontal(|ui| {
                    ui.label("Deck name in logs:");
                    let mut mapping_name = {
                        let state = self.gamelog_state.lock().unwrap();
                        state.mapping_deck_name.clone().unwrap_or_default()
                    };
                    if ui.text_edit_singleline(&mut mapping_name).changed() {
                        let mut state = self.gamelog_state.lock().unwrap();
                        state.mapping_deck_name = if mapping_name.is_empty() { None } else { Some(mapping_name) };
                    }
                });
                
                // Show suggested matches if we have a deck name
                let mapping_deck_name = {
                    let state = self.gamelog_state.lock().unwrap();
                    state.mapping_deck_name.clone()
                };
                
                if let Some(ref name) = mapping_deck_name {
                    if !name.is_empty() {
                        let suggestions = suggest_deck_matches(name, &user_decks, 5);
                        
                        if !suggestions.is_empty() {
                            ui.label(egui::RichText::new("Suggested matches:").small().weak());
                            
                            for suggestion in suggestions {
                                let score_pct = (suggestion.score * 100.0) as u32;
                                let label = format!("{} ({}%)", suggestion.deck.deck_name, score_pct);
                                
                                if ui.button(&label).clicked() {
                                    // Save the mapping
                                    {
                                        let mut state = self.gamelog_state.lock().unwrap();
                                        state.deck_mappings.set_mapping(name, &suggestion.deck.deck_id);
                                        let _ = state.deck_mappings.save();
                                        state.mapping_deck_name = None;
                                        state.status_message = Some(format!(
                                            "Mapped \"{}\" → \"{}\"", 
                                            name, 
                                            suggestion.deck.deck_name
                                        ));
                                    }
                                }
                            }
                        }
                        
                        // Also show full deck list with search
                        ui.add_space(spacing::SPACE_5);
                        ui.horizontal(|ui| {
                            ui.label("Search:");
                            let mut filter = deck_search_filter.clone();
                            if ui.text_edit_singleline(&mut filter).changed() {
                                let mut state = self.gamelog_state.lock().unwrap();
                                state.deck_search_filter = filter;
                            }
                        });
                        
                        let filter_lower = deck_search_filter.to_lowercase();
                        let filtered_decks: Vec<_> = user_decks.iter()
                            .filter(|d| {
                                filter_lower.is_empty() || 
                                d.deck_name.to_lowercase().contains(&filter_lower)
                                // Note: We only have commander IDs, not names, so we can only filter by deck name
                            })
                            .take(10)
                            .collect();
                        
                        if !filtered_decks.is_empty() {
                            egui::ScrollArea::vertical()
                                .max_height(150.0)
                                .show(ui, |ui| {
                                    for deck in filtered_decks {
                                        // Display deck name (commander names would require additional lookup)
                                        let deck_label = deck.deck_name.clone();
                                        
                                        if ui.button(&deck_label).clicked() {
                                            // Save the mapping
                                            {
                                                let mut state = self.gamelog_state.lock().unwrap();
                                                state.deck_mappings.set_mapping(name, &deck.deck_id);
                                                let _ = state.deck_mappings.save();
                                                state.mapping_deck_name = None;
                                                state.status_message = Some(format!(
                                                    "Mapped \"{}\" → \"{}\"", 
                                                    name, 
                                                    deck.deck_name
                                                ));
                                            }
                                        }
                                    }
                                });
                        }
                    }
                }
            }
        });
    }

    fn fetch_my_mamo_decks(&mut self, ctx: &egui::Context) {
        let gamelog_state = Arc::clone(&self.gamelog_state);
        let settings = Arc::clone(&self.settings);
        let ctx_clone = ctx.clone();
        
        // Mark as fetching
        {
            let mut state = gamelog_state.lock().unwrap();
            state.is_fetching_decks = true;
        }
        
        tokio::spawn(async move {
            let config = {
                let settings = settings.lock().unwrap();
                settings.gamelog_config.clone()
            };
            
            let result = fetch_my_decks(&config).await;
            
            {
                let mut state = gamelog_state.lock().unwrap();
                state.is_fetching_decks = false;
                
                match result {
                    Ok(decks) => {
                        // Save to cache
                        if let Err(e) = save_cached_decks(&decks) {
                            log::warn!("Failed to cache decks: {}", e);
                        }
                        state.user_decks = decks;
                        state.status_message = Some(format!("Loaded {} decks from MaMo", state.user_decks.len()));
                    }
                    Err(e) => {
                        state.status_message = Some(format!("Failed to fetch decks: {}", e));
                    }
                }
            }
            
            ctx_clone.request_repaint();
        });
    }

    /// Fetch the saved scenarios for `deck_id` and show them in the Play tab's scenario
    /// picker — mirrors `fetch_my_mamo_decks` above, scoped to one deck.
    fn fetch_scenarios_for_deck(&mut self, deck_id: String, ctx: &egui::Context) {
        let scenario_picker = Arc::clone(&self.scenario_picker);
        let settings = Arc::clone(&self.settings);
        let ctx_clone = ctx.clone();

        {
            let mut picker = scenario_picker.lock().unwrap();
            picker.deck_id = Some(deck_id.clone());
            picker.scenarios.clear();
            picker.is_loading = true;
            picker.error_message = None;
        }

        tokio::spawn(async move {
            let config = {
                let settings = settings.lock().unwrap();
                settings.gamelog_config.clone()
            };

            let result = crate::gamelog::fetch_deck_scenarios(&config, &deck_id).await;

            {
                let mut picker = scenario_picker.lock().unwrap();
                // The user may have selected a different deck while this was in flight —
                // drop a stale response instead of showing scenarios for the wrong deck.
                if picker.deck_id.as_deref() != Some(deck_id.as_str()) {
                    return;
                }
                picker.is_loading = false;

                match result {
                    Ok(scenarios) => {
                        picker.scenarios = scenarios
                            .into_iter()
                            .filter(|s| s.playable_in_forge())
                            .collect();
                    }
                    Err(e) => {
                        picker.error_message = Some(format!("Failed to fetch scenarios: {}", e));
                    }
                }
            }

            ctx_clone.request_repaint();
        });
    }

    /// Renders the "Scenarios" list under the deck picker for whichever deck is selected —
    /// one row per Forge-playable saved scenario, each with its own "▶ Play in Forge" button.
    /// No-op if no deck is selected (nothing to show).
    fn render_scenario_picker(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(deck) = self.selected_account_deck.clone() else {
            return;
        };

        let (is_loading, scenarios, error_message) = {
            let picker = self.scenario_picker.lock().unwrap();
            (picker.is_loading, picker.scenarios.clone(), picker.error_message.clone())
        };

        ui.add_space(spacing::SPACE_6);
        ui.group(|ui| {
            ui.label(egui::RichText::new("Scenarios").strong().small());
            if is_loading {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(egui::RichText::new("Loading scenarios…").small());
                });
            } else if let Some(err) = error_message {
                ui.label(egui::RichText::new(err).small().color(colors::ERROR));
            } else if scenarios.is_empty() {
                ui.label(
                    egui::RichText::new(
                        "No Starting Hand / Perfect Game scenarios with a filled opening hand for this deck yet."
                    )
                    .small()
                    .color(egui::Color32::GRAY),
                );
            } else {
                let is_launching = *self.is_launching_selected_deck.lock().unwrap();
                for scenario in &scenarios {
                    ui.horizontal(|ui| {
                        ui.label(&scenario.name);
                        if ui.add_enabled(!is_launching, egui::Button::new("▶ Play in Forge")).clicked() {
                            self.request_forge_launch(
                                PendingForgeLaunch::Scenario {
                                    deck_id: deck.deck_id.clone(),
                                    scenario_id: scenario.id.clone(),
                                    scenario_name: scenario.name.clone(),
                                },
                                ctx,
                            );
                        }
                    });
                }
            }
        });
    }

    // ==================== Setup Tab ====================
    // Journey 1: connect your MaMo account, configure Forge, keep both Forge and the
    // Connector itself up to date. Everything here is account/install management — the rarer,
    // "set it up once and mostly forget it" side of things, as opposed to Play's day-to-day use.

    /// The "MaMo account" connect/disconnect/token-paste block — shared by the Setup tab and
    /// the first-run wizard's `ConnectAccount` step, so there's one implementation instead of
    /// the two the Setup tab used to be the only home for (the wizard never asked for account
    /// connection at all before).
    /// Status of the MaMo MCP tokens kept on this computer, and removing them from it. Creating a token
    /// happens on the MaMo website (it hands over a one-time code through a mamoConnector:// link);
    /// revoking one everywhere is done there too.
    fn render_agent_access_section(&mut self, ui: &mut egui::Ui) {
        use crate::agent_access::{expiry_state, ExpiryState, TokenKind};

        let tokens: Vec<(TokenKind, Option<crate::agent_access::AgentTokenInfo>)> = {
            let settings = self.settings.lock().unwrap();
            TokenKind::ALL
                .iter()
                .map(|kind| (*kind, settings.agent_access.get(*kind).cloned()))
                .collect()
        };
        let mut remove: Option<TokenKind> = None;

        ui.group(|ui| {
            ui.label(egui::RichText::new("AI agent access").strong().size(type_scale::SUBHEADING));
            ui.add_space(spacing::SPACE_6);
            ui.label("Lets an AI agent on this computer use your MaMo account through the MaMo MCP server. Create the access on the MaMo website; this computer only keeps it.");
            ui.add_space(spacing::SPACE_5);

            for (kind, token) in &tokens {
                ui.horizontal(|ui| {
                    ui.label(kind.label());
                    match token {
                        None => render_status_pill(ui, "Not set up", PillStatus::Neutral),
                        Some(info) => {
                            match expiry_state(info.expires_at.as_deref(), chrono::Utc::now()) {
                                ExpiryState::Unknown => {
                                    render_status_pill(ui, "On this computer", PillStatus::Success)
                                }
                                ExpiryState::ValidUntil(day) => {
                                    render_status_pill(ui, &format!("On this computer, valid until {day}"), PillStatus::Success)
                                }
                                ExpiryState::Expired(day) => {
                                    render_status_pill(ui, &format!("Expired on {day}"), PillStatus::Warning)
                                }
                            }
                            if ui.button("Remove from this computer").clicked() {
                                remove = Some(*kind);
                            }
                        }
                    }
                });
            }
            ui.add_space(spacing::SPACE_5);
            ui.label(egui::RichText::new("Removing only deletes it from this computer. To switch an access off everywhere, revoke it on the MaMo website.").small().weak());
        });

        if let Some(kind) = remove {
            let outcome = {
                let mut settings = self.settings.lock().unwrap();
                let store = crate::secrets::agent_store(crate::secrets::AGENT_SERVICE);
                crate::agent_access::remove_token(store.as_ref(), &mut settings.agent_access, kind)
                    .and_then(|_| settings.save())
            };
            let mut state = self.settings_state.lock().unwrap();
            state.status_message = Some(match outcome {
                Ok(()) => format!("{} removed from this computer.", kind.label()),
                Err(e) => format!("Could not remove {}: {}", kind.label().to_lowercase(), e),
            });
        }
    }

    fn render_mamo_account_section(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let has_token = !self.settings_state.lock().unwrap().auth_token_input.is_empty();

        ui.group(|ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("MaMo account").strong().size(type_scale::SUBHEADING));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if has_token {
                        render_status_pill(ui, "Connected", PillStatus::Success);
                    } else {
                        render_status_pill(ui, "Not connected", PillStatus::Error);
                    }
                });
            });
            ui.add_space(spacing::SPACE_6);

            if has_token {
                ui.label("Game logs upload automatically, and your MaMo decks show up in Play.");
                ui.label(egui::RichText::new("Seeing an auth error? Your token may have been revoked — reconnect below.").small().weak());
                ui.add_space(spacing::SPACE_5);
                if ui.button("Disconnect").clicked() {
                    {
                        let mut state = self.settings_state.lock().unwrap();
                        state.auth_token_input.clear();
                    }
                    self.save_auth_token();
                }
                ui.add_space(spacing::SPACE_8);
            } else {
                ui.label("On the MaMo website, click the profile icon (top-right), then \"Connect Connector\".");
            }

            if ui.button(if has_token { "🌐 Reconnect via MaMo Website" } else { "🌐 Open MaMo Website" })
                .on_hover_text("Opens MaMo in your browser to retrieve a fresh API token")
                .clicked()
            {
                ctx.output_mut(|o| o.open_url = Some(egui::OpenUrl::new_tab(MAMO_WEBSITE_URL)));
            }
            ui.add_space(spacing::SPACE_8);
            ui.label(egui::RichText::new("Or paste a token directly:").small().weak());
            ui.horizontal(|ui| {
                let mut token_input = {
                    let state = self.settings_state.lock().unwrap();
                    state.auth_token_input.clone()
                };
                let response = ui.add(
                    egui::TextEdit::singleline(&mut token_input)
                        .desired_width(320.0)
                        .password(true)
                        .hint_text("Paste token here"),
                );
                if response.changed() {
                    let mut state = self.settings_state.lock().unwrap();
                    state.auth_token_input = token_input;
                }
                if ui.button("Save").clicked() {
                    self.save_auth_token();
                }
            });
        });
    }

    fn render_setup_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut scroll = egui::ScrollArea::vertical();
        if std::mem::take(&mut self.setup_scroll_to_account) {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        scroll.show(ui, |ui| {
            let (forge_path_input, forge_path_valid, status_message) = {
                let s = self.settings_state.lock().unwrap();
                (s.forge_path_input.clone(), s.forge_path_valid, s.status_message.clone())
            };

            // ── MaMo account ──────────────────────────────────────────────
            self.render_mamo_account_section(ui, ctx);

            ui.add_space(spacing::SPACE_12);

            // ── AI agent access ───────────────────────────────────────────
            self.render_agent_access_section(ui);

            ui.add_space(spacing::SPACE_12);

            // ── Forge ──────────────────────────────────────────────────────
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Forge").strong().size(type_scale::SUBHEADING));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if forge_path_valid {
                            let (forge_busy, forge_active) = {
                                let s = self.forge_update_check.lock().unwrap();
                                (s.busy, s.staged.is_some())
                            };
                            let downloading = self.forge_update_progress.lock().unwrap().is_some();
                            if downloading || forge_active {
                                render_status_pill(ui, "Updating", PillStatus::Neutral);
                            } else if forge_busy {
                                render_status_pill(ui, "Checking…", PillStatus::Neutral);
                            } else {
                                render_status_pill(ui, "Configured", PillStatus::Success);
                            }
                        } else {
                            render_status_pill(ui, "Not configured", PillStatus::Error);
                        }
                    });
                });
                ui.add_space(spacing::SPACE_6);

                ui.horizontal(|ui| {
                    ui.label("Path:");
                    let mut path_input = forge_path_input.clone();
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut path_input)
                            .desired_width(360.0)
                            .hint_text("Path to forge.exe, .jar, Forge.app, or a Forge directory"),
                    );
                    if response.changed() {
                        let mut state = self.settings_state.lock().unwrap();
                        state.forge_path_input = path_input.clone();
                        state.forge_path_valid = validate_forge_path(&path_input);
                    }
                    if !forge_path_input.is_empty() {
                        if forge_path_valid {
                            ui.label(egui::RichText::new("OK").color(colors::SUCCESS).small().strong());
                        } else {
                            ui.label(egui::RichText::new("Invalid").color(colors::ERROR).small().strong());
                        }
                    }
                });
                ui.add_space(spacing::SPACE_5);
                ui.horizontal(|ui| {
                    if ui.button("Auto-detect").clicked() {
                        if let Some(path) = get_default_forge_path() {
                            let path_str = path.to_string_lossy().to_string();
                            let mut state = self.settings_state.lock().unwrap();
                            state.forge_path_input = path_str.clone();
                            state.forge_path_valid = true;
                            state.status_message = Some(format!("Found Forge at: {}", path_str));
                        } else {
                            let mut state = self.settings_state.lock().unwrap();
                            state.status_message = Some("Could not find Forge installation automatically.".to_string());
                        }
                    }
                    if ui.button("Browse…").clicked() {
                        let dialog = FileDialog::new()
                            .add_filter("Forge Executable", &["exe", "jar", "bat"])
                            .add_filter("All Files", &["*"])
                            .set_title("Select Forge Executable");
                        if let Some(path) = dialog.pick_file() {
                            let path_str = path.to_string_lossy().to_string();
                            let is_valid = validate_forge_path(&path_str);
                            let mut state = self.settings_state.lock().unwrap();
                            state.forge_path_input = path_str.clone();
                            state.forge_path_valid = is_valid;
                            state.status_message = Some(if is_valid {
                                format!("Selected: {}", path_str)
                            } else {
                                format!("Warning: {} may not be a valid Forge executable", path_str)
                            });
                        }
                    }
                    if ui.button("Folder…").clicked() {
                        if let Some(folder) = rfd::FileDialog::new()
                            .set_title("Select Forge Directory (e.g. forge-gui-desktop/target/)")
                            .pick_folder()
                        {
                            let path_str = folder.to_string_lossy().to_string();
                            let is_valid = validate_forge_path(&path_str);
                            let mut state = self.settings_state.lock().unwrap();
                            state.forge_path_input = path_str.clone();
                            state.forge_path_valid = is_valid;
                            state.status_message = Some(if is_valid {
                                resolve_latest_forge_jar(&folder)
                                    .map(|jar| format!("Folder OK — will launch: {}", jar.file_name().unwrap_or_default().to_string_lossy()))
                                    .unwrap_or_else(|| "Folder OK".to_string())
                            } else {
                                format!("No forge-gui-desktop JAR found in: {}", path_str)
                            });
                        }
                    }
                    if ui.button("Save").clicked() {
                        self.save_forge_settings();
                    }
                });

                if forge_path_valid {
                    let p = std::path::Path::new(&forge_path_input);
                    if p.is_dir() {
                        if let Some(jar) = resolve_latest_forge_jar(p) {
                            ui.add_space(spacing::SPACE_3);
                            ui.label(
                                egui::RichText::new(format!("└─  {}", jar.file_name().unwrap_or_default().to_string_lossy()))
                                    .color(egui::Color32::from_rgb(80, 130, 200))
                                    .small(),
                            );
                        }
                    }
                }

                ui.add_space(spacing::SPACE_5);
                let forge_auto_launch = self.settings_state.lock().unwrap().forge_auto_launch;
                let mut auto_launch = forge_auto_launch;
                if ui.checkbox(&mut auto_launch, "Auto-launch Forge after downloading a deck").changed() {
                    self.settings_state.lock().unwrap().forge_auto_launch = auto_launch;
                }

                ui.add_space(spacing::SPACE_5);
                ui.horizontal(|ui| {
                    if ui.add_enabled(forge_path_valid, egui::Button::new("Test Launch Forge")).clicked() {
                        match launch_forge_from_settings(None, None) {
                            Ok(result) => self.settings_state.lock().unwrap().status_message = Some(result.message),
                            Err(e) => self.settings_state.lock().unwrap().status_message = Some(format!("Launch failed: {}", e)),
                        }
                    }
                    if ui.button("Re-run setup").clicked() {
                        self.wizard.step = WizardStep::Welcome;
                        self.show_setup_wizard = true;
                    }
                });

                // Update status for a Connector-managed Forge install — fully automatic (see the
                // top banner's doc comment), so there's nothing to click here except "Check now"
                // and, on error, dismiss. Stays visible even when idle so "Check now" is always
                // reachable, unlike the top banner which only shows while something's happening.
                if is_connector_managed_forge(&forge_path_input, &forge_download_dir()) {
                    let (forge_busy, forge_staged, forge_update_dismissed) = {
                        let s = self.forge_update_check.lock().unwrap();
                        (s.busy, s.staged.is_some(), s.dismissed)
                    };
                    let forge_update_progress = self.forge_update_progress.lock().unwrap().clone();
                    ui.add_space(spacing::SPACE_8);
                    egui::Frame::default()
                        .fill(egui::Color32::from_rgb(205, 232, 255))
                        .inner_margin(egui::Margin::same(spacing::SPACE_8))
                        .rounding(spacing::SPACE_6)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                if let Some(ref prog) = forge_update_progress {
                                    if let Some(ref err) = prog.error {
                                        if !forge_update_dismissed {
                                            ui.label(egui::RichText::new(format!("MaMo Forge update failed: {err}")).color(colors::ERROR));
                                            if ui.small_button("✕").clicked() {
                                                self.forge_update_check.lock().unwrap().dismissed = true;
                                            }
                                        }
                                    } else {
                                        ui.label(egui::RichText::new(&prog.status_text).color(colors::INFO));
                                        if !prog.finished && ui.small_button("Cancel").clicked() {
                                            self.forge_update_cancelled.store(true, Ordering::Relaxed);
                                        }
                                    }
                                } else if forge_staged && !self.settings.lock().unwrap().auto_install_updates {
                                    ui.label(egui::RichText::new("Update ready").color(colors::INFO));
                                    let can_install_now = self.update_blockers().can_install();
                                    if ui
                                        .add_enabled(can_install_now, egui::Button::new("Install now").small())
                                        .on_disabled_hover_text("Close Forge and wait for running games or simulations to finish first")
                                        .clicked()
                                    {
                                        self.forge_update_check.lock().unwrap().install_approved = true;
                                    }
                                } else if forge_staged {
                                    ui.label(egui::RichText::new("Update ready — installs automatically once Forge is closed").color(colors::INFO));
                                } else if forge_busy {
                                    ui.label(egui::RichText::new("Checking for a MaMo Forge update…").color(egui::Color32::GRAY));
                                } else {
                                    ui.label(egui::RichText::new("MaMo Forge is up to date.").color(colors::SUCCESS));
                                    if ui.small_button("Check now").clicked() {
                                        self.trigger_forge_update_check(ctx, true);
                                    }
                                }
                            });
                        });
                }
            });

            ui.add_space(spacing::SPACE_12);

            // ── Game log folder (formerly the Settings tab) ─────────────────
            {
                let (directory_input, directory_valid, file_count) = {
                    let state = self.gamelog_state.lock().unwrap();
                    (state.directory_input.clone(), state.directory_valid, state.file_count)
                };

                ui.group(|ui| {
                    ui.label(egui::RichText::new("📁 Game log folder").strong());
                    ui.label(egui::RichText::new("Where Forge writes game logs — Connector watches this while Forge is running.").small().weak());
                    ui.add_space(spacing::SPACE_5);

                    ui.horizontal(|ui| {
                        ui.label("Watch Directory:");
                        let response = ui.add(
                            egui::TextEdit::singleline(&mut self.gamelog_state.lock().unwrap().directory_input)
                                .desired_width(400.0)
                                .hint_text("Path to Forge game logs directory")
                        );

                        if response.changed() {
                            let new_path = self.gamelog_state.lock().unwrap().directory_input.clone();
                            let valid = validate_directory(&new_path).unwrap_or(false);
                            let mut state = self.gamelog_state.lock().unwrap();
                            state.directory_valid = valid;
                            state.file_count = None;
                        }

                        if ui.button("Browse...").clicked() {
                            if let Some(folder) = rfd::FileDialog::new()
                                .set_title("Select Forge Game Log Directory")
                                .pick_folder()
                            {
                                let folder_str = folder.to_string_lossy().to_string();
                                let valid = validate_directory(&folder_str).unwrap_or(false);
                                let mut state = self.gamelog_state.lock().unwrap();
                                state.directory_input = folder_str;
                                state.directory_valid = valid;
                                state.file_count = None;
                            }
                        }
                    });

                    ui.horizontal(|ui| {
                        if ui.button("Use Default").clicked() {
                            let default_dir = get_default_forge_log_directory();
                            let valid = validate_directory(&default_dir).unwrap_or(false);
                            let mut state = self.gamelog_state.lock().unwrap();
                            state.directory_input = default_dir;
                            state.directory_valid = valid;
                            state.file_count = None;
                        }

                        if ui.button("Save").clicked() {
                            self.save_gamelog_directory();
                        }

                        if directory_valid {
                            ui.label(egui::RichText::new("✓ Valid").color(colors::SUCCESS));
                            if let Some(count) = file_count {
                                ui.label(format!("({} log files)", count));
                            }
                        } else if !directory_input.is_empty() {
                            ui.label(egui::RichText::new("✗ Invalid or inaccessible").color(colors::ERROR));
                        }
                    });

                    ui.add_space(spacing::SPACE_5);

                    // Processed files info
                    let processed_count = {
                        let state = self.gamelog_state.lock().unwrap();
                        state.processed_files.len()
                    };
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(format!("Total files processed: {}", processed_count)).small().weak());
                        if ui.small_button("Clear History").clicked() {
                            self.clear_processed_history();
                        }
                    });
                });
            }

            ui.add_space(spacing::SPACE_12);

            // Deck Mapping (formerly the Settings tab)
            self.render_deck_mapping_section(ui, ctx);

            ui.add_space(spacing::SPACE_12);
            ui.label(
                egui::RichText::new("Full list of mamoConnector:// links the website can open: see the project docs.")
                    .small()
                    .weak(),
            );

            ui.add_space(spacing::SPACE_12);

            // ── MaMo Connector itself ────────────────────────────────────
            ui.group(|ui| {
                let (update_ver, staged_path, is_downloading, is_busy, dismissed, update_err) = {
                    let s = self.update_check.lock().unwrap();
                    (
                        s.available_version.clone(),
                        s.staged_path.clone(),
                        s.is_downloading,
                        s.busy,
                        s.dismissed,
                        s.error.clone(),
                    )
                };
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("MaMo Connector").strong().size(type_scale::SUBHEADING));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if staged_path.is_some() {
                            render_status_pill(ui, "Ready to restart", PillStatus::Success);
                        } else if is_downloading {
                            render_status_pill(ui, "Downloading…", PillStatus::Warning);
                        } else if is_busy {
                            render_status_pill(ui, "Checking…", PillStatus::Neutral);
                        } else if update_ver.is_some() && !dismissed {
                            render_status_pill(ui, "Update available", PillStatus::Warning);
                        } else {
                            render_status_pill(ui, "Up to date", PillStatus::Success);
                        }
                    });
                });
                ui.add_space(spacing::SPACE_4);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(format!("You're on v{}", env!("CARGO_PKG_VERSION"))).small().weak());
                    if !is_downloading && staged_path.is_none() {
                        if is_busy {
                            ui.spinner();
                        } else if ui.small_button("Check now").clicked() {
                            self.trigger_connector_update_check(ctx, true);
                        }
                    }
                });

                ui.add_space(spacing::SPACE_4);
                let mut auto_install = self.settings.lock().unwrap().auto_install_updates;
                if ui
                    .checkbox(&mut auto_install, "Install Connector and MaMo Forge updates automatically")
                    .on_hover_text(
                        "Checks for updates every 4 hours. Updates are only installed while Forge is closed \
                         and no game or simulation is running. Turn off to be asked before each install.",
                    )
                    .changed()
                {
                    let mut settings = self.settings.lock().unwrap();
                    settings.auto_install_updates = auto_install;
                    let _ = settings.save();
                }

                if let Some(ref err) = update_err {
                    ui.add_space(spacing::SPACE_4);
                    ui.label(egui::RichText::new(format!("Update check failed: {err}")).small().color(colors::ERROR));
                }

                if let Some(ref staged) = staged_path {
                    let ver = update_ver.as_deref().unwrap_or("new");
                    ui.add_space(spacing::SPACE_6);
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(format!("v{ver} has been downloaded and is ready")).color(colors::SUCCESS));
                        let can_install_now = self.update_blockers().can_install();
                        if ui
                            .add_enabled(can_install_now, egui::Button::new("Restart & Apply"))
                            .on_disabled_hover_text("Close Forge and wait for running games or simulations to finish first")
                            .clicked()
                        {
                            if let Err(e) = crate::download::apply_connector_update_and_restart(staged) {
                                log::error!("Failed to restart and apply update: {e}");
                            }
                        }
                    });
                } else if is_downloading {
                    let status_text = self
                        .connector_update_progress
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|p| p.status_text.clone())
                        .unwrap_or_else(|| "Downloading…".to_string());
                    ui.add_space(spacing::SPACE_6);
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(status_text);
                        if ui.small_button("Cancel").clicked() {
                            self.connector_update_cancelled.store(true, Ordering::SeqCst);
                        }
                    });
                } else if let Some(ref ver) = update_ver {
                    ui.add_space(spacing::SPACE_6);
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(format!("v{ver} is available")).color(colors::WARNING));
                        if ui.button("Download & Install").clicked() {
                            self.trigger_connector_update_download(ctx);
                        }
                        if ui.small_button("View on GitHub").clicked() {
                            let _ = std::process::Command::new("cmd")
                                .args(["/c", "start", "https://github.com/killriam/mamo-Connector/releases/latest"])
                                .spawn();
                        }
                    });
                }
            });

            ui.add_space(spacing::SPACE_12);

            // ── Proxy printing (local print tool) ─────────────────────────
            ui.group(|ui| {
                let (busy, message, error, ready) = {
                    let s = self.print_setup.lock().unwrap();
                    (s.busy, s.message.clone(), s.error.clone(), s.ready)
                };
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Proxy printing").strong().size(type_scale::SUBHEADING));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if busy {
                            render_status_pill(ui, "Setting up…", PillStatus::Warning);
                        } else if ready {
                            render_status_pill(ui, "Ready", PillStatus::Success);
                        } else if !crate::proxy_setup::bundle_available() {
                            render_status_pill(ui, "Not in this build", PillStatus::Neutral);
                        } else {
                            render_status_pill(ui, "Not set up", PillStatus::Warning);
                        }
                    });
                });
                ui.add_space(spacing::SPACE_4);
                ui.label(
                    egui::RichText::new(
                        "Installs the print tool and a private Python environment on this computer so \"Print with MaMo Connector\" on the website can open it. Needs Python 3.10+ (installed via winget if missing). Card-stock (Scribus) output additionally needs Scribus.",
                    )
                    .small()
                    .weak(),
                );
                ui.add_space(spacing::SPACE_6);
                ui.horizontal(|ui| {
                    if busy {
                        ui.spinner();
                    } else if crate::proxy_setup::bundle_available()
                        && ui
                            .button(if ready { "Repair / update" } else { "Set up proxy printing" })
                            .clicked()
                    {
                        self.trigger_print_setup(ctx);
                    }
                    if busy {
                        if let Some(ref msg) = message {
                            ui.label(egui::RichText::new(msg).small().weak());
                        }
                    }
                });
                // Final message can be long (it contains the install path): own line, wrapped.
                if !busy {
                    if let Some(ref msg) = message {
                        ui.add_space(spacing::SPACE_4);
                        ui.add(egui::Label::new(egui::RichText::new(msg).small().weak()).wrap());
                    }
                }
                if let Some(ref err) = error {
                    ui.add_space(spacing::SPACE_4);
                    ui.label(egui::RichText::new(format!("Setup failed: {err}")).small().color(colors::ERROR));
                }
            });

            ui.add_space(spacing::SPACE_16);

            // ── Advanced ──────────────────────────────────────────────────
            ui.collapsing("Advanced", |ui| {
                ui.horizontal(|ui| {
                    if ui.add(
                        egui::Button::new("🔄 Reset to First Run")
                            .fill(egui::Color32::from_rgb(255, 243, 220)),
                    )
                    .on_hover_text("Clears Forge path, MaMo account connection, and saved links, then reopens setup. The mamoConnector:// URL scheme stays registered, so deeplinks from the website keep working.")
                    .clicked()
                    {
                        self.confirm_action = Some(ConfirmAction::ResetFirstRun);
                    }
                    ui.label(egui::RichText::new("Re-run the setup wizard and clear all settings").weak().small());
                });
                ui.add_space(spacing::SPACE_4);
                ui.horizontal(|ui| {
                    if ui.add(
                        egui::Button::new("🗑 Uninstall")
                            .fill(egui::Color32::from_rgb(255, 220, 220)),
                    )
                    .on_hover_text("De-registers the URL scheme, deletes all data, then deletes the application itself.")
                    .clicked()
                    {
                        self.confirm_action = Some(ConfirmAction::Uninstall);
                    }
                    ui.label(egui::RichText::new("Remove MaMo Connector from this machine").weak().small());
                });

                ui.add_space(spacing::SPACE_8);
                let forge_scripts_path_input = self.settings_state.lock().unwrap().forge_scripts_path_input.clone();
                ui.group(|ui| {
                    ui.label(egui::RichText::new("Simulation scripts").strong());
                    ui.label(egui::RichText::new("Optional — only needed for local AI simulation. Path to the folder containing run_commander_simulation.ps1 and analyze_commander_stats.py.").small().weak());
                    ui.add_space(spacing::SPACE_8);

                    ui.horizontal(|ui| {
                        ui.label("Scripts folder:");
                        let mut scripts_input = forge_scripts_path_input.clone();
                        let response = ui.add(
                            egui::TextEdit::singleline(&mut scripts_input)
                                .desired_width(360.0)
                                .hint_text("Path to folder with .ps1 and .py scripts"),
                        );
                        if response.changed() {
                            let mut state = self.settings_state.lock().unwrap();
                            state.forge_scripts_path_input = scripts_input.clone();
                        }

                        let scripts_valid = !forge_scripts_path_input.is_empty()
                            && std::path::Path::new(&forge_scripts_path_input)
                                .join("run_commander_simulation.ps1")
                                .exists();
                        if !forge_scripts_path_input.is_empty() {
                            if scripts_valid {
                                ui.label(egui::RichText::new("✓").color(colors::SUCCESS));
                            } else {
                                ui.label(egui::RichText::new("✗ ps1 not found").color(colors::ERROR));
                            }
                        }
                    });

                    ui.add_space(spacing::SPACE_5);
                    ui.horizontal(|ui| {
                        if ui.button("📂 Browse…").clicked() {
                            if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                                let path_str = folder.to_string_lossy().to_string();
                                let mut state = self.settings_state.lock().unwrap();
                                state.forge_scripts_path_input = path_str;
                            }
                        }
                        if ui.button("💾 Save").clicked() {
                            self.save_forge_scripts_path();
                        }
                    });
                });
            });

            if let Some(msg) = status_message {
                ui.add_space(spacing::SPACE_10);
                let color = if msg.contains("failed") || msg.contains("Could not") || msg.contains("Error") {
                    colors::ERROR
                } else if msg.contains("Found") || msg.contains("Saved") || msg.contains("success") {
                    colors::SUCCESS
                } else {
                    colors::NEUTRAL
                };
                ui.label(egui::RichText::new(msg).color(color));
            }
        });
    }


    fn save_forge_settings(&mut self) {
        let (forge_path, auto_launch) = {
            let state = self.settings_state.lock().unwrap();
            (state.forge_path_input.clone(), state.forge_auto_launch)
        };
        
        // Save to settings
        {
            let mut settings = self.settings.lock().unwrap();
            settings.forge_path = if forge_path.is_empty() { None } else { Some(forge_path.clone()) };
            settings.forge_auto_launch = auto_launch;
            
            if let Err(e) = settings.save() {
                let mut state = self.settings_state.lock().unwrap();
                state.status_message = Some(format!("Failed to save settings: {}", e));
                return;
            }
        }
        
        let mut state = self.settings_state.lock().unwrap();
        state.status_message = Some("Settings saved successfully!".to_string());
    }

    fn save_forge_scripts_path(&mut self) {
        let path = {
            let state = self.settings_state.lock().unwrap();
            state.forge_scripts_path_input.clone()
        };
        {
            let mut settings = self.settings.lock().unwrap();
            settings.forge_scripts_path = if path.is_empty() { None } else { Some(path) };
            if let Err(e) = settings.save() {
                let mut state = self.settings_state.lock().unwrap();
                state.status_message = Some(format!("Failed to save scripts path: {}", e));
                return;
            }
        }
        let mut state = self.settings_state.lock().unwrap();
        state.status_message = Some("Scripts path saved!".to_string());
    }

    fn save_auth_token(&mut self) {
        let auth_token = {
            let state = self.settings_state.lock().unwrap();
            state.auth_token_input.clone()
        };
        
        // Save to settings and gamelog config
        {
            let mut settings = self.settings.lock().unwrap();
            settings.auth_token = if auth_token.is_empty() { None } else { Some(auth_token.clone()) };
            // Also update gamelog config's auth token
            settings.gamelog_config.auth_token = settings.auth_token.clone();
            
            if let Err(e) = settings.save() {
                let mut state = self.settings_state.lock().unwrap();
                state.status_message = Some(format!("Failed to save token: {}", e));
                return;
            }
        }
        
        let mut state = self.settings_state.lock().unwrap();
        if auth_token.is_empty() {
            state.status_message = Some("Token cleared.".to_string());
        } else {
            state.status_message = Some("Token saved successfully!".to_string());
        }
    }
}

#[cfg(test)]
mod deck_picker_tests {
    use super::*;
    use crate::gamelog::UserDeck;

    fn make_deck(name: &str) -> UserDeck {
        UserDeck {
            deck_id: "deck-uuid-1".to_string(),
            deck_name: name.to_string(),
            user_id: "user-1".to_string(),
            color_identity: None,
            commander_id: None,
            commander_partner_id: None,
            updated_at: None,
            created_at: None,
        }
    }

    #[test]
    fn find_local_deck_path_matches_case_insensitive() {
        let deck = make_deck("My Commander Deck");
        let local = vec!["Some Other Deck".to_string(), "my commander deck".to_string()];
        assert_eq!(
            find_local_deck_path(&deck, &local, None),
            Some("my commander deck".to_string())
        );
    }

    #[test]
    fn updates_install_only_while_nothing_is_running() {
        assert!(UpdateBlockers::default().can_install(), "idle Connector installs");
        for blocked in [
            UpdateBlockers { forge_window_open: true, ..Default::default() },
            UpdateBlockers { simulation_running: true, ..Default::default() },
            UpdateBlockers { session_active: true, ..Default::default() },
            UpdateBlockers { other_work: true, ..Default::default() },
        ] {
            assert!(!blocked.can_install());
        }
        assert_eq!(UPDATE_POLL_SECS, 4 * 60 * 60, "poll every 4 hours");
    }

    #[test]
    fn changed_decks_refresh_runs_first_then_once_per_interval() {
        let start = Instant::now();
        assert!(changed_decks_refresh_due(None, start), "first check of a session runs at once");
        let just_ran = start.checked_sub(std::time::Duration::from_secs(10)).unwrap_or(start);
        assert!(!changed_decks_refresh_due(Some(just_ran), start), "not again within the interval");
        let later = start + std::time::Duration::from_secs(CHANGED_DECKS_REFRESH_SECS);
        assert!(changed_decks_refresh_due(Some(start), later), "due again once the interval passed");
    }

    #[test]
    fn find_local_deck_path_none_when_not_downloaded() {
        let deck = make_deck("Never Downloaded Deck");
        let local = vec!["Some Other Deck".to_string()];
        assert_eq!(find_local_deck_path(&deck, &local, None), None);
    }

    #[test]
    fn find_local_deck_path_matches_author_and_date_stem() {
        let deck = make_deck("Exilent Timing");
        let local = vec![
            "Some Other Deck".to_string(),
            "killriam - Exilent Timing (2026-09-20)".to_string(),
        ];
        assert_eq!(
            find_local_deck_path(&deck, &local, None),
            Some("killriam - Exilent Timing (2026-09-20)".to_string())
        );
    }

    #[test]
    fn find_local_deck_path_prefers_mapped_deck_over_stale_stem() {
        let deck = make_deck("Exilent Timing");
        let local = vec![
            "Exilent Timing".to_string(),
            "killriam - Exilent Timing (2026-09-20)".to_string(),
        ];
        let mut mappings = crate::gamelog::DeckMappings::default();
        mappings.set_mapping("killriam - Exilent Timing (2026-09-20)", "deck-uuid-1");

        assert_eq!(
            find_local_deck_path(&deck, &local, Some(&mappings)),
            Some("killriam - Exilent Timing (2026-09-20)".to_string())
        );
    }

    #[test]
    fn find_local_deck_path_prefers_author_date_over_bare_stale_without_mappings() {
        let deck = make_deck("Exilent Timing");
        let local = vec![
            "Exilent Timing".to_string(),
            "killriam - Exilent Timing (2026-09-20)".to_string(),
        ];
        assert_eq!(
            find_local_deck_path(&deck, &local, None),
            Some("killriam - Exilent Timing (2026-09-20)".to_string())
        );
    }

    #[test]
    fn deckless_evaluation_detected_for_evaluation_actions_without_deck_id() {
        for action in ["playtest", "launch-forge", "launchforge", "simulate"] {
            assert!(
                is_deckless_evaluation_action(action, false),
                "expected {action} with no deck id to be treated as deck-less"
            );
            assert!(
                !is_deckless_evaluation_action(action, true),
                "expected {action} with a deck id to NOT be treated as deck-less"
            );
        }
    }

    fn make_deeplink(action: &str, deck_id: Option<&str>, params: Vec<(&str, &str)>) -> Deeplink {
        Deeplink {
            raw: format!("mamoConnector://{action}?test"),
            action: action.to_string(),
            params: params.into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            token: None,
            doc: None,
            deck_id: deck_id.map(|s| s.to_string()),
            username: None,
            path_segment: None,
        }
    }

    #[test]
    fn deeplink_has_deck_reference_true_for_deck_id() {
        let dl = make_deeplink("launch-forge", Some("some-uuid"), vec![]);
        assert!(deeplink_has_deck_reference(&dl));
    }

    #[test]
    fn deeplink_has_deck_reference_true_for_deck_path_power_user_escape_hatch() {
        // Regression test: launch-forge?deck_path=X&skip_download=true has no deck_id at all,
        // but does specify a deck — it must NOT be routed to the Home tab picker.
        let dl = make_deeplink("launch-forge", None, vec![("deck_path", "Aggro"), ("skip_download", "true")]);
        assert!(deeplink_has_deck_reference(&dl));
        assert!(!is_deckless_evaluation_action(&dl.action, deeplink_has_deck_reference(&dl)));
    }

    #[test]
    fn deeplink_has_deck_reference_false_with_neither() {
        let dl = make_deeplink("launch-forge", None, vec![]);
        assert!(!deeplink_has_deck_reference(&dl));
    }

    #[test]
    fn deckless_evaluation_ignores_unrelated_actions() {
        assert!(!is_deckless_evaluation_action("auth", false));
        assert!(!is_deckless_evaluation_action("replay-game", false));
        assert!(!is_deckless_evaluation_action("download-deck", false));
    }

    #[test]
    fn connector_managed_forge_true_when_path_matches_download_dir() {
        let dir = std::path::PathBuf::from(r"C:\Users\test\AppData\Roaming\MamoConnector\forge");
        let path = dir.to_string_lossy().to_string();
        assert!(is_connector_managed_forge(&path, &dir));
    }

    #[test]
    fn connector_managed_forge_false_for_external_install() {
        let dir = std::path::PathBuf::from(r"C:\Users\test\AppData\Roaming\MamoConnector\forge");
        assert!(!is_connector_managed_forge(r"C:\SWProjects\Forge\forge-gui-desktop\target\forge.exe", &dir));
    }

    #[test]
    fn connector_managed_forge_false_when_empty() {
        let dir = std::path::PathBuf::from(r"C:\Users\test\AppData\Roaming\MamoConnector\forge");
        assert!(!is_connector_managed_forge("", &dir));
    }

    #[test]
    fn play_session_step_index_is_linear_for_the_normal_lifecycle() {
        assert_eq!(play_session_step_index(&PlaySession::Watching), 0);
        assert_eq!(play_session_step_index(&PlaySession::Launching), 1);
        assert_eq!(play_session_step_index(&PlaySession::Playing), 2);
        assert_eq!(play_session_step_index(&PlaySession::Scanning), 3);
        assert_eq!(play_session_step_index(&PlaySession::Uploading), 4);
        assert_eq!(
            play_session_step_index(&PlaySession::Uploaded {
                deck_id: None,
                deck_name: None,
                filename: "a.json".to_string(),
                stats: GameLogStats::default(),
            }),
            5
        );
    }

    #[test]
    fn play_session_step_index_upload_issue_lands_on_the_uploading_step() {
        // The failure happened while uploading, so earlier steps (Launching/Playing/Scanning)
        // should still read as done, and Uploaded (index 5) should still read as pending.
        let issue = PlaySession::UploadIssue { message: "network error".to_string(), auth_expired: false };
        assert_eq!(play_session_step_index(&issue), 4);
    }

    #[test]
    fn friendly_upload_error_recognizes_auth_expired_sentinel() {
        let (message, auth_expired) = friendly_upload_error(
            "Upload failed: AUTH_EXPIRED: Your MaMo session has expired. \
             Please re-authenticate: open Setup and reconnect your MaMo account.",
        );
        assert!(auth_expired);
        assert!(!message.contains("AUTH_EXPIRED"), "the raw sentinel should never reach the UI");
    }

    #[test]
    fn friendly_upload_error_passes_through_other_failures_unchanged() {
        let (message, auth_expired) = friendly_upload_error("Upload failed with status 500: server error");
        assert!(!auth_expired);
        assert_eq!(message, "Upload failed with status 500: server error");
    }

    #[test]
    fn play_session_strip_auth_expired_upload_issue_names_setup_not_the_raw_error() {
        let issue = PlaySession::upload_issue("Upload failed: AUTH_EXPIRED: session expired".to_string());
        let (text, _) = play_session_strip(&issue);
        assert!(text.contains("Setup"));
        assert!(!text.contains("AUTH_EXPIRED"));
    }

    #[test]
    fn play_session_strip_never_returns_an_empty_string() {
        let sessions = [
            PlaySession::Watching,
            PlaySession::Launching,
            PlaySession::Playing,
            PlaySession::Scanning,
            PlaySession::Uploading,
            PlaySession::Uploaded {
                deck_id: Some("deck-1".to_string()),
                deck_name: Some("Atraxa Superfriends".to_string()),
                filename: "a.json".to_string(),
                stats: GameLogStats { turns: Some(8), cards_played: Some(15), actions: Some(22) },
            },
            PlaySession::UploadIssue { message: "oops".to_string(), auth_expired: false },
        ];
        for ps in &sessions {
            let (text, _) = play_session_strip(ps);
            assert!(!text.is_empty(), "strip text should never be blank — that's the whole point");
        }
    }

    #[test]
    fn play_session_strip_uploaded_names_the_deck_and_turn_count_when_known() {
        let ps = PlaySession::Uploaded {
            deck_id: Some("deck-1".to_string()),
            deck_name: Some("Atraxa Superfriends".to_string()),
            filename: "replay_Constructed_2026-09-22_04-49-21.json".to_string(),
            stats: GameLogStats { turns: Some(8), cards_played: Some(15), actions: Some(22) },
        };
        let (text, _) = play_session_strip(&ps);
        assert!(text.contains("Atraxa Superfriends"));
        assert!(text.contains("8 turns"));
        assert!(text.contains("15 cards played"));
    }

    #[test]
    fn play_session_strip_uploaded_falls_back_to_filename_without_deck_name() {
        let ps = PlaySession::Uploaded {
            deck_id: None,
            deck_name: None,
            filename: "a.json".to_string(),
            stats: GameLogStats::default(),
        };
        let (text, _) = play_session_strip(&ps);
        assert!(text.contains("a.json"));
    }

    #[test]
    fn play_session_strip_is_active_only_while_something_is_actually_happening() {
        assert!(!play_session_strip(&PlaySession::Watching).1);
        assert!(play_session_strip(&PlaySession::Launching).1);
        assert!(play_session_strip(&PlaySession::Playing).1);
        assert!(play_session_strip(&PlaySession::Scanning).1);
        assert!(play_session_strip(&PlaySession::Uploading).1);
        assert!(!play_session_strip(&PlaySession::Uploaded {
            deck_id: None,
            deck_name: None,
            filename: "a.json".to_string(),
            stats: GameLogStats::default(),
        }).1);
        assert!(!play_session_strip(&PlaySession::UploadIssue { message: "oops".to_string(), auth_expired: false }).1);
    }

    #[test]
    fn deeplink_starts_play_session_only_for_launch_shaped_actions() {
        for action in ["playtest", "launch-forge", "launchforge", "playtest-scenario", "replay-game", "replaygame"] {
            assert!(deeplink_starts_play_session(action), "{action} should start a play session");
        }
        for action in ["auth", "import-user-decks", "list-user-decks", "simulate", "simulate-ai", "verify-replay-game", "verifyreplaygame", "unknown"] {
            assert!(!deeplink_starts_play_session(action), "{action} should not start a play session");
        }
    }

    // ── ScanSlot: regression tests for the two race conditions found while assessing
    // confidence in the redesign — a periodic auto-scan racing the Forge-closed final scan,
    // and a manual "Upload Logs" click racing either kind of auto-scan. Both are simulated
    // deterministically here (no real threads/timing needed) since the whole point of
    // ScanSlot is that the outcome doesn't depend on which call happens to finish first.

    #[test]
    fn scan_slot_first_caller_claims_it_second_caller_does_not() {
        let slot = ScanSlot::default();
        assert!(slot.try_begin(true), "first caller should claim the slot");
        assert!(!slot.try_begin(true), "second caller must not claim an already-busy slot");
    }

    #[test]
    fn scan_slot_final_scan_racing_an_in_flight_periodic_scan_is_not_lost() {
        // Reproduces the original bug: a periodic scan (wants_resolution=false) is already
        // running when Forge closes and a final scan (wants_resolution=true) is requested.
        let slot = ScanSlot::default();

        // Periodic scan starts first and claims the slot.
        assert!(slot.try_begin(false), "periodic scan should claim the empty slot");

        // Forge closes; the final-scan request arrives while the periodic scan still holds it.
        assert!(!slot.try_begin(true), "final scan must not start a second overlapping run");

        // The periodic scan (the one actually running) finishes. Even though *it* never asked
        // for a resolution, the final scan's request must still be honored here — this is the
        // fix: play_session gets resolved instead of staying stuck on "Scanning" forever.
        assert!(slot.finish(), "the in-flight scan must report the pending resolution as owed");
    }

    #[test]
    fn scan_slot_manual_click_racing_auto_scan_does_not_spawn_a_second_scan() {
        // Reproduces the second original bug: clicking "Upload Logs" while an auto-scan is
        // already running used to spawn a second concurrent process_new_logs_with_filter call.
        let slot = ScanSlot::default();
        assert!(slot.try_begin(false), "auto-scan claims the slot first");
        assert!(
            !slot.try_begin(true),
            "a manual click while auto-scan is running must not claim its own slot"
        );
        // Only one scan's completion should ever fire — and it still resolves play_session for
        // the manual click that asked for it.
        assert!(slot.finish());
    }

    #[test]
    fn scan_slot_no_resolution_owed_when_nobody_asked_for_one() {
        // A plain periodic scan, uncontested, with no final/manual request racing it: finishing
        // must NOT resolve play_session — that would fight the "still Playing" state a real
        // mid-game housekeeping scan should leave alone.
        let slot = ScanSlot::default();
        assert!(slot.try_begin(false));
        assert!(!slot.finish(), "an uncontested periodic scan should not claim a resolution");
    }

    #[test]
    fn scan_slot_reusable_after_finish() {
        let slot = ScanSlot::default();
        assert!(slot.try_begin(true));
        assert!(slot.finish());
        // The slot must be free again for the next scan, with no resolution wrongly carried over.
        assert!(slot.try_begin(false), "slot should be claimable again after finish()");
        assert!(!slot.finish());
    }

    #[test]
    fn pending_forge_launch_variants_constructible() {
        let plain = PendingForgeLaunch::Plain;
        assert!(matches!(plain, PendingForgeLaunch::Plain));

        let local = PendingForgeLaunch::LocalDeckWithCuratedOpponent {
            local_stem: "deck_abc".to_string(),
        };
        if let PendingForgeLaunch::LocalDeckWithCuratedOpponent { local_stem } = local {
            assert_eq!(local_stem, "deck_abc");
        } else {
            panic!("expected LocalDeckWithCuratedOpponent");
        }

        let scenario = PendingForgeLaunch::Scenario {
            deck_id: "d123".to_string(),
            scenario_id: "s456".to_string(),
            scenario_name: "T1 Fast".to_string(),
        };
        if let PendingForgeLaunch::Scenario { deck_id, scenario_id, scenario_name } = scenario {
            assert_eq!(deck_id, "d123");
            assert_eq!(scenario_id, "s456");
            assert_eq!(scenario_name, "T1 Fast");
        } else {
            panic!("expected Scenario");
        }
    }

    #[test]
    fn prelaunch_update_state_modal_flow() {
        let asset = crate::download::ForgeAsset {
            name: "forge-gui-desktop-2.0.0.jar".to_string(),
            download_url: "https://example.com/forge.jar".to_string(),
            updated_at: "2026-08-19T12:00:00Z".to_string(),
        };

        let prompt_staged = PreLaunchUpdateState::Prompt {
            asset: asset.clone(),
            is_staged: true,
        };
        if let PreLaunchUpdateState::Prompt { is_staged, .. } = prompt_staged {
            assert!(is_staged, "should be marked as staged");
        }

        let prompt_remote = PreLaunchUpdateState::Prompt {
            asset,
            is_staged: false,
        };
        if let PreLaunchUpdateState::Prompt { is_staged, .. } = prompt_remote {
            assert!(!is_staged, "should not be marked as staged");
        }

        let prompt_already_running = PreLaunchUpdateState::AlreadyRunningPrompt;
        assert!(matches!(prompt_already_running, PreLaunchUpdateState::AlreadyRunningPrompt));
    }

    #[test]
    fn launch_deck_download_needed_detects_all_deck_bearing_launches() {
        // Plain and already-local decks need no pre-download
        assert_eq!(LauncherApp::launch_deck_download_needed(&PendingForgeLaunch::Plain), None);
        assert_eq!(
            LauncherApp::launch_deck_download_needed(&PendingForgeLaunch::LocalDeckWithCuratedOpponent {
                local_stem: "mono_red".to_string(),
            }),
            None
        );

        // Account deck needs pre-download
        let account_deck = crate::gamelog::UserDeck {
            deck_id: "deck-123".to_string(),
            deck_name: "Goblins".to_string(),
            user_id: "user-1".to_string(),
            color_identity: None,
            commander_id: None,
            commander_partner_id: None,
            created_at: None,
            updated_at: None,
        };
        assert_eq!(
            LauncherApp::launch_deck_download_needed(&PendingForgeLaunch::AccountDeck(account_deck)),
            Some("Goblins".to_string())
        );

        // Scenario needs pre-download
        assert_eq!(
            LauncherApp::launch_deck_download_needed(&PendingForgeLaunch::Scenario {
                deck_id: "deck-1".to_string(),
                scenario_id: "sc-1".to_string(),
                scenario_name: "Burn Test".to_string(),
            }),
            Some("Burn Test".to_string())
        );

        // Deeplink launch-forge with deck id and without skip_download
        let deeplink_forge = crate::deeplink::parse_deeplink_url("mamoConnector://launch-forge/uuid-abc").unwrap();
        assert_eq!(
            LauncherApp::launch_deck_download_needed(&PendingForgeLaunch::Deeplink(deeplink_forge)),
            Some("Deck".to_string())
        );

        // Deeplink launch-forge with skip_download=true
        let deeplink_skipped = crate::deeplink::parse_deeplink_url("mamoConnector://launch-forge/uuid-abc?skip_download=true").unwrap();
        assert_eq!(
            LauncherApp::launch_deck_download_needed(&PendingForgeLaunch::Deeplink(deeplink_skipped)),
            None
        );

        // Deeplink playtest-scenario
        let deeplink_scenario = crate::deeplink::parse_deeplink_url("mamoConnector://playtest-scenario/uuid-abc?scenarioId=sc-1").unwrap();
        assert_eq!(
            LauncherApp::launch_deck_download_needed(&PendingForgeLaunch::Deeplink(deeplink_scenario)),
            Some("Scenario Deck".to_string())
        );

        // Deeplink unrelated action
        let deeplink_auth = crate::deeplink::parse_deeplink_url("mamoConnector://auth?token=token123").unwrap();
        assert_eq!(
            LauncherApp::launch_deck_download_needed(&PendingForgeLaunch::Deeplink(deeplink_auth)),
            None
        );
    }

    #[test]
    fn is_cancelled_inspects_nested_anyhow_error_chain() {
        let root_cancel = anyhow::anyhow!("Extraction cancelled");
        assert!(is_cancelled(&root_cancel));

        // Masked by outer anyhow context — this was the bug where outer context masked cancellation!
        let masked_cancel = root_cancel.context("Downloaded MaMo Forge update but failed to extract it");
        assert!(is_cancelled(&masked_cancel), "must find 'cancelled' anywhere in the anyhow causal chain");

        let normal_err = anyhow::anyhow!("Connection reset by peer");
        let masked_normal = normal_err.context("Downloaded MaMo Forge update but failed to extract it");
        assert!(!is_cancelled(&masked_normal));

        assert!(is_cancelled_error("download cancelled by user"));
        assert!(!is_cancelled_error("connection reset"));
    }
}

