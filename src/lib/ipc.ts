import { invoke } from "@tauri-apps/api/core";
import type { AppConfig, Fleet, LaunchRequest, Session, View } from "./types";

export async function getConfig(): Promise<AppConfig> {
  return invoke("get_config");
}

export async function saveConfig(config: AppConfig): Promise<void> {
  return invoke("save_config", { config });
}

export async function getFleet(): Promise<Fleet> {
  return invoke("get_fleet");
}

/** Open a terminal on a run. Rejects with the reason if nothing was launched. */
export async function launch(request: LaunchRequest): Promise<void> {
  return invoke("launch", { request });
}

export async function getSession(): Promise<Session> {
  return invoke("get_session");
}

/** The page is laid out for its view and can be shown. */
export async function windowReady(): Promise<void> {
  return invoke("window_ready");
}

export async function navigate(view: View): Promise<void> {
  return invoke("navigate", { view });
}

export async function goBack(): Promise<void> {
  return invoke("go_back");
}

export async function closeWindow(): Promise<void> {
  return invoke("close_window");
}

export async function isArchLinux(): Promise<boolean> {
  return invoke("is_arch_linux");
}

export async function getPactree(
  packageName: string,
  reverse: boolean,
  hostname?: string,
): Promise<string> {
  return invoke("get_pactree", { package: packageName, reverse, hostname: hostname ?? null });
}

export async function discoverTailscaleTags(): Promise<string[]> {
  return invoke("discover_tailscale_tags");
}

export async function manageAutostart(enable: boolean): Promise<void> {
  return invoke("manage_autostart", { enable });
}

export async function managePasswordlessUpdates(
  enable: boolean,
): Promise<boolean> {
  return invoke("manage_passwordless_updates", { enable });
}

export async function getVersion(): Promise<string> {
  return invoke("get_version");
}

export async function quitApp(): Promise<void> {
  return invoke("quit_app");
}
