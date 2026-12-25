// Dev-only preview harness: renders a dialog with mocked Tauri IPC so the UI
// can be screenshotted in a plain browser (no Tauri runtime). Not shipped.
import { mockIPC } from "@tauri-apps/api/mocks";
import { mount } from "svelte";
import type { AppConfig, Fleet, HostReport, UpdateInfo } from "./lib/types";
import "./app.css";
import UpdatesDialog from "./lib/components/UpdatesDialog.svelte";
import SettingsDialog from "./lib/components/SettingsDialog.svelte";
import AboutDialog from "./lib/components/AboutDialog.svelte";
import DependencyTree from "./lib/components/DependencyTree.svelte";

const upd = (pkg: string, old_version: string, new_version: string, repository: string, extra: Partial<UpdateInfo> = {}): UpdateInfo => ({
  package: pkg, old_version, new_version, repository,
  description: "", url: "", requires_restart: false, blocked: false, ...extra,
});

const mkUpdates = () => [
  upd("linux", "7.0.12.arch1-1", "7.0.13.arch1-1", "core", { description: "The Linux kernel and modules", url: "https://archlinux.org", requires_restart: true }),
  upd("systemd", "260.2-2", "261-1", "core", { description: "system and service manager", requires_restart: true }),
  upd("android-tools", "35.0.2-27", "35.0.2-28", "extra", { description: "Android platform tools" }),
  upd("grpc", "1.81.0-1", "1.81.1-1", "extra"),
  upd("lib32-systemd", "260.2-1", "261-1", "multilib"),
  upd("yt-transcript", "0.3.1-1", "0.4.0-1", "paw", { description: "YouTube transcript fetcher" }),
  upd("kitinerary", "26.04.2-3", "26.04.2-4", "aur", { description: "itinerary extractor", url: "https://aur.archlinux.org" }),
  upd("mystery-tool", "1.0-1", "1.1-1", "", { description: "package with unknown repo" }),
];

const host = (key: string, updates: UpdateInfo[], extra: Partial<HostReport> = {}): HostReport => ({
  key, name: key === "local" ? "Local" : key, updates,
  reboot_needed: false, error: null, aur_error: null, ...extra,
});

const mkFleet = (hosts: HostReport[], extra: Partial<Fleet> = {}): Fleet => ({
  checked: true, hosts, discovery_error: null, scan: null, rechecking: [], ...extra,
});

const config: AppConfig = {
  check_interval_enabled: true, check_interval_minutes: 60, notify: "never", terminal: "kitty",
  noconfirm: true, hold_terminal: true, autostart: true, animations: true, close_after_update: false,
  passwordless_updates: true, restart_delay_seconds: 30,
  tailscale_enabled: true, tailscale_tags: "arch,linux,server", tailscale_timeout: 10,
  tailscale_ssh_user: "skint007",
  scheduled_check_enabled: true, scheduled_check_day: 4, scheduled_check_time: "18:00",
  warn_partial_updates: true,
};

const pactree = "systemd\n├─libcap\n├─libgcrypt\n│ └─libgpg-error\n├─libidn2\n│ ├─libunistring\n│ └─libpsl\n├─lz4\n├─xz\n└─pam";

const blocked = (u: UpdateInfo): UpdateInfo => ({ ...u, blocked: true, requires_restart: false });

// One entry per state of the Updates view worth eyeballing.
const fleets: Record<string, Fleet> = {
  updates: mkFleet([
    host("local", mkUpdates()),
    host("arch-serv", mkUpdates().slice(0, 4)),
    host("arch-serv-gpu", mkUpdates().slice(2, 5)),
    host("uswest-arch-dns3", mkUpdates().slice(3)),
  ]),

  // Opened during a scan, before there are any results.
  checking: mkFleet([], {
    checked: false,
    scan: {
      elapsed_seconds: 3,
      hosts: (
        [
          ["local", "done", 52], ["arch-serv", "done", 2], ["arch-serv-gpu", "error", 0],
          ["arch-serv-nor", "checking", 0], ["arch-serv-services", "checking", 0],
          ["eucentral-arch-general", "queued", 0], ["uswest-arch-dns", "queued", 0],
        ] as const
      ).map(([key, progress, pending]) => ({ key, name: key === "local" ? "Local" : key, progress, pending })),
    },
  }),

  uptodate: mkFleet([host("local", [])]),

  // Nothing found, but not everything could be looked at. Must never read as
  // "up to date".
  failed: mkFleet(
    [
      host("local", [], { error: "checkupdates gave no answer within 90 seconds" }),
      host("arch-serv", [], { error: "SSH connection failed" }),
    ],
    { discovery_error: null },
  ),

  // The AUR-outage banner on an otherwise up-to-date system.
  aurerror: mkFleet([
    host("local", [], {
      aur_error: "AUR request failed: error sending request for url (https://aur.archlinux.org/rpc/v5/info)",
    }),
  ]),

  // The same banner for several hosts. The remote one has no repo updates, so
  // it never reaches the sidebar and this is the only place it shows.
  "aurerror-fleet": mkFleet([
    host("local", mkUpdates().slice(0, 3), { aur_error: "AUR returned HTTP 503 Service Unavailable" }),
    host("arch-serv-remote", [], { aur_error: "pacman could not read the package database" }),
    host("arch-serv-gpu", mkUpdates().slice(0, 2)),
  ]),

  // Hosts with AUR updates and no AUR helper (#29): listed apart, not counted.
  nohelper: mkFleet([
    host("local", mkUpdates().slice(0, 2)),
    host("arch-serv", mkUpdates().slice(4, 7).map((u) => (u.repository === "aur" ? blocked(u) : u))),
    host("eucentral-arch-dns", [blocked(upd("oh-my-posh-bin", "29.19.0-1", "30.0.0-1", "aur", { url: "https://aur.archlinux.org" }))]),
  ]),
};

const params = new URLSearchParams(location.search);
const view = params.get("view") ?? "updates";

mockIPC((cmd: string) => {
  switch (cmd) {
    case "get_config": return config;
    case "get_fleet": return fleets[view] ?? fleets.updates;
    case "launch": throw "No terminal emulator found. Choose one in Settings.";
    case "discover_tailscale_tags":
      return ["admin", "arch", "cloud", "desktop", "dns", "kvm", "laptop", "linux", "mobile", "router", "server", "windows"];
    case "get_version": return "0.10.3";
    case "is_arch_linux": return true;
    case "get_pactree": return pactree;
    default:
      return null; // save_config, close_window, etc.
  }
}, { shouldMockEvents: true });

document.documentElement.setAttribute("data-theme", `skint007-${params.get("theme") ?? "dark"}`);

const sizes: Record<string, [number, number]> = {
  updates: [920, 620], settings: [560, 690], about: [480, 460], deptree: [720, 560],
};
const [w, h] = sizes[view] ?? [920, 620];
const target = document.getElementById("app")!;
target.style.width = `${w}px`;
target.style.height = `${h}px`;
if (view === "deptree") target.style.background = "var(--ys-ground)";

const onclose = () => {};
if (view === "settings") mount(SettingsDialog, { target, props: { onclose } });
else if (view === "about") mount(AboutDialog, { target, props: { onclose } });
else if (view === "deptree") mount(DependencyTree, { target, props: { packageName: "systemd", reverse: false, repository: "core", onclose } });
else mount(UpdatesDialog, { target, props: { onclose } });
