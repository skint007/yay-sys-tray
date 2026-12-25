//! What the window can ask for. Each command hands over to the module that owns
//! the matter; nothing is decided here.

use crate::config::AppConfig;
use crate::launch::{self, Request};
use crate::scan::{self, Scanner};
use crate::ssh::SshTarget;
use crate::window::{self, SessionView, View};
use crate::{system, tailscale, AppState};
use tauri::{AppHandle, State};

#[tauri::command]
pub async fn get_config(state: State<'_, AppState>) -> Result<AppConfig, String> {
    Ok(state.config.read().await.clone())
}

#[tauri::command]
pub async fn save_config(
    state: State<'_, AppState>,
    scanner: State<'_, Scanner>,
    config: AppConfig,
) -> Result<(), String> {
    config.save()?;
    let mut current = state.config.write().await;
    // The stored results describe the fleet as it was configured when it was
    // scanned. Retired while the config write lock is held, so a scan starting
    // under the read lock always belongs to the settings it scans with.
    if config.tailscale_enabled != current.tailscale_enabled
        || config.tailscale_tags != current.tailscale_tags
        || config.tailscale_ssh_user != current.tailscale_ssh_user
    {
        scanner.fleet().remote_config_changed();
    }
    *current = config;
    Ok(())
}

#[tauri::command]
pub async fn start_check(app: AppHandle) -> Result<(), String> {
    scan::run_full(app).await;
    Ok(())
}

#[tauri::command]
pub fn get_fleet(scanner: State<'_, Scanner>) -> Result<serde_json::Value, String> {
    serde_json::to_value(scanner.fleet().snapshot(chrono::Local::now())).map_err(|e| e.to_string())
}

/// Launch a run from the window.
#[tauri::command]
pub async fn launch(app: AppHandle, request: Request) -> Result<(), String> {
    let is_update = request.action.is_update();
    launch::launch(app.clone(), request).await?;
    if is_update {
        window::update_launched(&app);
    }
    Ok(())
}

#[tauri::command]
pub fn is_arch_linux() -> bool {
    system::is_arch_linux()
}

#[tauri::command]
pub async fn get_pactree(
    state: State<'_, AppState>,
    package: String,
    reverse: bool,
    hostname: Option<String>,
) -> Result<String, String> {
    let host = match hostname.filter(|h| !h.is_empty()) {
        Some(hostname) => {
            let config = state.config.read().await;
            Some(SshTarget::new(&hostname, &config.tailscale_ssh_user, config.tailscale_timeout))
        }
        None => None,
    };
    system::get_pactree(&package, reverse, host.as_ref()).await
}

#[tauri::command]
pub async fn manage_autostart(enable: bool) -> Result<(), String> {
    system::manage_autostart(enable).await
}

#[tauri::command]
pub async fn manage_passwordless_updates(enable: bool) -> Result<bool, String> {
    system::manage_passwordless_updates(enable).await
}

#[tauri::command]
pub async fn discover_tailscale_tags() -> Vec<String> {
    tailscale::discover_all_tags().await
}

#[tauri::command]
pub fn get_version() -> String {
    option_env!("YST_VERSION")
        .unwrap_or(env!("CARGO_PKG_VERSION"))
        .to_string()
}

#[tauri::command]
pub fn quit_app(app: AppHandle) {
    app.exit(0);
}

#[tauri::command]
pub fn get_session(app: AppHandle) -> SessionView {
    window::current(&app)
}

#[tauri::command]
pub fn window_ready(app: AppHandle) {
    window::ready(&app);
}

#[tauri::command]
pub fn navigate(app: AppHandle, view: View) {
    window::navigate(&app, view);
}

#[tauri::command]
pub fn go_back(app: AppHandle) {
    window::back(&app);
}

#[tauri::command]
pub fn close_window(app: AppHandle) {
    window::close(&app);
}
