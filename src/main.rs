mod agent_access;
mod commands;
mod deck;
mod deeplink;
mod download;
mod forge;
mod gamelog;
mod install;
mod proxy_print;
mod proxy_setup;
mod rematch;
mod registration;
mod secrets;
mod settings;
mod simulation;
mod slot_experiment;
mod ui;
mod user_decks;

use anyhow::Result;
use deeplink::parse_deeplink;
use log::{error, info, warn};
use registration::RegistrationOutcome;
use std::fs;
use std::path::PathBuf;

pub const SCHEME: &str = "mamoConnector";
const SCHEME_PREFIX: &str = "mamoConnector://";

/// Get the path to the pending command file
pub fn get_pending_command_path() -> PathBuf {
    let config_dir = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("MamoConnector");
    
    // Ensure directory exists
    let _ = fs::create_dir_all(&config_dir);
    
    config_dir.join("pending_command.txt")
}

/// Check if another instance is already running using a lock file
fn check_single_instance() -> Option<std::fs::File> {
    let config_dir = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("MamoConnector");
    
    let _ = fs::create_dir_all(&config_dir);
    let lock_path = config_dir.join("instance.lock");
    
    // Try to obtain the lock, retrying for up to 1 second (10 x 100ms)
    // to allow a restarting/exiting parent process to release its handle.
    for _ in 0..10 {
        let file_attempt = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&lock_path);

        if let Ok(file) = file_attempt {
            #[cfg(windows)]
            {
                use std::os::windows::io::AsRawHandle;
                use winapi::um::fileapi::LockFile;
                
                let handle = file.as_raw_handle();
                let locked = unsafe { LockFile(handle as *mut _, 0, 0, 1, 0) };
                
                if locked != 0 {
                    return Some(file);
                }
            }
            
            #[cfg(not(windows))]
            {
                return Some(file);
            }
        }
        
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    None
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        error!("Application error: {err:?}");
    }
}

async fn run() -> Result<()> {
    init_logging();

    info!("Starting Mamo Connector launcher");

    let args: Vec<String> = std::env::args().skip(1).collect();

    // Release builds only: if we're not already running from our stable install location
    // (e.g. this is a fresh download sitting in the user's Downloads folder), copy ourselves
    // there and hand off to that copy instead. Must happen before the single-instance lock is
    // taken and before registering the URL scheme, so this (soon-to-be-discarded) process never
    // becomes "primary" — the relocated copy does that itself, from its stable path, as if it
    // were simply starting up normally.
    if install::relocate_to_stable_location(&args) {
        info!("Relocated to stable install location; handing off and exiting.");
        return Ok(());
    }

    let deeplink = parse_deeplink(&args, SCHEME_PREFIX);

    // Check for single instance
    let lock_file = check_single_instance();
    
    if lock_file.is_none() && deeplink.is_some() {
        // Another instance is running, send the command to it via file
        info!("Another instance is running. Sending command via pending file.");
        
        if let Some(ref dl) = deeplink {
            let pending_path = get_pending_command_path();
            if let Err(e) = fs::write(&pending_path, &dl.raw) {
                error!("Failed to write pending command: {}", e);
            } else {
                info!("Wrote pending command to {:?}", pending_path);
            }
        }
        
        // Exit - the other instance will pick up the command
        return Ok(());
    } else if lock_file.is_none() {
        // Another instance is running but no deeplink - just don't open a new window
        warn!("Another instance is already running. Exiting.");
        return Ok(());
    }
    
    // We are the primary instance - keep the lock file open (it will be held until we exit)
    let _lock = lock_file;
    
    let registration = match registration::ensure_registered(SCHEME) {
        Ok(outcome) => outcome,
        Err(err) => {
            error!("Failed to register custom scheme: {err:?}");
            RegistrationOutcome::failed(err.to_string())
        }
    };

    // Ensure the bundled standard AI opponent deck exists in Forge's deck directory.
    if let Err(e) = deck::ensure_dummy_defender_deck() {
        warn!("Could not deploy bundled dummy defender deck: {}", e);
    }

    // Don't process the command here - let the UI handle it with progress logging
    // The UI will switch to Activity tab and show real-time progress
    let command_result: Option<commands::CommandResult> = None;

    info!("Launching UI with {} arguments, deeplink: {:?}", args.len(), deeplink.as_ref().map(|d| deeplink::redact(&d.raw)));

    ui::launch(registration, args, deeplink, command_result)?;

    Ok(())
}

/// The Connector has no console window, so its log also goes to `%APPDATA%\MamoConnector\connector.log`
/// (moved to `connector.previous.log` once it passes 5 MB), and a crash (panic) is written there with
/// its backtrace before the process ends.
fn init_logging() {
    const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
    let dir = dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("MamoConnector");
    let _ = fs::create_dir_all(&dir);
    let path = dir.join("connector.log");
    if fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
        // Fails while another Connector instance has the file open; it then just keeps growing
        let _ = fs::rename(&path, dir.join("connector.previous.log"));
    }
    let file = fs::OpenOptions::new().create(true).append(true).open(&path).ok();
    let mut builder = env_logger::builder();
    builder
        .format_timestamp_secs()
        .filter_level(log::LevelFilter::Warn)
        .filter_module("mamo_connector", log::LevelFilter::Info)
        .parse_default_env();
    if let Some(file) = file {
        builder.target(env_logger::Target::Pipe(Box::new(TeeLog(file))));
    }
    let _ = builder.try_init();

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!("CRASH: {}\n{}", info, std::backtrace::Backtrace::force_capture());
        default_hook(info);
    }));
}

/// Writes the log to the file and, for development runs from a console, to stderr.
struct TeeLog(fs::File);

impl std::io::Write for TeeLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = std::io::stderr().write_all(buf);
        self.0.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}
