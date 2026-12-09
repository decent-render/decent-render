//! Decent Render App — Tauri backend.
//!
//! Bridges supervisor-core to the webview. The supervisor connection runs in
//! a background tokio task; status updates and log lines flow to the UI via
//! Tauri events via proper async forwarder tasks (no polling). UI commands
//! (start, stop, toggle) flow back through the shared Observability bundle.
//!
//! This is the proof of "two skins, one core": the app drives the exact same
//! `connection::run` as the CLI. The only difference is that channels are
//! attached.

#![cfg_attr(
    all(not(debug_assertions), target_os = "macos"),
    windows_subsystem = "windows"
)]

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use supervisor_core::capabilities::detect_capabilities;
use supervisor_core::connection::{self, ConnectionConfig};
use supervisor_core::protocol::{Platform, RegisterMessage, PROTOCOL_VERSION};
use supervisor_core::status::{ConnectionState, LogLine, Observability, SupervisorStatus};
use tauri::{Emitter, State};
use tokio::sync::{oneshot, Mutex};

const SUPERVISOR_VERSION: &str = "rust-0.0.1-app";
const TENANT: &str = "driffs";

/// App state: the observability bundle + a handle to the connection task.
struct AppState {
    obs: Observability,
    conn: Arc<Mutex<Option<ConnectionHandle>>>,
}

/// Tracks the connection task + its shutdown signal + forwarder tasks.
/// On Stop, we fire the shutdown signal first (graceful), then abort
/// everything and clear the mutex so a fresh Start always succeeds.
struct ConnectionHandle {
    shutdown: Option<oneshot::Sender<()>>,
    conn_task: tokio::task::JoinHandle<()>,
    status_forward: tokio::task::JoinHandle<()>,
    log_forward: tokio::task::JoinHandle<()>,
}

/// Persisted app config (dispatch URL + workdir + allow-real-jobs default).
/// The token is stored separately in the OS keychain.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppConfig {
    dispatch_url: String,
    workdir_root: Option<String>,
    allow_real_jobs_default: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            dispatch_url: supervisor_core::dispatch_url::DEFAULT_DISPATCH_WS.into(),
            workdir_root: None,
            allow_real_jobs_default: false,
        }
    }
}

fn config_path() -> std::path::PathBuf {
    let dir = dirs_next::config_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("decent-render");
    let _ = std::fs::create_dir_all(&dir);
    dir.join("config.json")
}

fn load_config() -> AppConfig {
    match std::fs::read_to_string(config_path()) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => AppConfig::default(),
    }
}

fn save_config(config: &AppConfig) {
    if let Ok(text) = serde_json::to_string_pretty(config) {
        let _ = std::fs::write(config_path(), text);
    }
}

// ── Token storage (OS keychain via keyring crate) ──────────────────────────

const KEYCHAIN_SERVICE: &str = "decent-render";
const KEYCHAIN_USER: &str = "worker-token";

fn load_token() -> String {
    keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_USER)
        .and_then(|e| e.get_password())
        .unwrap_or_default()
}

fn save_token(token: &str) {
    if let Ok(entry) = keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_USER) {
        if token.is_empty() {
            let _ = entry.delete_credential();
        } else {
            let _ = entry.set_password(token);
        }
    }
}

fn detect_chip() -> String {
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("sysctl")
            .args(["-n", "machdep.cpu.brand_string"])
            .output()
        {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return format!("{s} ({})", std::env::consts::OS);
            }
        }
    }
    format!("{} ({})", std::env::consts::ARCH, std::env::consts::OS)
}

fn detect_ram_gb() -> u32 {
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output()
        {
            if let Ok(bytes) = String::from_utf8_lossy(&out.stdout).trim().parse::<u64>() {
                return (bytes / (1024 * 1024 * 1024)) as u32;
            }
        }
    }
    0
}

/// Deliberately takes no arguments — see build_register in bins/decent: the
/// GPU capability must not be the operator's willingness switch.
fn make_register() -> RegisterMessage {
    RegisterMessage {
        tenant: TENANT.into(),
        protocol_version: PROTOCOL_VERSION,
        operator: None,
        platform: Platform::Company,
        chip: detect_chip(),
        ram_gb: detect_ram_gb(),
        supervisor_version: SUPERVISOR_VERSION.into(),
        payload_version: "none".into(),
        // Probed hardware, NOT the operator's willingness switch. Wiring gpu to
        // allow_real_jobs meant any node with the switch on advertised itself as
        // GPU-capable, so dispatch would send it work it could not render.
        capabilities: detect_capabilities(),
        // The app does not track sleep or crashes; the CLI node reports them.
        last_offline_reason: None,
        restarted_after_crash_at: None,
    }
}

// ── Tauri commands ─────────────────────────────────────────────────────────

#[tauri::command]
fn get_config() -> AppConfig {
    load_config()
}

#[tauri::command]
fn save_app_config(
    dispatch_url: String,
    workdir_root: Option<String>,
    allow_real_jobs_default: bool,
) {
    save_config(&AppConfig {
        dispatch_url,
        workdir_root,
        allow_real_jobs_default,
    });
}

#[tauri::command]
fn get_token() -> String {
    load_token()
}

/// Same shape gate as `decent login`: a placeholder, a truncated paste or a
/// JWT from some other system is refused with a message that names what was
/// wrong — the keychain never receives it.
#[tauri::command]
fn save_token_cmd(token: String) -> Result<(), String> {
    let token = token.trim();
    supervisor_core::worker_token::validate_worker_token_shape(token).map_err(|e| e.to_string())?;
    save_token(token);
    Ok(())
}

#[tauri::command]
fn get_status(state: State<'_, AppState>) -> SupervisorStatus {
    state.obs.borrow_status()
}

#[tauri::command]
fn get_allow_real_jobs(state: State<'_, AppState>) -> bool {
    state.obs.allows_real_jobs()
}

#[tauri::command]
fn set_allow_real_jobs(state: State<'_, AppState>, value: bool) {
    state.obs.set_allow_real_jobs(value);
}

#[tauri::command]
async fn start_connection(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    dispatch_url: String,
    token: String,
) -> Result<(), String> {
    // Same gate as the CLI: a ws:// URL to a remote host would ship the
    // worker token in cleartext. Refused before the token is even saved.
    supervisor_core::dispatch_url::validate_dispatch_url(&dispatch_url)
        .map_err(|e| e.to_string())?;
    supervisor_core::worker_token::validate_worker_token_shape(token.trim())
        .map_err(|e| e.to_string())?;
    let mut conn_guard = state.conn.lock().await;
    if conn_guard.is_some() {
        return Err("Connection already running".into());
    }

    // Reset status for a fresh connection.
    state.obs.update_status(|s| {
        s.connection = ConnectionState::Disconnected;
        s.current_job = None;
        s.last_error = None;
    });
    state.obs.log(LogLine::info("Starting connection…"));

    // Save token to keychain for next launch.
    save_token(&token);

    let obs = state.obs.clone();
    let register = make_register();
    let config = ConnectionConfig::new(dispatch_url, token);
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    // Spawn two forwarder tasks: one for status, one for logs.
    let status_app = app.clone();
    let status_rx = obs.status_tx.as_ref().map(|tx| tx.subscribe());
    let status_forward = tokio::spawn(async move {
        let mut rx = match status_rx {
            Some(rx) => rx,
            None => return,
        };
        let _ = status_app.emit("status-update", &*rx.borrow());
        while rx.changed().await.is_ok() {
            let status = rx.borrow_and_update().clone();
            let _ = status_app.emit("status-update", &status);
        }
    });

    let log_app = app.clone();
    let log_rx = obs.log_tx.as_ref().map(|tx| tx.subscribe());
    let log_forward = tokio::spawn(async move {
        let mut rx = match log_rx {
            Some(rx) => rx,
            None => return,
        };
        while let Ok(line) = rx.recv().await {
            let _ = log_app.emit("log-line", &line);
        }
    });

    // Spawn the connection task. On exit, it logs the result.
    let conn_obs = obs.clone();
    let conn_task = tokio::spawn(async move {
        let result = connection::run(&config, &register, &conn_obs, shutdown_rx).await;
        match result {
            Ok(()) => {
                conn_obs.log(LogLine::info("Connection closed"));
            }
            Err(e) => {
                conn_obs.log(LogLine::error(format!("Connection error: {e}")));
            }
        }
    });

    *conn_guard = Some(ConnectionHandle {
        shutdown: Some(shutdown_tx),
        conn_task,
        status_forward,
        log_forward,
    });
    Ok(())
}

#[tauri::command]
async fn stop_connection(state: State<'_, AppState>) -> Result<(), String> {
    let mut conn_guard = state.conn.lock().await;
    if let Some(handle) = conn_guard.take() {
        // Graceful: fire shutdown signal so connection::run closes the socket,
        // cancels any in-flight job (SIGTERM runner → purge workdir), and returns.
        if let Some(shutdown) = handle.shutdown {
            let _ = shutdown.send(());
        }
        // Give the connection task a moment to process the shutdown signal,
        // then abort all tasks as cleanup.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        handle.conn_task.abort();
        handle.status_forward.abort();
        handle.log_forward.abort();
        state.obs.update_status(|s| {
            s.connection = ConnectionState::Disconnected;
            s.current_job = None;
        });
        state
            .obs
            .log(LogLine::info("Connection stopped by operator"));
    }
    Ok(())
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let (obs, _status_rx, _log_rx) = Observability::channels(SupervisorStatus::default());

    // Load saved config and initialize allow flag.
    let saved = load_config();
    obs.set_allow_real_jobs(saved.allow_real_jobs_default);

    let app_state = AppState {
        obs,
        conn: Arc::new(Mutex::new(None)),
    };

    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .manage(app_state)
        .invoke_handler(tauri::generate_handler![
            get_config,
            save_app_config,
            get_token,
            save_token_cmd,
            get_status,
            get_allow_real_jobs,
            set_allow_real_jobs,
            start_connection,
            stop_connection,
        ])
        .setup(|_app| {
            tracing::info!("Decent Render app starting");
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
