use anyhow::Result;
use log::{error, info, warn};
use std::path::PathBuf;
use std::process::Command;

use crate::settings::Settings;

/// Result of a Forge launch operation
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ForgeLaunchResult {
    pub success: bool,
    /// True when Forge was already running and was not launched again
    pub already_running: bool,
    pub message: String,
    pub deck_path: Option<String>,
    pub forge_path: Option<String>,
    pub pid: Option<u32>,
}

impl ForgeLaunchResult {
    pub fn success(message: impl Into<String>, deck_path: Option<String>, forge_path: Option<String>, pid: Option<u32>) -> Self {
        Self {
            success: true,
            already_running: false,
            message: message.into(),
            deck_path,
            forge_path,
            pid,
        }
    }

    pub fn failure(message: impl Into<String>) -> Self {
        Self {
            success: false,
            already_running: false,
            message: message.into(),
            deck_path: None,
            forge_path: None,
            pid: None,
        }
    }

    #[allow(dead_code)]
    pub fn hint_already_running(deck_name: Option<String>) -> Self {
        let message = match deck_name {
            Some(name) => format!(
                "Forge is already open. The deck '{}' was saved to your Forge decks folder — open it manually.",
                name
            ),
            None => "Forge is already open.".to_string(),
        };
        Self {
            success: true,
            already_running: true,
            message,
            deck_path: None,
            forge_path: None,
            pid: None,
        }
    }
}

/// Adoptium Temurin JRE 17 download page (Windows x64).
pub const JAVA_DOWNLOAD_URL: &str =
    "https://adoptium.net/temurin/releases/?version=17&os=windows&arch=x64&package=jre";

/// Result of probing the system for a usable Java runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JavaStatus {
    /// A Java runtime of major version >= 17 is available (via JAVA_HOME, known directories, or PATH).
    Ok { major: u32, path: PathBuf },
    /// Java is present but its major version is too old (< 17).
    TooOld { major: u32, path: PathBuf },
    /// No `java` executable found via JAVA_HOME, standard directories, or PATH.
    Missing,
}

/// Run `java -version` and parse the major version from its output.
///
/// `java -version` prints to **stderr** in formats like:
///   - `openjdk version "17.0.10" 2024-01-16`  -> 17
///   - `java version "1.8.0_381"`              -> 8  (legacy 1.x scheme)
fn parse_java_major(version_output: &str) -> Option<u32> {
    // Find the first quoted version string
    let start = version_output.find('"')?;
    let rest = &version_output[start + 1..];
    let end = rest.find('"')?;
    let version = &rest[..end];

    let mut parts = version.split('.');
    let first: u32 = parts.next()?.parse().ok()?;
    if first == 1 {
        // Legacy "1.8.0_381" scheme: the major version is the second component.
        parts.next()?.parse().ok()
    } else {
        Some(first)
    }
}

/// Run `<java_exe> -version` and parse the major version, if it runs at all.
pub fn probe_java_version(java_exe: impl AsRef<std::ffi::OsStr>) -> Option<u32> {
    let mut cmd = Command::new(java_exe);
    cmd.arg("-version");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    // `java -version` writes to stderr; some distributions use stdout.
    let text = if !out.stderr.is_empty() {
        String::from_utf8_lossy(&out.stderr).into_owned()
    } else {
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    parse_java_major(&text)
}

/// True when JAVA_HOME's probed major version is a valid 17+ runtime worth preferring over PATH.
#[allow(dead_code)]
pub fn java_home_is_preferred(java_home_major: Option<u32>) -> bool {
    matches!(java_home_major, Some(major) if major >= 17)
}

/// Discovers candidate Java executables across the system:
/// 1. JAVA_HOME environment variable (and Windows registry JAVA_HOME)
/// 2. Well-known installation directories (Adoptium, Oracle, Microsoft, Corretto, etc.)
/// 3. Bare "java" command on PATH
pub fn discover_java_runtimes() -> Vec<(PathBuf, u32)> {
    let mut candidates = Vec::new();
    let mut candidate_paths: Vec<PathBuf> = Vec::new();

    // 1. JAVA_HOME in current process
    if let Ok(home) = std::env::var("JAVA_HOME") {
        let exe = PathBuf::from(home).join("bin").join(if cfg!(windows) { "java.exe" } else { "java" });
        candidate_paths.push(exe);
    }

    // 2. Windows-specific discoveries
    #[cfg(windows)]
    {
        // Query registry for JAVA_HOME (reads changes made after connector started)
        let reg_queries = [
            ("HKCU\\Environment", "JAVA_HOME"),
            ("HKLM\\SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment", "JAVA_HOME"),
        ];
        for (key, val) in reg_queries {
            let mut cmd = Command::new("reg");
            cmd.args(["query", key, "/v", val]);
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            cmd.creation_flags(CREATE_NO_WINDOW);
            if let Ok(out) = cmd.output() {
                let text = String::from_utf8_lossy(&out.stdout);
                for line in text.lines() {
                    if line.contains(val) && (line.contains("REG_SZ") || line.contains("REG_EXPAND_SZ")) {
                        if let Some(path_str) = line.split("REG_SZ").nth(1).or_else(|| line.split("REG_EXPAND_SZ").nth(1)) {
                            let trimmed = path_str.trim();
                            if !trimmed.is_empty() {
                                let exe = PathBuf::from(trimmed).join("bin").join("java.exe");
                                candidate_paths.push(exe);
                            }
                        }
                    }
                }
            }
        }

        // Standard Windows directories to scan
        let mut search_roots = Vec::new();

        if let Ok(pf) = std::env::var("ProgramFiles") {
            let pfb = PathBuf::from(pf);
            search_roots.push(pfb.join("Eclipse Adoptium"));
            search_roots.push(pfb.join("Eclipse Foundation"));
            search_roots.push(pfb.join("Java"));
            search_roots.push(pfb.join("Microsoft"));
            search_roots.push(pfb.join("Amazon Corretto"));
            search_roots.push(pfb.join("BellSoft"));
            search_roots.push(pfb.join("RedHat"));
            search_roots.push(pfb.join("Zulu"));
            search_roots.push(pfb.join("Semeru"));
        }
        if let Ok(pfx86) = std::env::var("ProgramFiles(x86)") {
            let pfb = PathBuf::from(pfx86);
            search_roots.push(pfb.join("Eclipse Adoptium"));
            search_roots.push(pfb.join("Java"));
        }
        if let Some(local_app_data) = dirs::data_local_dir() {
            search_roots.push(local_app_data.join("Programs").join("Eclipse Adoptium"));
            search_roots.push(local_app_data.join("Programs").join("Java"));
        }
        if let Some(home) = dirs::home_dir() {
            search_roots.push(home.join(".jdks"));
        }

        for root in search_roots {
            if !root.exists() {
                continue;
            }
            if let Ok(entries) = std::fs::read_dir(&root) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        let java1 = p.join("bin").join("java.exe");
                        if java1.exists() {
                            candidate_paths.push(java1);
                        }
                        let java2 = p.join("jre").join("bin").join("java.exe");
                        if java2.exists() {
                            candidate_paths.push(java2);
                        }
                    }
                }
            }
        }
    }

    // 3. Unix standard locations
    #[cfg(target_os = "macos")]
    {
        let mac_roots = [
            PathBuf::from("/Library/Java/JavaVirtualMachines"),
            dirs::home_dir().map(|h| h.join("Library/Java/JavaVirtualMachines")).unwrap_or_default(),
        ];
        for root in mac_roots {
            if let Ok(entries) = std::fs::read_dir(&root) {
                for entry in entries.flatten() {
                    let java = entry.path().join("Contents/Home/bin/java");
                    if java.exists() {
                        candidate_paths.push(java);
                    }
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        let linux_roots = [
            PathBuf::from("/usr/lib/jvm"),
            PathBuf::from("/usr/java"),
            PathBuf::from("/opt/java"),
        ];
        for root in linux_roots {
            if let Ok(entries) = std::fs::read_dir(&root) {
                for entry in entries.flatten() {
                    let java = entry.path().join("bin/java");
                    if java.exists() {
                        candidate_paths.push(java);
                    }
                }
            }
        }
    }

    // 4. Bare "java" / "java.exe" from PATH
    let bare_exe = PathBuf::from(if cfg!(windows) { "java.exe" } else { "java" });
    if let Some(major) = probe_java_version(&bare_exe) {
        candidates.push((bare_exe, major));
    }

    // Deduplicate candidate paths and probe them
    let mut seen_paths = std::collections::HashSet::new();
    for path in candidate_paths {
        if path.exists() && seen_paths.insert(path.clone()) {
            if let Some(major) = probe_java_version(&path) {
                candidates.push((path, major));
            }
        }
    }

    // Sort: highest major version first, prefer explicit path over bare "java"
    candidates.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| (b.0 != std::path::Path::new("java") && b.0 != std::path::Path::new("java.exe")).cmp(&(a.0 != std::path::Path::new("java") && a.0 != std::path::Path::new("java.exe"))))
    });

    candidates
}

/// Resolve which `java` command to actually invoke: the best available 17+ Java executable,
/// or fallback to bare `"java"` (PATH-resolved).
pub(crate) fn resolve_java_command() -> std::ffi::OsString {
    match detect_java() {
        JavaStatus::Ok { path, .. } => path.into_os_string(),
        JavaStatus::TooOld { path, .. } => path.into_os_string(),
        JavaStatus::Missing => std::ffi::OsString::from(if cfg!(windows) { "java.exe" } else { "java" }),
    }
}

/// Detect whether a usable Java 17+ runtime is available on the system.
pub fn detect_java() -> JavaStatus {
    let runtimes = discover_java_runtimes();
    if let Some((path, major)) = runtimes.iter().find(|(_, m)| *m >= 17) {
        return JavaStatus::Ok {
            major: *major,
            path: path.clone(),
        };
    }
    if let Some((path, major)) = runtimes.first() {
        return JavaStatus::TooOld {
            major: *major,
            path: path.clone(),
        };
    }
    JavaStatus::Missing
}

/// Get the default Forge installation path based on OS
pub fn get_default_forge_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        // Common Windows installation paths
        let paths = [
            // User's AppData
            dirs::data_local_dir().map(|p| p.join("Forge")),
            // Program Files
            Some(PathBuf::from("C:\\Program Files\\Forge")),
            Some(PathBuf::from("C:\\Program Files (x86)\\Forge")),
            // Common user installation locations
            dirs::home_dir().map(|p| p.join("Forge")),
            dirs::desktop_dir().map(|p| p.join("Forge")),
            dirs::document_dir().map(|p| p.join("Forge")),
        ];

        for path_opt in paths {
            if let Some(path) = path_opt {
                // Check for forge.exe or forge-gui-desktop.jar
                let exe_path = path.join("forge.exe");
                if exe_path.exists() {
                    return Some(exe_path);
                }
                let jar_path = path.join("forge-gui-desktop.jar");
                if jar_path.exists() {
                    return Some(jar_path);
                }
                // Check in bin subfolder
                let bin_exe = path.join("bin").join("forge.exe");
                if bin_exe.exists() {
                    return Some(bin_exe);
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let paths = [
            Some(PathBuf::from("/Applications/Forge.app")),
            dirs::home_dir().map(|p| p.join("Applications").join("Forge.app")),
        ];

        for path_opt in paths {
            if let Some(path) = path_opt {
                if path.exists() {
                    return Some(path);
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        let paths = [
            dirs::home_dir().map(|p| p.join("Forge")),
            dirs::home_dir().map(|p| p.join(".local").join("share").join("Forge")),
            Some(PathBuf::from("/opt/forge")),
            Some(PathBuf::from("/usr/local/forge")),
        ];

        for path_opt in paths {
            if let Some(path) = path_opt {
                let jar_path = path.join("forge-gui-desktop.jar");
                if jar_path.exists() {
                    return Some(jar_path);
                }
                let sh_path = path.join("forge.sh");
                if sh_path.exists() {
                    return Some(sh_path);
                }
            }
        }
    }

    None
}

/// Scan a directory for the latest `forge-gui-desktop-*-jar-with-dependencies.jar`.
/// Returns the latest JAR (sorted by version-bearing filename and modification time), or `None` if none found.
pub fn resolve_latest_forge_jar(dir: &std::path::Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut candidates: Vec<(PathBuf, String, std::time::SystemTime)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let path = e.path();
            let name = path.file_name()?.to_string_lossy().to_string();
            let name_lower = name.to_lowercase();
            if name_lower.starts_with("forge-gui-desktop-")
                && name_lower.ends_with("-jar-with-dependencies.jar")
            {
                let modified = e.metadata().ok()?.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                Some((path, name_lower, modified))
            } else {
                None
            }
        })
        .collect();
    // Sort descending: highest version/timestamp in filename first, fallback to newest modified time.
    candidates.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)));
    candidates.into_iter().next().map(|(p, _, _)| p)
}

/// Validate that a Forge path is valid
pub fn validate_forge_path(path: &str) -> bool {
    let path = PathBuf::from(path);
    
    if !path.exists() {
        return false;
    }

    // If it's a directory, check whether it contains a forge-gui-desktop JAR
    if path.is_dir() {
        return resolve_latest_forge_jar(&path).is_some();
    }

    // Check if it's a valid executable
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    
    #[cfg(windows)]
    {
        // On Windows, accept .exe, .jar, or .bat files
        matches!(extension.to_lowercase().as_str(), "exe" | "jar" | "bat")
    }
    
    #[cfg(target_os = "macos")]
    {
        // On macOS, accept .app bundles or .jar files
        path.is_dir() && path.extension().map(|e| e == "app").unwrap_or(false)
            || extension.to_lowercase() == "jar"
    }
    
    #[cfg(target_os = "linux")]
    {
        // On Linux, accept .jar or .sh files, or executables
        extension.to_lowercase() == "jar" 
            || extension.to_lowercase() == "sh"
            || is_executable(&path)
    }
    
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        path.is_file()
    }
}

#[cfg(target_os = "linux")]
fn is_executable(path: &PathBuf) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

use log::debug;

/// The CLI arguments that launch Forge straight into a commander game with the given deck(s)
/// pre-selected: `gui --format commander [--deck <name>] [--deck2 <name2>]`.
///
/// Shared by every launch branch in `launch_forge` below (JAR, Windows exe/cmd/bat, Linux sh,
/// generic fallback) so they can't drift out of sync with each other — which is exactly how the
/// Windows exe/cmd/bat branch previously ended up launching Forge with none of these args at all,
/// even though Forge's own launcher does forward them through to `forge.view.Main` correctly.
fn force_constructed_view_in_preferences() {
    let Some(mut path) = get_forge_deck_directory() else { return; };
    if path.pop() && path.pop() {
        let pref_file = path.join("preferences").join("forge.preferences");
        if pref_file.exists() {
            if let Ok(content) = std::fs::read_to_string(&pref_file) {
                let mut lines: Vec<String> = content.lines().map(|s| s.to_string()).collect();
                let keys_to_update = [
                    ("SUBMENU_CURRENTMENU", "HOME_CONSTRUCTED"),
                    ("SUBMENU_SANCTIONED", "true"),
                    ("SUBMENU_PUZZLE", "false"),
                    ("SUBMENU_QUEST", "false"),
                ];
                let mut modified = false;
                for (key, val) in keys_to_update {
                    let prefix = format!("{}=", key);
                    let mut found = false;
                    for line in lines.iter_mut() {
                        if line.starts_with(&prefix) {
                            let expected = format!("{}={}", key, val);
                            if *line != expected {
                                *line = expected;
                                modified = true;
                            }
                            found = true;
                            break;
                        }
                    }
                    if !found {
                        lines.push(format!("{}={}", key, val));
                        modified = true;
                    }
                }
                if modified {
                    let _ = std::fs::write(&pref_file, lines.join("\n") + "\n");
                }
            }
        }
    }
}

#[allow(dead_code)] // kept as the plain form of forge_launch_args_with_options (used by tests)
fn forge_launch_args(deck_name: Option<&str>, deck2_name: Option<&str>) -> Vec<String> {
    forge_launch_args_with_options(deck_name, deck2_name, false)
}

/// Same as `forge_launch_args`, plus Forge's `--guarantee-cards-under-test` flag. The flag only
/// affects Player 1 and only decks that carry CardsUnderTest, so it is only sent together with
/// a `--deck`.
fn forge_launch_args_with_options(
    deck_name: Option<&str>,
    deck2_name: Option<&str>,
    guarantee_cards_under_test: bool,
) -> Vec<String> {
    forge_launch_args_for_seats(deck_name, deck2_name.as_slice(), guarantee_cards_under_test)
}

/// Most opponents Forge can seat: its lobby holds 8 players, seat 1 is the player's own deck.
pub const MAX_FORGE_OPPONENTS: usize = 7;

/// `--deck2 <name> --deck3 <name> ...`: one option per opponent seat, in order. Extra
/// opponents beyond `MAX_FORGE_OPPONENTS` are dropped. `--deck3`..`--deck8` need a Forge
/// build that knows them (a whole Legacy Game table); older builds exit on them.
fn opponent_seat_args(opponent_names: &[&str]) -> Vec<String> {
    opponent_names
        .iter()
        .take(MAX_FORGE_OPPONENTS)
        .enumerate()
        .flat_map(|(i, name)| [format!("--deck{}", i + 2), (*name).to_string()])
        .collect()
}

/// `--deck2 ...` for the opponents, then `--name1 <player> ...` for every seat that has a player
/// name (index 0 is seat 1). Names beyond the seated players are dropped. `--nameN` needs a Forge
/// build that knows it; older builds exit on it.
fn seat_args(opponent_names: &[&str], seat_names: &[Option<&str>]) -> Vec<String> {
    let seats = 1 + opponent_names.len().min(MAX_FORGE_OPPONENTS);
    let mut args = opponent_seat_args(opponent_names);
    for (i, name) in seat_names.iter().enumerate().take(seats) {
        if let Some(name) = name.map(str::trim).filter(|n| !n.is_empty()) {
            args.push(format!("--name{}", i + 1));
            args.push(name.to_string());
        }
    }
    args
}

/// `forge_launch_args_with_options` for any number of opponents (seats 2..8).
fn forge_launch_args_for_seats(
    deck_name: Option<&str>,
    opponent_names: &[&str],
    guarantee_cards_under_test: bool,
) -> Vec<String> {
    forge_launch_args_for_named_seats(deck_name, opponent_names, &[], guarantee_cards_under_test)
}

/// `forge_launch_args_for_seats` with player names per seat (see `seat_args`).
fn forge_launch_args_for_named_seats(
    deck_name: Option<&str>,
    opponent_names: &[&str],
    seat_names: &[Option<&str>],
    guarantee_cards_under_test: bool,
) -> Vec<String> {
    let mut args = vec!["gui".to_string(), "--format".to_string(), "commander".to_string()];
    if let Some(deck) = deck_name {
        args.push("--deck".to_string());
        args.push(deck.to_string());
    }
    args.extend(seat_args(opponent_names, seat_names));
    if guarantee_cards_under_test && deck_name.is_some() {
        args.push("--guarantee-cards-under-test".to_string());
    }
    args
}

/// Spawns `cmd` and verifies the child is still alive shortly after, instead of trusting
/// `Command::spawn()` alone. `spawn()` succeeding only proves the OS accepted the exec request —
/// it says nothing about whether the launched program did anything useful. A mismatched CLI arg
/// (e.g. a Forge build without the `replay` CLI mode patch — see FORGE_REPLAY_BUG.md) makes
/// Forge print an error and exit within milliseconds; with stdio inherited from this windowed,
/// consoleless app, that error was previously discarded and every caller here reported
/// "launched" success regardless, since they only ever checked `Ok(child)` vs `Err(e)` on
/// spawn() itself. This pipes stderr and gives the process a short grace period so a near-
/// instant crash is reported as a real failure carrying Forge's actual error text.
///
/// ponytail: the grace-period wait is a blocking `thread::sleep`, not an async delay — some
/// callers (e.g. the Play tab's deck-less "🎮 Launch Forge" click) invoke this synchronously on
/// the egui UI thread, so this stalls rendering for up to `GRACE_PERIOD`. Kept short enough
/// (400ms) to be barely perceptible on a single click while still safely catching a crash that
/// happens in the first few hundred ms — a real Forge startup takes seconds. Upgrade path: move
/// this off the UI thread (spawn_blocking / a dedicated async verification step reported back
/// through the same Arc<Mutex<_>> + request_repaint pattern the *_async launch methods already
/// use) if 400ms ever proves noticeable in practice.
///
/// Two later Forge answers are handled as well (FORGE_REMATCH_EXPECTED_BEHAVIOR.md items 2 and 3):
/// - An open Forge that takes the launch over (single-instance handoff) makes this process exit 0
///   with a `Forge handoff:` line; that is a success with no new PID. While such a Forge is open
///   (`forge_accepts_handoff`), the wait is long enough for it to answer, which can include the
///   player deciding whether to leave the match in progress.
/// - A deck with a card Forge doesn't know makes Forge exit with code 3 only once its card
///   database has loaded, about 10 s in. A launch still running after the grace period is
///   watched in the background for `LATE_FAILURE_WINDOW`; an error exit in that time is queued
///   for the UI (`take_late_launch_failures`).
fn spawn_and_verify(
    mut cmd: Command,
    success_message: impl Into<String>,
    deck_path: Option<String>,
    forge_path: String,
) -> Result<ForgeLaunchResult> {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    const GRACE_PERIOD: Duration = Duration::from_millis(400);

    let success_message = success_message.into();
    let handoff_possible = forge_accepts_handoff();
    cmd.stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let pid = child.id();
    let started = Instant::now();
    let stderr_lines = collect_stderr(&mut child);

    let wait = if handoff_possible { HANDOFF_WAIT } else { GRACE_PERIOD };
    let exited = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(Some(status)),
            Ok(None) if started.elapsed() >= wait => break Ok(None),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => break Err(e),
        }
    };

    match exited {
        Ok(Some(status)) => {
            let lines = settled_lines(&stderr_lines);
            if status.success() {
                if let Some(line) = lines.iter().find(|l| l.contains(HANDOFF_MARKER)) {
                    info!("{}", line);
                    return Ok(handoff_result(deck_path, forge_path));
                }
                if started.elapsed() > GRACE_PERIOD {
                    // A native launcher (forge.exe) that started Java and returned, during the
                    // longer wait for a handoff answer: launched, as when it outlives the grace period.
                    info!("{} (launcher returned) PID: {:?}", success_message, pid);
                    watch_for_late_failure(child, stderr_lines, started);
                    return Ok(ForgeLaunchResult::success(success_message, deck_path, Some(forge_path), Some(pid)));
                }
            }
            let detail = failure_detail(&lines);
            let forge_refused = lines.iter().any(|l| LAUNCH_ERROR_PATTERNS.iter().any(|p| l.contains(p)));
            let message = if detail.is_empty() {
                format!("Forge exited immediately (exit status: {})", status)
            } else if forge_refused {
                format!("Forge did not start the game: {}", detail)
            } else {
                format!("Forge exited immediately: {}", detail)
            };
            error!("{}", message);
            Ok(ForgeLaunchResult::failure(message))
        }
        Ok(None) => {
            info!("{} PID: {:?}", success_message, pid);
            watch_for_late_failure(child, stderr_lines, started);
            Ok(ForgeLaunchResult::success(
                success_message,
                deck_path,
                Some(forge_path),
                Some(pid),
            ))
        }
        Err(e) => {
            // Can't determine process state — don't block a possibly-genuine launch on this.
            warn!("Could not verify Forge process state after launch: {}", e);
            Ok(ForgeLaunchResult::success(
                success_message,
                deck_path,
                Some(forge_path),
                Some(pid),
            ))
        }
    }
}

/// Line Forge prints when an already open Forge took the launch over (single-instance handoff).
const HANDOFF_MARKER: &str = "Forge handoff:";

/// How long a launch waits for an open Forge to answer a handoff. The open Forge may first ask the
/// player whether to leave the match in progress, so this is generous; it returns as soon as the
/// launching process exits.
const HANDOFF_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

/// How long after its start a launch is still watched for an error exit. Forge reports an unknown
/// card only once its card database has loaded, about 10 s in on a typical machine.
const LATE_FAILURE_WINDOW: std::time::Duration = std::time::Duration::from_secs(45);

/// Most stderr lines kept per launch (the last ones).
const MAX_STDERR_LINES: usize = 200;

/// Lines Forge prints for a launch it refuses; they make a better message than its whole stderr.
const LAUNCH_ERROR_PATTERNS: &[&str] = &[
    "Unknown card in deck",
    "Deck not found",
    "kept the current match",
    "online game",
    "stayed on its current screen",
    "handoff failed",
    "Unknown GUI option",
];

static LATE_LAUNCH_FAILURES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Launch failures found after the launch had already been reported as started (see
/// `spawn_and_verify`). The UI shows and clears them.
pub fn take_late_launch_failures() -> Vec<String> {
    LATE_LAUNCH_FAILURES.lock().map(|mut v| std::mem::take(&mut *v)).unwrap_or_default()
}

/// The file an open Forge notes its handoff port in (Forge's `InstanceHandoff.instanceFile()`:
/// `forge-gui-instance.txt` in the user's temp folder, which Java and Rust resolve alike).
pub fn forge_instance_file() -> PathBuf {
    std::env::temp_dir().join("forge-gui-instance.txt")
}

/// Cheap check for the UI (called every frame): a Forge that takes later launches over noted its
/// port. A file left behind by a crashed Forge also counts here; see `forge_accepts_handoff`.
pub fn forge_handoff_file_present() -> bool {
    forge_instance_file().is_file()
}

/// True when an open Forge takes later launches over instead of a second Forge opening: something
/// listens on the port its file names. A file left behind by a crashed Forge points at a port no
/// one listens on, so a launch then does not wait for a handoff answer that never comes.
pub fn forge_accepts_handoff() -> bool {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
    let Ok(text) = std::fs::read_to_string(forge_instance_file()) else {
        return false;
    };
    let Some(port) = text.split_whitespace().next().and_then(|p| p.parse::<u16>().ok()) else {
        return false;
    };
    let timeout = std::time::Duration::from_millis(300);
    // Forge listens on Java's loopback address, normally 127.0.0.1 (::1 with IPv6 preferred).
    TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, port)), timeout).is_ok()
        || TcpStream::connect_timeout(&SocketAddr::from((Ipv6Addr::LOCALHOST, port)), timeout).is_ok()
}

fn handoff_result(deck_path: Option<String>, forge_path: String) -> ForgeLaunchResult {
    let mut result = ForgeLaunchResult::success(
        "Forge was already open — the match was started there.",
        deck_path,
        Some(forge_path),
        None, // the open Forge keeps its own PID; the launching process has exited
    );
    result.already_running = true;
    result
}

/// Reads the child's stderr on a thread for as long as it is open (a full pipe would block Forge),
/// keeping the last `MAX_STDERR_LINES` lines.
fn collect_stderr(child: &mut std::process::Child) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
    use std::io::BufRead;
    let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    if let Some(stderr) = child.stderr.take() {
        let sink = std::sync::Arc::clone(&lines);
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                if let Ok(mut v) = sink.lock() {
                    v.push(line);
                    let excess = v.len().saturating_sub(MAX_STDERR_LINES);
                    v.drain(..excess);
                }
            }
        });
    }
    lines
}

/// The lines read so far, after a short pause so the reader catches up with an exited process.
/// (No join: a launcher's child process can hold the pipe open after the launcher exits.)
fn settled_lines(lines: &std::sync::Mutex<Vec<String>>) -> Vec<String> {
    std::thread::sleep(std::time::Duration::from_millis(200));
    lines.lock().map(|v| v.clone()).unwrap_or_default()
}

/// Forge's own error lines for a refused launch if there are any, otherwise all of stderr.
fn failure_detail(lines: &[String]) -> String {
    let errors: Vec<&str> = lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| LAUNCH_ERROR_PATTERNS.iter().any(|p| l.contains(p)))
        .collect();
    if errors.is_empty() {
        lines.join("\n").trim().to_string()
    } else {
        errors.join("\n")
    }
}

/// Keeps watching a launch reported as started, until `LATE_FAILURE_WINDOW` after `started`: an
/// error exit, or Forge's unknown-card line on stderr, is queued for `take_late_launch_failures`.
/// The stderr check also covers a native launcher that returned 0 while the Java process it
/// started (which shares the pipe) refused the deck.
fn watch_for_late_failure(
    mut child: std::process::Child,
    stderr_lines: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    started: std::time::Instant,
) {
    std::thread::spawn(move || {
        let mut exit_status = None;
        loop {
            if exit_status.is_none() {
                match child.try_wait() {
                    Ok(Some(status)) => exit_status = Some(status),
                    Ok(None) => {}
                    Err(_) => return,
                }
            }
            let failed = exit_status.is_some_and(|s| !s.success());
            let unknown_card = stderr_lines
                .lock()
                .map(|v| v.iter().any(|l| l.contains("Unknown card in deck")))
                .unwrap_or(false);
            if failed || unknown_card {
                let lines = settled_lines(&stderr_lines);
                let message = late_failure_message(&lines, exit_status);
                error!("{}", message);
                if let Ok(mut v) = LATE_LAUNCH_FAILURES.lock() {
                    v.push(message);
                }
                return;
            }
            if started.elapsed() >= LATE_FAILURE_WINDOW {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    });
}

fn late_failure_message(lines: &[String], exit_status: Option<std::process::ExitStatus>) -> String {
    let detail = failure_detail(lines);
    if lines.iter().any(|l| l.contains("Unknown card in deck")) {
        format!("Forge did not start the game. {detail} — check the card name (exact English name).")
    } else if detail.is_empty() {
        match exit_status {
            Some(status) => format!("Forge closed during start-up (exit status: {status})."),
            None => "Forge closed during start-up.".to_string(),
        }
    } else {
        format!("Forge did not start the game: {detail}")
    }
}

/// Launch Forge with an optional deck name and optional second deck name.
///
/// For JAR builds the command becomes:
///   java ... -jar <forge.jar> gui --format commander [--deck <name>] [--deck2 <name2>]
#[allow(dead_code)] // plain form of launch_forge_with_options
pub fn launch_forge(forge_path: &str, deck_name: Option<&str>, deck2_name: Option<&str>) -> Result<ForgeLaunchResult> {
    launch_forge_with_options(forge_path, deck_name, deck2_name, false)
}

/// `launch_forge` plus `guarantee_cards_under_test`: passes `--guarantee-cards-under-test` so
/// Forge starts with the deck's tagged cards-under-test guaranteed in the opening hand.
pub fn launch_forge_with_options(
    forge_path: &str,
    deck_name: Option<&str>,
    deck2_name: Option<&str>,
    guarantee_cards_under_test: bool,
) -> Result<ForgeLaunchResult> {
    launch_forge_with_opponents(forge_path, deck_name, deck2_name.as_slice(), guarantee_cards_under_test)
}

/// `launch_forge_with_options` with any number of opponents: `opponent_names[0]` is seat 2
/// (`--deck2`), the next ones seats 3..8.
pub fn launch_forge_with_opponents(
    forge_path: &str,
    deck_name: Option<&str>,
    opponent_names: &[&str],
    guarantee_cards_under_test: bool,
) -> Result<ForgeLaunchResult> {
    launch_forge_with_named_seats(forge_path, deck_name, opponent_names, &[], guarantee_cards_under_test)
}

/// `launch_forge_with_opponents` with player names per seat (`seat_names[0]` is seat 1).
pub fn launch_forge_with_named_seats(
    forge_path: &str,
    deck_name: Option<&str>,
    opponent_names: &[&str],
    seat_names: &[Option<&str>],
    guarantee_cards_under_test: bool,
) -> Result<ForgeLaunchResult> {
    let forge_path_buf = PathBuf::from(forge_path);
    debug!("[launch_forge] Input forge_path: {}", forge_path);
    debug!("[launch_forge] Input deck_name: {:?}", deck_name);
    debug!("[launch_forge] Input opponent_names: {:?}", opponent_names);

    if !forge_path_buf.exists() {
        error!("[launch_forge] Forge path does not exist: {}", forge_path);
        return Ok(ForgeLaunchResult::failure(format!(
            "Forge executable not found at: {}", forge_path
        )));
    }

    force_constructed_view_in_preferences();

    // If a directory was configured, resolve to the latest forge-gui-desktop JAR inside it
    let forge_path_buf = if forge_path_buf.is_dir() {
        debug!("[launch_forge] Forge path is a directory, attempting to resolve latest JAR");
        match resolve_latest_forge_jar(&forge_path_buf) {
            Some(jar) => {
                info!("Resolved Forge directory to latest JAR: {}", jar.display());
                jar
            }
            None => {
                error!("[launch_forge] No forge-gui-desktop JAR found in directory: {}", forge_path);
                return Ok(ForgeLaunchResult::failure(format!(
                    "No forge-gui-desktop JAR found in directory: {}", forge_path
                )));
            }
        }
    } else {
        forge_path_buf
    };

    let resolved_path_str = forge_path_buf.to_string_lossy().to_string();
    info!("Launching Forge from: {}", resolved_path_str);
    if let Some(deck) = deck_name {
        info!("With deck: {}", deck);
    }
    for (i, opponent) in opponent_names.iter().enumerate() {
        info!("With deck{}: {}", i + 2, opponent);
    }

    // Get the directory containing Forge - important for finding dependencies
    let forge_dir = forge_path_buf.parent().map(|p| p.to_path_buf());
    debug!("[launch_forge] Forge directory: {:?}", forge_dir);

    let extension = forge_path_buf.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    debug!("[launch_forge] Forge file extension: {}", extension);

    // Forge is a Java app. Launching a .jar with a missing or too-old Java
    // would "succeed" at spawn() but die immediately with Forge's own
    // "requires JRE 17" dialog — a false positive. Guard against that here so
    // Test Launch and deeplink launches report the real, actionable error.
    if extension == "jar" {
        match detect_java() {
            JavaStatus::Ok { major, path } => {
                debug!("[launch_forge] Detected Java {} at {:?} (OK)", major, path);
            }
            JavaStatus::TooOld { major, .. } => {
                return Ok(ForgeLaunchResult::failure(format!(
                    "Forge needs Java 17 or newer, but Java {} was found. \
                     Install Java 17 (Adoptium Temurin) and try again.",
                    major
                )));
            }
            JavaStatus::Missing => {
                return Ok(ForgeLaunchResult::failure(
                    "Forge needs Java 17 to run, but no Java was found. \
                     Install Java 17 (Adoptium Temurin) and try again.",
                ));
            }
        }
    }

    let cmd = match extension.as_str() {
        "jar" => {
            debug!("[launch_forge] Launching as JAR with java");
            let mut cmd = Command::new(resolve_java_command());
            cmd.arg("-Xmx4096m")
               .arg("-Dio.netty.tryReflectionSetAccessible=true")
               .arg("-Dfile.encoding=UTF-8")
               .arg("-jar")
               .arg(&forge_path_buf);
            debug!("[launch_forge] Java command: java -Xmx4096m ... -jar {} gui --format commander", resolved_path_str);
            if let Some(dir) = &forge_dir {
                debug!("[launch_forge] Setting working directory: {}", dir.display());
                cmd.current_dir(dir);
            }
            cmd.args(forge_launch_args_for_named_seats(deck_name, opponent_names, seat_names, guarantee_cards_under_test));
            cmd
        }
        "exe" | "cmd" | "bat" => {
            debug!("[launch_forge] Launching as Windows executable");
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const DETACHED_PROCESS: u32 = 0x00000008;
                let mut cmd = Command::new(&forge_path_buf);
                debug!("[launch_forge] Executable command: {:?}", &forge_path_buf);
                if let Some(dir) = &forge_dir {
                    debug!("[launch_forge] Setting working directory: {}", dir.display());
                    cmd.current_dir(dir);
                }
                // Forge's native launcher forwards its CLI args straight through to
                // forge.view.Main — confirmed by inspecting the spawned java process's command
                // line — so it needs the same args as every other launch path. This branch
                // previously passed none at all, which is why a specific deck never got
                // pre-selected when Forge was installed as an .exe.
                cmd.args(forge_launch_args_for_named_seats(deck_name, opponent_names, seat_names, guarantee_cards_under_test));
                cmd.creation_flags(DETACHED_PROCESS);
                debug!("[launch_forge] Using DETACHED_PROCESS flag");
                cmd
            }
            #[cfg(not(windows))]
            {
                let mut cmd = Command::new(&forge_path_buf);
                debug!("[launch_forge] Executable command (non-windows): {:?}", &forge_path_buf);
                if let Some(dir) = &forge_dir {
                    debug!("[launch_forge] Setting working directory: {}", dir.display());
                    cmd.current_dir(dir);
                }
                if let Some(deck) = deck_name {
                    debug!("[launch_forge] Adding --deck argument: {}", deck);
                    cmd.arg("--deck").arg(deck);
                }
                cmd.args(seat_args(opponent_names, seat_names));
                if guarantee_cards_under_test && deck_name.is_some() {
                    cmd.arg("--guarantee-cards-under-test");
                }
                cmd
            }
        }
        "app" => {
            debug!("[launch_forge] Launching as macOS app bundle");
            let mut cmd = Command::new("open");
            cmd.arg(&forge_path_buf);
            if deck_name.is_some() || !opponent_names.is_empty() {
                cmd.arg("--args");
                if let Some(deck) = deck_name {
                    debug!("[launch_forge] Adding --deck argument for macOS: {}", deck);
                    cmd.arg("--deck").arg(deck);
                }
                cmd.args(seat_args(opponent_names, seat_names));
                if guarantee_cards_under_test && deck_name.is_some() {
                    cmd.arg("--guarantee-cards-under-test");
                }
            }
            cmd
        }
        "sh" => {
            debug!("[launch_forge] Launching as shell script");
            let mut cmd = Command::new(&forge_path_buf);
            if let Some(dir) = &forge_dir {
                debug!("[launch_forge] Setting working directory: {}", dir.display());
                cmd.current_dir(dir);
            }
            if let Some(deck) = deck_name {
                debug!("[launch_forge] Adding --deck argument: {}", deck);
                cmd.arg("--deck").arg(deck);
            }
            cmd.args(seat_args(opponent_names, seat_names));
            if guarantee_cards_under_test && deck_name.is_some() {
                cmd.arg("--guarantee-cards-under-test");
            }
            cmd
        }
        _ => {
            debug!("[launch_forge] Launching as generic executable");
            let mut cmd = Command::new(&forge_path_buf);
            if let Some(dir) = &forge_dir {
                debug!("[launch_forge] Setting working directory: {}", dir.display());
                cmd.current_dir(dir);
            }
            if let Some(deck) = deck_name {
                debug!("[launch_forge] Adding --deck argument: {}", deck);
                cmd.arg("--deck").arg(deck);
            }
            cmd.args(seat_args(opponent_names, seat_names));
            if guarantee_cards_under_test && deck_name.is_some() {
                cmd.arg("--guarantee-cards-under-test");
            }
            cmd
        }
    };

    debug!("[launch_forge] Spawning and verifying process stays alive");
    spawn_and_verify(
        cmd,
        "Forge launched successfully",
        deck_name.map(|s| s.to_string()),
        resolved_path_str.clone(),
    )
}

/// Launch Forge in replay mode with a specific replay JSON file
///
/// Uses the `replay <path>` CLI mode added to Forge's Main.java (see FORGE_REPLAY_BUG.md).
/// Passes `replay <path>` directly to Forge's CLI on every launch path (JAR, Windows EXE,
/// macOS .app, shell script) — Forge's native launchers all forward CLI args straight through
/// to forge.view.Main, same as the deck-preselect args in launch_forge() above.
pub fn launch_forge_replay(replay_path: &str) -> Result<ForgeLaunchResult> {
    // Log if Forge is already running (window detected)
    if is_forge_window_open() {
        info!("Forge is already running (window detected), but will attempt to launch replay in a new instance.");
    }

    let settings = Settings::load()?;

    let forge_path = match &settings.forge_path {
        Some(path) if !path.is_empty() => path.clone(),
        _ => match get_default_forge_path() {
            Some(path) => path.to_string_lossy().to_string(),
            None => {
                return Ok(ForgeLaunchResult::failure(
                    "Forge path not configured. Please set it in the Setup tab.",
                ));
            }
        },
    };

    let forge_path_buf = PathBuf::from(&forge_path);

    if !forge_path_buf.exists() {
        return Ok(ForgeLaunchResult::failure(format!(
            "Forge executable not found at: {}", forge_path
        )));
    }

    // Resolve directory to latest JAR if needed
    let forge_path_buf = if forge_path_buf.is_dir() {
        match resolve_latest_forge_jar(&forge_path_buf) {
            Some(jar) => {
                info!("Resolved Forge directory to latest JAR: {}", jar.display());
                jar
            }
            None => {
                return Ok(ForgeLaunchResult::failure(format!(
                    "No forge-gui-desktop JAR found in directory: {}", forge_path
                )));
            }
        }
    } else {
        forge_path_buf
    };

    let resolved_path_str = forge_path_buf.to_string_lossy().to_string();
    info!("Launching Forge in replay mode from: {}", resolved_path_str);
    info!("Replay file: {}", replay_path);

    let forge_dir = forge_path_buf.parent().map(|p| p.to_path_buf());
    let extension = forge_path_buf
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    let cmd = match extension.as_str() {
        "jar" => {
            let mut cmd = Command::new(resolve_java_command());
            cmd.arg("-Xmx4096m")
                .arg("-Dio.netty.tryReflectionSetAccessible=true")
                .arg("-Dfile.encoding=UTF-8")
                .arg("-jar")
                .arg(&forge_path_buf);

            if let Some(dir) = &forge_dir {
                cmd.current_dir(dir);
            }

            // Forge replay CLI: `replay <path>`
            cmd.arg("replay").arg(replay_path);

            cmd
        }
        "exe" | "cmd" | "bat" => {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const DETACHED_PROCESS: u32 = 0x00000008;

                let mut cmd = Command::new(&forge_path_buf);
                if let Some(dir) = &forge_dir {
                    cmd.current_dir(dir);
                }
                // Forge's native launcher forwards CLI args straight through to forge.view.Main
                // (confirmed empirically — see launch_forge's Windows branch), so `replay <path>`
                // works here exactly like it does on the JAR/mac/Linux paths below.
                cmd.arg("replay").arg(replay_path);
                cmd.creation_flags(DETACHED_PROCESS);
                cmd
            }
            #[cfg(not(windows))]
            {
                let mut cmd = Command::new(&forge_path_buf);
                if let Some(dir) = &forge_dir {
                    cmd.current_dir(dir);
                }
                cmd.arg("replay").arg(replay_path);
                cmd
            }
        }
        "app" => {
            let mut cmd = Command::new("open");
            cmd.arg(&forge_path_buf);
            cmd.arg("--args").arg("replay").arg(replay_path);
            cmd
        }
        "sh" => {
            let mut cmd = Command::new(&forge_path_buf);
            if let Some(dir) = &forge_dir {
                cmd.current_dir(dir);
            }
            cmd.arg("replay").arg(replay_path);
            cmd
        }
        _ => {
            let mut cmd = Command::new(&forge_path_buf);
            if let Some(dir) = &forge_dir {
                cmd.current_dir(dir);
            }
            cmd.arg("replay").arg(replay_path);
            cmd
        }
    };

    spawn_and_verify(
        cmd,
        "Forge launched in replay mode.",
        Some(replay_path.to_string()),
        resolved_path_str,
    )
}

/// Resolves a deck reference as passed to the launch functions — a direct file path, or a name
/// inside Forge's commander deck directory matching `<stem>` or `<stem>.dck` — to the `.dck` file.
pub(crate) fn resolve_deck_file(path_str: &str) -> Option<PathBuf> {
    let path = PathBuf::from(path_str);
    if path.is_file() {
        return Some(path);
    }
    let dir = get_forge_deck_directory()?;
    [dir.join(path_str), dir.join(format!("{}.dck", path_str))]
        .into_iter()
        .find(|p| p.is_file())
}

/// Helper to read a .dck file and extract the internal deck Name from its metadata header.
/// This is crucial because Windows filenames are sanitized (e.g., replacing colons with underscores),
/// but Forge matches the CLI --deck parameter against the internal "Name=" metadata.
///
/// Resolves `path_str` as a direct file path, or looks inside Forge's commander deck directory
/// matching `<stem>` or `<stem>.dck`.
fn extract_deck_name_from_file(path_str: &str) -> Option<String> {
    if let Some(p) = resolve_deck_file(path_str) {
        if let Ok(content) = std::fs::read_to_string(&p) {
            for line in content.lines() {
                if line.starts_with("Name=") {
                    return Some(line["Name=".len()..].trim().to_string());
                }
            }
        }
    }
    None
}

/// Launch Forge using the path from settings.
///
/// `deck_path` and `deck2_path` may be full file-system paths (e.g. `.../decks/MyDeck.dck`)
/// or plain deck names. The internal deck name is extracted from the .dck file header if possible,
/// falling back to the file stem, and passed to Forge as `--deck` / `--deck2`.
pub fn launch_forge_from_settings(deck_path: Option<&str>, deck2_path: Option<&str>) -> Result<ForgeLaunchResult> {
    launch_forge_from_settings_with_options(deck_path, deck2_path, false)
}

/// `launch_forge_from_settings` plus Forge's `--guarantee-cards-under-test` flag.
pub fn launch_forge_from_settings_with_options(
    deck_path: Option<&str>,
    deck2_path: Option<&str>,
    guarantee_cards_under_test: bool,
) -> Result<ForgeLaunchResult> {
    launch_forge_from_settings_with_opponents(deck_path, deck2_path.as_slice(), guarantee_cards_under_test)
}

/// `launch_forge_from_settings_with_options` with any number of opponent decks (seats 2..8).
///
/// A Forge build from before seats 3..8 exits on `--deck3`; then this launches once more with
/// only the first opponent, so an outdated Forge still plays a normal 1-on-1 game.
pub fn launch_forge_from_settings_with_opponents(
    deck_path: Option<&str>,
    opponent_paths: &[&str],
    guarantee_cards_under_test: bool,
) -> Result<ForgeLaunchResult> {
    launch_forge_from_settings_with_named_seats(deck_path, opponent_paths, &[], guarantee_cards_under_test)
}

/// `launch_forge_from_settings_with_opponents` with player names per seat (`seat_names[0]` is
/// seat 1), e.g. the Legacy Game players. A Forge build without `--nameN` gets the same launch
/// without names; one without `--deck3` falls back to the first opponent.
pub fn launch_forge_from_settings_with_named_seats(
    deck_path: Option<&str>,
    opponent_paths: &[&str],
    seat_names: &[Option<&str>],
    guarantee_cards_under_test: bool,
) -> Result<ForgeLaunchResult> {
    // Log if Forge is already running, but do not skip launch
    if is_forge_window_open() {
        info!("Forge is already running (window detected), but will attempt to launch again.");
    }

    let settings = Settings::load()?;

    let forge_path = match &settings.forge_path {
        Some(path) if !path.is_empty() => path.clone(),
        _ => {
            match get_default_forge_path() {
                Some(path) => path.to_string_lossy().to_string(),
                None => {
                    return Ok(ForgeLaunchResult::failure(
                        "Forge path not configured. Please set it in the Setup tab."
                    ));
                }
            }
        }
    };

    // Extract deck names (internal Name or file stem) from paths so Forge receives the matching identifier.
    let deck_name = deck_path.map(|p| {
        extract_deck_name_from_file(p).unwrap_or_else(|| {
            PathBuf::from(p)
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| p.to_string())
        })
    });
    let opponent_names: Vec<String> = opponent_paths
        .iter()
        .map(|p| {
            extract_deck_name_from_file(p).unwrap_or_else(|| {
                PathBuf::from(p)
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| p.to_string())
            })
        })
        .collect();
    let opponent_refs: Vec<&str> = opponent_names.iter().map(String::as_str).collect();

    // Older Forge builds exit on options they do not know: drop the player names (`--nameN`),
    // then the extra seats (`--deck3`..), and launch again.
    let mut names: &[Option<&str>] = seat_names;
    let mut opponents: &[&str] = &opponent_refs;
    let mut notes: Vec<String> = Vec::new();
    loop {
        let mut result = launch_forge_with_named_seats(
            &forge_path,
            deck_name.as_deref(),
            opponents,
            names,
            guarantee_cards_under_test,
        )?;
        if !result.success && !names.is_empty() && is_unknown_name_option_error(&result.message) {
            warn!("This Forge build cannot name seats; launching without player names.");
            names = &[];
            notes.push("Update Forge to see the players' names at the table.".to_string());
            continue;
        }
        if !result.success && opponents.len() > 1 && is_unknown_seat_option_error(&result.message) {
            warn!("This Forge build cannot seat more than 2 players; launching against the first opponent only.");
            notes.push(format!(
                "Your Forge cannot seat a whole table yet, so only {} plays against you. Update Forge to play against all opponents.",
                opponents[0]
            ));
            opponents = &opponents[..1];
            continue;
        }
        if result.success && !notes.is_empty() {
            result.message = format!("{} {}", result.message, notes.join(" "));
        }
        // Remember what was launched for "Rematch with a change" — the original request, not
        // the trimmed fallback, so a rematch after a Forge update gets the whole table again.
        if result.success {
            if let Some(deck) = deck_path {
                crate::rematch::record_launch(crate::rematch::LastLaunch {
                    deck_path: deck.to_string(),
                    opponent_paths: opponent_paths.iter().map(|p| p.to_string()).collect(),
                    seat_names: seat_names.iter().map(|n| n.map(str::to_string)).collect(),
                    guarantee_cards_under_test,
                });
            }
        }
        return Ok(result);
    }
}

/// Forge's own error for a name option it does not know, i.e. a build from before `--name1`.
fn is_unknown_name_option_error(message: &str) -> bool {
    message.contains("Unknown GUI option: --name")
}

/// Forge's own error for a deck option it does not know, i.e. a build from before `--deck3`.
fn is_unknown_seat_option_error(message: &str) -> bool {
    message.contains("Unknown GUI option: --deck")
}

/// Get the Forge deck directory (where decks should be saved).
///
/// Forge keeps its user profile (decks, preferences, saves) in the OS user-data
/// directory, not next to the installed executable — so this must match
/// `deck::get_deck_directory()` rather than deriving from the configured `forge_path`.
pub fn get_forge_deck_directory() -> Option<PathBuf> {
    crate::deck::get_deck_directory().ok()
}

/// List deck names (file stems of `.dck` files) available in the Forge deck directory.
pub fn list_forge_decks() -> Vec<String> {
    let Some(dir) = get_forge_deck_directory() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut decks: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().map(|x| x == "dck").unwrap_or(false))
        .filter_map(|e| {
            e.path()
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
        })
        .collect();
    decks.sort_unstable();
    decks
}

/// Check if a process with the given PID is still running
pub fn is_process_running(pid: u32) -> bool {
    #[cfg(windows)]
    {
        use winapi::um::processthreadsapi::{GetExitCodeProcess, OpenProcess};
        use winapi::um::handleapi::CloseHandle;

        // PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;

        // OpenProcess succeeding is NOT proof the process is running: an exited process's
        // kernel object stays openable for as long as anyone (AV, shell, a parent) still holds
        // a handle to it. Treating that as "alive" made the Connector believe Forge was open
        // hours after it closed (close-confirmation dialog, endless periodic gamelog scans).
        // The exit code is only STILL_ACTIVE while the process is actually running.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return false;
            }
            let mut exit_code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut exit_code);
            CloseHandle(handle);
            ok != 0 && exit_code == STILL_ACTIVE
        }
    }
    
    #[cfg(not(windows))]
    {
        // On Unix, check /proc/PID or use kill -0
        std::path::Path::new(&format!("/proc/{}", pid)).exists()
    }
}

/// Check if a Forge window is currently open by scanning all visible window titles.
/// This is needed because forge.exe is a launcher that spawns java.exe and exits immediately.
/// The actual Forge game runs as a Java process with a window titled "Forge ...".
pub fn is_forge_window_open() -> bool {
    #[cfg(windows)]
    {
        use winapi::um::winuser::{EnumWindows, GetWindowTextW, IsWindowVisible, GetWindowThreadProcessId};
        use winapi::shared::windef::HWND;
        use winapi::shared::minwindef::{BOOL, LPARAM, TRUE};
        
        unsafe extern "system" fn enum_callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
            unsafe {
                if IsWindowVisible(hwnd) == 0 {
                    return TRUE; // continue
                }
                let mut buf = [0u16; 256];
                let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
                if len > 0 {
                    let title = String::from_utf16_lossy(&buf[..len as usize]);
                    if title.contains("Forge") {
                        // Get process ID of the window to verify if it's the actual Forge game
                        // (either java.exe/javaw.exe for jar launch, or forge.exe for native launcher).
                        // This prevents false positives from browser tabs, VS Code, or explorer windows
                        // that happen to contain "Forge" in their title.
                        let mut pid = 0;
                        GetWindowThreadProcessId(hwnd, &mut pid);
                        if pid != 0 {
                            use winapi::um::processthreadsapi::OpenProcess;
                            use winapi::um::handleapi::CloseHandle;
                            
                            unsafe extern "system" {
                                fn QueryFullProcessImageNameW(
                                    hProcess: *mut winapi::ctypes::c_void,
                                    dwFlags: u32,
                                    lpExeName: *mut u16,
                                    lpdwSize: *mut u32,
                                ) -> i32;
                            }
                            
                            const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
                            
                            let h_process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                            if !h_process.is_null() {
                                let mut img_buf = [0u16; 1024];
                                let mut size = img_buf.len() as u32;
                                if QueryFullProcessImageNameW(h_process, 0, img_buf.as_mut_ptr(), &mut size) != 0 {
                                    let img_path = String::from_utf16_lossy(&img_buf[..size as usize]);
                                    let exe_name = img_path
                                        .split('\\')
                                        .last()
                                        .unwrap_or("")
                                        .to_lowercase();
                                    
                                    if exe_name == "forge.exe"
                                        || exe_name == "java.exe"
                                        || exe_name == "javaw.exe"
                                        || exe_name == "forge"
                                        || exe_name == "java"
                                        || exe_name == "javaw"
                                    {
                                        let found = &mut *(lparam as *mut bool);
                                        *found = true;
                                        CloseHandle(h_process);
                                        return 0; // stop enumeration
                                    }
                                }
                                CloseHandle(h_process);
                            }
                        }
                    }
                }
                TRUE // continue
            }
        }
        
        let mut found = false;
        unsafe {
            EnumWindows(Some(enum_callback), &mut found as *mut bool as LPARAM);
        }
        found
    }
    
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: an exited process whose handle is still held (here by our own `Child`)
    /// stays openable via OpenProcess and must still be reported as not running.
    #[cfg(windows)]
    #[test]
    fn test_is_process_running_exited_process_with_open_handle() {
        let mut child = Command::new("cmd").args(["/c", "exit 0"]).spawn().expect("spawn cmd");
        let pid = child.id();
        child.wait().expect("wait cmd");
        // `child` is still alive here, so the process object (and its PID) is not yet released.
        assert!(!is_process_running(pid), "exited process reported as running");
        drop(child);
    }

    #[cfg(windows)]
    #[test]
    fn test_is_process_running_live_process() {
        let mut child = Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn ping");
        assert!(is_process_running(child.id()), "live process reported as not running");
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn test_validate_forge_path_nonexistent() {
        assert!(!validate_forge_path("/nonexistent/path/forge.exe"));
    }

    #[test]
    fn test_get_default_forge_path() {
        // This just tests that the function doesn't panic
        let _ = get_default_forge_path();
    }

    #[test]
    fn forge_launch_args_no_decks() {
        assert_eq!(
            forge_launch_args(None, None),
            vec!["gui", "--format", "commander"]
        );
    }

    #[test]
    fn forge_launch_args_one_deck() {
        assert_eq!(
            forge_launch_args(Some("Aggro"), None),
            vec!["gui", "--format", "commander", "--deck", "Aggro"]
        );
    }

    #[test]
    fn forge_launch_args_guarantee_flag_needs_a_deck() {
        assert_eq!(
            forge_launch_args_with_options(Some("Aggro"), Some("Control"), true),
            vec![
                "gui",
                "--format",
                "commander",
                "--deck",
                "Aggro",
                "--deck2",
                "Control",
                "--guarantee-cards-under-test"
            ]
        );
        assert_eq!(
            forge_launch_args_with_options(None, None, true),
            vec!["gui", "--format", "commander"]
        );
        assert_eq!(
            forge_launch_args_with_options(Some("Aggro"), None, false),
            vec!["gui", "--format", "commander", "--deck", "Aggro"]
        );
    }

    #[test]
    fn forge_launch_args_seat_every_opponent() {
        assert_eq!(
            forge_launch_args_for_seats(Some("Me"), &["A", "B", "C"], false),
            vec![
                "gui", "--format", "commander", "--deck", "Me", "--deck2", "A", "--deck3", "B",
                "--deck4", "C"
            ]
        );
        let nine = ["1", "2", "3", "4", "5", "6", "7", "8", "9"];
        let args = forge_launch_args_for_seats(Some("Me"), &nine, false);
        assert!(args.contains(&"--deck8".to_string()));
        assert!(!args.contains(&"--deck9".to_string()));
    }

    #[test]
    fn named_seats_add_name_options_after_the_decks() {
        assert_eq!(
            seat_args(&["Borg", "Klingons"], &[Some("killriam"), None, Some(" Q ")]),
            vec!["--deck2", "Borg", "--deck3", "Klingons", "--name1", "killriam", "--name3", "Q"]
        );
        // A name for a seat nobody sits in is dropped.
        assert_eq!(seat_args(&["Borg"], &[None, Some("a"), Some("b")]), vec!["--deck2", "Borg", "--name2", "a"]);
        assert!(is_unknown_name_option_error("Unknown GUI option: --name1"));
        assert!(!is_unknown_name_option_error("Unknown GUI option: --deck3"));
    }

    #[test]
    fn unknown_seat_option_is_recognised() {
        assert!(is_unknown_seat_option_error(
            "Forge exited immediately: java.lang.IllegalArgumentException: Unknown GUI option: --deck3"
        ));
        assert!(!is_unknown_seat_option_error("Forge exited immediately (exit status: 1)"));
    }

    #[test]
    fn forge_launch_args_two_decks() {
        assert_eq!(
            forge_launch_args(Some("Aggro"), Some("Control")),
            vec!["gui", "--format", "commander", "--deck", "Aggro", "--deck2", "Control"]
        );
    }

    #[test]
    fn java_home_preferred_when_valid_17_plus() {
        // The exact scenario this fix exists for: JAVA_HOME points at a valid 17+ install, even
        // though whatever's first on PATH might be an unrelated, older JRE (e.g. a stray Java 8).
        assert!(java_home_is_preferred(Some(17)));
        assert!(java_home_is_preferred(Some(21)));
    }

    #[test]
    fn java_home_not_preferred_when_too_old_or_unset() {
        assert!(!java_home_is_preferred(Some(8)));
        assert!(!java_home_is_preferred(None));
    }

    // Regression coverage for the "Unknown mode" replay bug (FORGE_REPLAY_BUG.md): spawn()
    // succeeding was previously treated as "launched", even when the process crashed within
    // milliseconds. These exercise spawn_and_verify() directly against real short-lived
    // processes rather than mocking Command, since std::process::Command isn't mockable.
    #[cfg(windows)]
    #[test]
    fn spawn_and_verify_reports_failure_on_immediate_exit() {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "exit", "1"]);
        let result = spawn_and_verify(cmd, "should not appear", None, "test".to_string())
            .expect("spawn itself should succeed even though the process exits immediately");
        assert!(!result.success);
        assert!(
            result.message.contains("exited immediately"),
            "message was: {}",
            result.message
        );
    }

    #[cfg(windows)]
    #[test]
    fn spawn_and_verify_reports_success_when_process_outlives_grace_period() {
        // ping takes ~2s for 3 pings — comfortably longer than the 400ms grace period.
        let mut cmd = Command::new("ping");
        cmd.args(["127.0.0.1", "-n", "3"]);
        cmd.stdout(std::process::Stdio::null());
        let result =
            spawn_and_verify(cmd, "launched", None, "test".to_string()).expect("spawn should succeed");
        assert!(result.success, "message was: {}", result.message);
        assert_eq!(result.message, "launched");
    }

    #[cfg(windows)]
    #[test]
    fn spawn_and_verify_treats_a_handoff_to_the_open_forge_as_success() {
        // What a second `gui` launch does when an open Forge takes it over: exit 0 at once with
        // the handoff line on stderr.
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "echo Forge handoff: the running Forge took over this launch 1>&2 & exit 0"]);
        let result = spawn_and_verify(cmd, "launched", Some("deck".into()), "test".to_string())
            .expect("spawn should succeed");
        assert!(result.success, "message was: {}", result.message);
        assert!(result.already_running);
        assert_eq!(result.pid, None, "the launching process is gone; the open Forge keeps its PID");
    }

    #[cfg(windows)]
    #[test]
    fn spawn_and_verify_reports_a_refused_handoff_with_forges_reason() {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "echo noise 1>&2 & echo The player kept the current match open in Forge 1>&2 & exit 4"]);
        let result = spawn_and_verify(cmd, "launched", None, "test".to_string()).expect("spawn should succeed");
        assert!(!result.success);
        assert!(result.message.contains("kept the current match"), "message was: {}", result.message);
        assert!(!result.message.contains("noise"), "Forge's own reason replaces the rest of stderr: {}", result.message);
    }

    #[cfg(windows)]
    #[test]
    fn spawn_and_verify_queues_an_unknown_card_reported_after_the_grace_period() {
        // Forge reports an unknown card only after its card database loaded (~10 s); here ~1 s.
        let mut cmd = Command::new("cmd");
        cmd.args([
            "/C",
            "ping 127.0.0.1 -n 2 >nul & echo Unknown card in deck \"Late Test Deck\": \"Notacard Xyz\" 1>&2 & exit 3",
        ]);
        let result = spawn_and_verify(cmd, "launched", None, "test".to_string()).expect("spawn should succeed");
        if !result.success {
            // A Forge open on this machine makes the launch wait for its exit instead (handoff
            // wait); the refusal is then reported right away rather than queued.
            assert!(forge_accepts_handoff(), "only a handoff wait reports it at once: {}", result.message);
            assert!(result.message.contains("Notacard Xyz"), "message was: {}", result.message);
            return;
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut seen = Vec::new();
        while std::time::Instant::now() < deadline {
            seen.extend(take_late_launch_failures());
            if seen.iter().any(|m| m.contains("Late Test Deck")) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let message = seen.iter().find(|m| m.contains("Late Test Deck")).expect("late failure queued");
        assert!(message.contains("Notacard Xyz"), "message was: {message}");
        assert!(message.contains("check the card name"), "message was: {message}");
    }

    #[test]
    fn failure_detail_prefers_forges_error_lines() {
        let lines: Vec<String> = ["Error handling registered!", "Unknown card in deck \"D\": \"X\"", "more noise"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(failure_detail(&lines), "Unknown card in deck \"D\": \"X\"");
        let plain: Vec<String> = vec!["something broke".to_string()];
        assert_eq!(failure_detail(&plain), "something broke");
    }

    #[test]
    fn resolve_latest_forge_jar_picks_latest_when_multiple_versions_exist() {
        let dest = std::env::temp_dir().join("mamo-connector-resolve-forge-jars-test");
        let _ = std::fs::remove_dir_all(&dest);
        std::fs::create_dir_all(&dest).unwrap();

        let v1_jar = dest.join("forge-gui-desktop-2.0.14-SNAPSHOT-08.13-2020-jar-with-dependencies.jar");
        let v2_jar = dest.join("forge-gui-desktop-2.0.14-SNAPSHOT-08.17-1341-jar-with-dependencies.jar");
        let v3_jar = dest.join("forge-gui-desktop-2.0.15-SNAPSHOT-08.18-0900-jar-with-dependencies.jar");

        std::fs::write(&v1_jar, b"v1").unwrap();
        std::fs::write(&v2_jar, b"v2").unwrap();
        std::fs::write(&v3_jar, b"v3").unwrap();

        let resolved = resolve_latest_forge_jar(&dest).expect("should resolve latest jar");
        assert_eq!(resolved, v3_jar);

        let _ = std::fs::remove_file(&v3_jar);
        let resolved_v2 = resolve_latest_forge_jar(&dest).expect("should resolve v2 jar");
        assert_eq!(resolved_v2, v2_jar);

        let _ = std::fs::remove_dir_all(&dest);
    }

    #[test]
    fn extract_deck_name_from_file_reads_direct_path() {
        let temp_dir = std::env::temp_dir().join("mamo-connector-extract-deck-test");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let deck_file = temp_dir.join("test_deck.dck");
        std::fs::write(&deck_file, "[metadata]\nName=My Awesome Deck\n\n[Main]\n1 Sol Ring\n").unwrap();

        let extracted = extract_deck_name_from_file(&deck_file.to_string_lossy());
        assert_eq!(extracted, Some("My Awesome Deck".to_string()));

        let nonexistent = extract_deck_name_from_file(&temp_dir.join("nonexistent.dck").to_string_lossy());
        assert_eq!(nonexistent, None);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
