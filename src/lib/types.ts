// Shapes sent by the Rust side: checker.rs, fleet.rs, launch.rs, window.rs and
// config.rs.

export interface UpdateInfo {
  package: string;
  old_version: string;
  new_version: string;
  description: string;
  repository: string;
  url: string;
  /** Applying this update calls for a reboot of its host. */
  requires_restart: boolean;
  /** Pending, but nothing here can apply it: an AUR package on a remote host
   * without an AUR helper. Listed, never counted as work. */
  blocked: boolean;
}

/** What the last check learned about one host, this machine included. */
export interface HostReport {
  /** "local" or the tailnet hostname. */
  key: string;
  name: string;
  updates: UpdateInfo[];
  reboot_needed: boolean;
  /** Why the host could not be checked at all. */
  error: string | null;
  /** Why the AUR half failed. Repo updates are still listed alongside. */
  aur_error: string | null;
}

export type Progress = "queued" | "checking" | "done" | "error";

export interface Scan {
  elapsed_seconds: number;
  hosts: { key: string; name: string; progress: Progress; pending: number }[];
}

export interface Fleet {
  /** Whether any check has finished yet. Until then no hosts means nothing. */
  checked: boolean;
  hosts: HostReport[];
  /** Why the tailnet couldn't say which remote hosts there are. */
  discovery_error: string | null;
  scan: Scan | null;
  /** Hosts being checked again after a run on them ended. */
  rechecking: string[];
}

export type Action =
  | { kind: "update_all" }
  | { kind: "update"; packages: string[] }
  | { kind: "remove"; package: string; flags: string };

export interface LaunchRequest {
  host: string;
  action: Action;
  /** Reboot afterwards, if anything applied calls for it. */
  restart: boolean;
}

export type View = "updates" | "settings" | "about";

export interface Session {
  /** null while the window is closed. */
  view: View | null;
  center: boolean;
}

export interface AppConfig {
  check_interval_enabled: boolean;
  check_interval_minutes: number;
  notify: "always" | "new_only" | "never";
  terminal: string;
  noconfirm: boolean;
  hold_terminal: boolean;
  autostart: boolean;
  close_after_update: boolean;
  animations: boolean;
  passwordless_updates: boolean;
  restart_delay_seconds: number;
  tailscale_enabled: boolean;
  tailscale_tags: string;
  tailscale_timeout: number;
  tailscale_ssh_user: string;
  scheduled_check_enabled: boolean;
  scheduled_check_day: number;
  scheduled_check_time: string;
  warn_partial_updates: boolean;
}
