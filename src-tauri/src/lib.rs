mod aur;
mod checker;
mod commands;
mod config;
mod emulator;
mod fleet;
mod icons;
mod launch;
#[cfg(target_os = "linux")]
mod linux_renderer;
mod remote_job;
mod scan;
mod ssh;
mod system;
mod tailscale;
mod tray;
mod window;

use config::AppConfig;
use tokio::sync::RwLock;

pub struct AppState {
    pub config: RwLock<AppConfig>,
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if let Some(status) = remote_job::run_watcher_from_args() {
        std::process::exit(status);
    }

    #[cfg(target_os = "linux")]
    let dmabuf_workaround_enabled = linux_renderer::configure();
    #[cfg(not(target_os = "linux"))]
    let dmabuf_workaround_enabled = false;

    let config = AppConfig::load();

    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_shell::init())
        .manage(AppState {
            config: RwLock::new(config),
        })
        .manage(scan::Scanner::default())
        .manage(tray::TrayState::default())
        .manage(window::WindowSession::default())
        .setup(move |app| {
            tray::setup(app)?;

            app.handle().plugin(
                tauri_plugin_log::Builder::default()
                    .level(log::LevelFilter::Info)
                    .build(),
            )?;

            if dmabuf_workaround_enabled {
                log::info!(
                    "Disabled the WebKitGTK DMABUF renderer for NVIDIA Wayland compatibility"
                );
            }

            // Start periodic update checks
            scan::start_periodic(app.handle().clone());

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_config,
            commands::save_config,
            commands::start_check,
            commands::get_fleet,
            commands::launch,
            commands::is_arch_linux,
            commands::get_pactree,
            commands::discover_tailscale_tags,
            commands::manage_autostart,
            commands::manage_passwordless_updates,
            commands::get_version,
            commands::quit_app,
            commands::get_session,
            commands::window_ready,
            commands::navigate,
            commands::go_back,
            commands::close_window,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
