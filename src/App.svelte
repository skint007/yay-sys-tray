<script lang="ts">
  import "./app.css";
  import { listen } from "@tauri-apps/api/event";
  import {
    currentMonitor,
    getCurrentWindow,
    LogicalSize,
    PhysicalPosition,
    primaryMonitor,
  } from "@tauri-apps/api/window";
  import { onMount } from "svelte";
  import { getSession, goBack, navigate, quitApp, windowReady } from "./lib/ipc";
  import type { View } from "./lib/types";
  import SettingsDialog from "./lib/components/SettingsDialog.svelte";
  import UpdatesDialog from "./lib/components/UpdatesDialog.svelte";
  import AboutDialog from "./lib/components/AboutDialog.svelte";
  import ResizeHandles from "./lib/components/ResizeHandles.svelte";

  // The view on screen. Decided by the backend's window session, because this
  // page may be thrown away whenever the window is hidden: anything kept only
  // here is forgotten. null means closed, which unmounts the view, so the next
  // open starts clean.
  let currentView = $state<View | null>(null);

  // SKINT007 follows the OS color scheme (dark by default, lit by intent).
  function applyTheme() {
    const dark = window.matchMedia("(prefers-color-scheme: dark)").matches;
    document.documentElement.setAttribute("data-theme", dark ? "skint007-dark" : "skint007-light");
  }

  // Per-view window size, seeded with defaults but remembered across switches
  // (so resizing the Updates window and coming back keeps your size) and
  // persisted to localStorage so it survives an app restart too.
  const SIZE_KEY = "ys-view-sizes";
  const defaultSizes: Record<string, [number, number]> = {
    updates: [900, 620],
    settings: [560, 700],
    about: [480, 470],
  };

  function loadSizes(): Record<string, [number, number]> {
    const result = { ...defaultSizes };
    try {
      const saved = JSON.parse(localStorage.getItem(SIZE_KEY) ?? "{}");
      for (const view of Object.keys(defaultSizes)) {
        const v = saved[view];
        if (Array.isArray(v) && v.length === 2 && v.every((n) => typeof n === "number" && n > 0)) {
          result[view] = [v[0], v[1]];
        }
      }
    } catch {}
    return result;
  }

  const sizes: Record<string, [number, number]> = loadSizes();
  let suppressSave = false;

  // Worked out from the size just asked for rather than left to win.center(): a
  // window that was never shown has no size yet, so that would put its corner,
  // not its middle, in the center.
  async function centerWindow(width: number, height: number) {
    const monitor = (await currentMonitor()) ?? (await primaryMonitor());
    if (!monitor) return;
    const { position, size, scaleFactor } = monitor;
    await getCurrentWindow().setPosition(
      new PhysicalPosition(
        Math.round(position.x + Math.max(0, size.width - width * scaleFactor) / 2),
        Math.round(position.y + Math.max(0, size.height - height * scaleFactor) / 2),
      ),
    );
  }

  async function applyViewSize(view: View, center: boolean) {
    const [w, h] = sizes[view];
    const win = getCurrentWindow();
    suppressSave = true;
    await win.setSize(new LogicalSize(w, h));
    if (center) await centerWindow(w, h); // only the first time; afterwards keep position
    setTimeout(() => (suppressSave = false), 200);
  }

  async function followSession() {
    const { view, center } = await getSession();
    if (view && view !== currentView) await applyViewSize(view, center).catch(() => {});
    currentView = view;
  }

  onMount(async () => {
    applyTheme();
    window.matchMedia("(prefers-color-scheme: dark)").addEventListener("change", applyTheme);

    const win = getCurrentWindow();
    // Remember manual resizes per view (ignore the resizes we trigger ourselves).
    // Read the scale factor fresh each time: it changes when the window moves
    // between monitors of different DPI, and a stale factor would persist a
    // wrong (e.g. doubled) logical size.
    win.onResized(async ({ payload }) => {
      if (suppressSave || !currentView) return;
      const view = currentView;
      let sf = 1;
      try { sf = await win.scaleFactor(); } catch {}
      sizes[view] = [Math.round(payload.width / sf), Math.round(payload.height / sf)];
      try {
        localStorage.setItem(SIZE_KEY, JSON.stringify(sizes));
      } catch {}
    });

    await listen("session-changed", () => followSession().catch(console.error));
    // Whatever happens, let the window be shown: a page that failed to lay
    // itself out is still better than a click that does nothing.
    await followSession().catch(console.error);
    await windowReady();
  });
</script>

{#if currentView === "settings"}
  <SettingsDialog onclose={goBack} />
{:else if currentView === "updates"}
  <UpdatesDialog
    onclose={goBack}
    onnavigate={navigate}
    onquit={quitApp}
  />
{:else if currentView === "about"}
  <AboutDialog onclose={goBack} />
{:else}
  <!-- Hidden state: tray-only mode -->
{/if}

{#if currentView}
  <ResizeHandles />
{/if}
