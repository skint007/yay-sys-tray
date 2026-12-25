<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import { listen } from "@tauri-apps/api/event";
  import type { Fleet, LaunchRequest, UpdateInfo } from "../types";
  import { getConfig, getFleet, launch, saveConfig } from "../ipc";
  import { repoColorVar } from "../repo";
  import * as plans from "../updatePlan";
  import { LOCAL, type Step } from "../updatePlan";
  import UpdateCard from "./UpdateCard.svelte";
  import PartialUpdateWarning from "./PartialUpdateWarning.svelte";
  import Reticle from "./Reticle.svelte";
  import DependencyTree from "./DependencyTree.svelte";
  import WindowControls from "./WindowControls.svelte";
  import OverflowMenu from "./OverflowMenu.svelte";

  let {
    onclose,
    onnavigate,
    onquit,
  }: {
    onclose: () => void;
    onnavigate?: (view: "settings" | "about") => void;
    onquit?: () => void;
  } = $props();

  // What the backend knows, and what the user has picked from it. Every rule
  // about the latter lives in updatePlan.ts.
  let fleet = $state.raw<Fleet | null>(null);
  let plan = $state.raw(plans.newPlan());

  let density = $state<"roomy" | "compact">("roomy");
  let search = $state("");
  let primaryMenu = $state(false);
  let showDeps = $state<{ pkg: string; reverse: boolean; repo: string; host: string | null } | null>(null);
  let launchError = $state("");

  let scan = $derived(fleet?.scan ?? null);
  let hosts = $derived(plans.listed(fleet?.hosts ?? []));
  let activeHost = $derived(hosts.find((h) => h.key === plan.activeHost));
  let selected = $derived(plan.selected[plan.activeHost] ?? []);
  let grouped = $derived(plans.group(activeHost, search));
  let primary = $derived(plans.primary(plan, hosts));
  let selectAll = $derived(plans.coverage(grouped.visible, selected));

  let bulkHosts = $derived(plans.bulkHosts(hosts));
  let allHostsChecked = $derived(
    bulkHosts.length > 0 && bulkHosts.every((h) => plan.checkedHosts.includes(h.key)),
  );

  // The header pill counts pending work, so blocked updates are excluded: they
  // are reported separately rather than inflating a number nobody can act on.
  let totalCount = $derived(hosts.reduce((sum, h) => sum + plans.actionable(h).length, 0));
  let multiHost = $derived(hosts.length > 1);
  // The active device stays worth naming even after the sidebar collapses, as
  // long as any remote host is being watched.
  let remoteInPlay = $derived((fleet?.hosts ?? []).some((h) => h.key !== LOCAL));

  // Hosts that couldn't be checked. None of them may pass for up to date.
  let problems = $derived.by(() => {
    const out = (fleet?.hosts ?? [])
      .filter((h) => h.error)
      .map((h) => ({ name: h.name, error: h.error! }));
    if (fleet?.discovery_error) out.push({ name: "Remote hosts", error: fleet.discovery_error });
    return out;
  });

  // Hosts whose AUR half alone failed. Collected fleet-wide rather than per
  // selected host: a host with an AUR error and no repo updates never enters
  // the sidebar, so a per-host banner would never show it. The AUR is queried
  // from this machine, so one outage usually sets the same error on all.
  let aurSummary = $derived.by(() => {
    const failures = (fleet?.hosts ?? []).filter((h) => h.aur_error && !h.error);
    if (failures.length === 0) return null;
    const error = failures[0].aur_error;
    return {
      count: failures.length,
      names: failures.map((h) => h.name).join(", "),
      error,
      shared: failures.every((h) => h.aur_error === error),
    };
  });

  // Hosts with AUR updates they can't apply. Named up front, so the reason is
  // visible before the user clicks Update.
  let helperMissing = $derived(
    hosts
      .map((h) => ({ name: h.name, count: plans.blockedCount(h) }))
      .filter((h) => h.count > 0),
  );
  let blockedTotal = $derived(helperMissing.reduce((sum, h) => sum + h.count, 0));
  let blockedReason = $derived(
    activeHost
      ? `yay is not installed on ${activeHost.name}, so this AUR update cannot be applied from here`
      : "",
  );

  // Checking-view aggregates.
  let scanDone = $derived(
    (scan?.hosts ?? []).filter((h) => h.progress === "done" || h.progress === "error").length,
  );
  let scanPending = $derived((scan?.hosts ?? []).reduce((sum, h) => sum + h.pending, 0));

  // Tick the "Started Ns ago" readout while a scan is running. Counted on from
  // the backend's figure, so a window opened mid-scan shows the real one.
  let scanStartedAt = 0;
  let elapsed = $state(0);
  $effect(() => {
    if (!scan) return;
    scanStartedAt = Date.now() - scan.elapsed_seconds * 1000;
    const tick = () => (elapsed = Math.max(0, Math.round((Date.now() - scanStartedAt) / 1000)));
    tick();
    const id = setInterval(tick, 1000);
    return () => clearInterval(id);
  });
  let startedLabel = $derived(
    elapsed < 60
      ? `Started ${elapsed}s ago`
      : `Started ${Math.floor(elapsed / 60)}m ${elapsed % 60}s ago`,
  );

  // Fetch the fleet again. A scan announces a change per host, so requests that
  // arrive while one is out are folded into a single follow-up.
  let fetching = false;
  let stale = false;
  async function refresh() {
    stale = true;
    if (fetching) return;
    fetching = true;
    try {
      while (stale) {
        stale = false;
        const next = await getFleet();
        if (next.scan) plan = plans.scanStarted(plan);
        plan = plans.reconcile(plan, next.hosts, next.rechecking);
        fleet = next;
      }
    } catch (e) {
      console.error("Failed to load the fleet:", e);
    } finally {
      fetching = false;
    }
  }

  let destroyed = false;
  let unlisten: (() => void) | null = null;
  onDestroy(() => {
    destroyed = true;
    unlisten?.();
  });

  onMount(async () => {
    // Before the results, so the update controls are never live while the
    // partial-update warning is still on its default.
    try {
      const config = await getConfig();
      plan = { ...plan, warnPartial: config.warn_partial_updates };
    } catch (e) {
      console.error("Failed to load config:", e);
    }
    // Listening first, so no change can fall between the two.
    const stop = await listen("fleet-changed", refresh);
    if (destroyed) return stop();
    unlisten = stop;
    await refresh();
  });

  async function run(requests: LaunchRequest[]) {
    launchError = "";
    for (const request of requests) {
      try {
        await launch(request);
      } catch (e) {
        launchError = String(e);
      }
    }
  }

  function take(step: Step) {
    plan = step.plan;
    if (step.launch) run([step.launch]);
  }

  function runPrimary(restart: boolean) {
    primaryMenu = false;
    take(plans.requestPrimary(plan, hosts, restart));
  }

  function confirmPartialUpdate(dontWarnAgain: boolean) {
    // Launched before the preference is saved: that round-trip is long enough
    // for a re-check to change what is on offer.
    take(plans.confirmPending(plan, dontWarnAgain));
    if (dontWarnAgain) stopWarningAboutPartialUpdates();
  }

  async function stopWarningAboutPartialUpdates() {
    // Re-read before writing: the settings view shares this config file, so
    // saving a stale copy would undo whatever was changed there.
    try {
      const config = await getConfig();
      config.warn_partial_updates = false;
      await saveConfig(config);
    } catch (e) {
      console.error("Failed to save partial-update warning preference:", e);
    }
  }

  function handleRemove(pkg: string, flags: string) {
    run([{ host: plan.activeHost, action: { kind: "remove", package: pkg, flags }, restart: false }]);
  }

  function handleShowDeps(update: UpdateInfo, reverse: boolean) {
    showDeps = {
      pkg: update.package,
      reverse,
      repo: update.repository,
      host: plan.activeHost === LOCAL ? null : plan.activeHost,
    };
  }

  function toggleAll(updates: UpdateInfo[]) {
    const on = !plans.coverage(updates, selected).all;
    plan = plans.setPackages(plan, updates.map((u) => u.package), on);
  }
</script>

<div class="dialog">
  <header class="header" data-tauri-drag-region>
    {#if scan}
      <span class="title-spinner"></span>
    {:else}
      <Reticle size={20} />
    {/if}
    <span class="title">Available Updates</span>
    {#if scan}
      <span class="checking-pill">CHECKING…</span>
    {:else}
      <span class="count-pill">{totalCount}</span>
      {#if blockedTotal > 0}
        <span class="blocked-pill" title="Listed below, but no AUR helper on the host to apply them">
          {blockedTotal} BLOCKED
        </span>
      {/if}
      {#if !multiHost && remoteInPlay && activeHost}
        <span class="active-host" class:reboot={plans.needsRestart(activeHost)}>
          <span class="dot"></span>{activeHost.name}
        </span>
      {/if}
    {/if}
    <div class="drag-spacer"></div>
    <div class="chrome-actions">
      <OverflowMenu {onnavigate} {onquit} />
      <WindowControls />
    </div>
  </header>

  {#if scan}
    <div class="progressbar" data-tauri-drag-region><span class="progressbar-seg"></span></div>
  {/if}

  {#if fleet && !scan}
    <div class="search">
      <svg class="search-icon" viewBox="0 0 24 24"><circle cx="11" cy="11" r="7" /><path d="M21 21l-4.3-4.3" /></svg>
      <input type="text" placeholder="Filter packages…" bind:value={search} />
    </div>
  {/if}

  {#if launchError}
    <div class="notice bad" role="alert">
      <span class="notice-dot"></span>
      <span class="notice-text">Nothing was launched. {launchError}</span>
      <button class="notice-close" onclick={() => (launchError = "")} aria-label="Dismiss">×</button>
    </div>
  {/if}

  <!-- Rendered above the results so they show whether or not any updates were
       found: a host nobody could reach must not end on "up to date". -->
  {#if fleet && !scan && problems.length > 0}
    <div class="notice bad" role="status">
      <span class="notice-dot"></span>
      <span class="notice-text">
        {#each problems as problem (problem.name)}
          <span class="notice-line">{problem.name} could not be checked. {problem.error}</span>
        {/each}
      </span>
    </div>
  {/if}

  {#if fleet && !scan && aurSummary}
    <div class="notice" role="status">
      <span class="notice-dot"></span>
      <span class="notice-text">
        {#if aurSummary.count === 1}
          AUR check failed on {aurSummary.names} — AUR updates not shown. {aurSummary.error}
        {:else if aurSummary.shared}
          AUR check failed on {aurSummary.count} hosts ({aurSummary.names}) — AUR updates not
          shown. {aurSummary.error}
        {:else}
          AUR check failed on {aurSummary.count} hosts ({aurSummary.names}) — AUR updates not
          shown. First: {aurSummary.error}
        {/if}
      </span>
    </div>
  {/if}

  <!-- Says it before the user clicks Update, which is the whole point: the
       update itself can only report it afterwards, by which time the terminal
       has closed. -->
  {#if fleet && !scan && helperMissing.length > 0}
    <div class="notice" role="status">
      <span class="notice-dot"></span>
      <span class="notice-text">
        {#if helperMissing.length === 1}
          {helperMissing[0].name} has {helperMissing[0].count} AUR update(s) that can't be applied
          from here — yay is not installed on it, and pacman can't upgrade AUR packages.
        {:else}
          {helperMissing.length} hosts ({helperMissing.map((h) => h.name).join(", ")}) have
          {blockedTotal} AUR update(s) that can't be applied from here — yay is not installed on
          them, and pacman can't upgrade AUR packages.
        {/if}
      </span>
    </div>
  {/if}

  {#if scan}
    <div class="body checking-body">
      {#if scan.hosts.length > 1}
        <aside class="sidebar">
          {#each scan.hosts as h (h.key)}
            <div class="scan-host" class:reboot={h.progress === "error"}>
              {#if h.progress === "checking"}
                <span class="scan-spinner"></span>
              {:else}
                <span
                  class="dot"
                  class:done={h.progress === "done"}
                  class:err={h.progress === "error"}
                ></span>
              {/if}
              <span class="host-name">{h.name}</span>
              <span class="scan-count">
                {#if h.progress === "done"}{h.pending}
                {:else if h.progress === "checking"}···
                {:else if h.progress === "error"}!
                {:else}—{/if}
              </span>
            </div>
          {/each}
        </aside>
      {/if}

      <main class="hero">
        <div class="hero-spin">
          <span class="hero-ring"></span>
          <span class="hero-reticle"><Reticle size={42} /></span>
          <span class="hero-core"></span>
        </div>
        <div class="hero-title">Checking for updates…</div>
        <div class="hero-readout">
          {#if scan.hosts.length === 0}
            LOOKING FOR HOSTS
          {:else}
            {scanDone} OF {scan.hosts.length} HOSTS SCANNED · {scanPending} UPDATES SO FAR
          {/if}
        </div>
      </main>
    </div>

    <footer class="footer checking-footer">
      <span class="started">{startedLabel}</span>
      <button class="btn ghost cancel" onclick={onclose}>Cancel</button>
    </footer>
  {:else if !fleet}
    <div class="centered"><span class="spinner"></span></div>
  {:else if !fleet.checked}
    <div class="centered muted">Not checked yet</div>
  {:else if hosts.length === 0}
    <div class="centered muted">
      {problems.length > 0 || aurSummary ? "No updates found by the checks that worked" : "System is up to date"}
    </div>
  {:else}
    <div class="body">
      {#if multiHost}
        <aside class="sidebar">
          {#if bulkHosts.length > 1}
            <div class="sidebar-head">
              <input
                type="checkbox"
                class="ys-check sm"
                checked={allHostsChecked}
                indeterminate={!allHostsChecked && plan.checkedHosts.length > 0}
                onchange={() => (plan = plans.toggleAllHosts(plan, hosts))}
                aria-label="Select all hosts"
              />
              <span class="sidebar-head-label">All hosts</span>
            </div>
          {/if}
          {#each hosts as h (h.key)}
            {@const blocked = plans.blockedCount(h)}
            <button
              class="host"
              class:active={h.key === plan.activeHost}
              class:reboot={plans.needsRestart(h)}
              onclick={() => (plan = plans.activate(plan, h.key))}
            >
              {#if bulkHosts.includes(h)}
                <input
                  type="checkbox"
                  class="ys-check sm"
                  checked={plan.checkedHosts.includes(h.key)}
                  onclick={(e) => e.stopPropagation()}
                  onchange={() => (plan = plans.toggleHost(plan, h.key))}
                  aria-label={`Select ${h.name}`}
                />
              {:else}
                <span class="host-spacer"></span>
              {/if}
              <span class="dot"></span>
              <span class="host-name">{h.name}</span>
              {#if blocked > 0}
                <span
                  class="host-blocked"
                  title={`${blocked} AUR update(s) need an AUR helper this host doesn't have`}
                >
                  +{blocked}
                </span>
              {/if}
              <span class="host-count">{plans.actionable(h).length}</span>
            </button>
          {/each}
        </aside>
      {/if}

      <main class="list">
        <div class="list-head">
          <label class="select-all">
            <input
              type="checkbox"
              class="ys-check"
              checked={selectAll.all}
              indeterminate={selectAll.some}
              onchange={() => toggleAll(grouped.visible)}
              aria-label="Select all packages"
            />
            <span>SELECT ALL</span>
          </label>
          <span class="sel-label">{selected.length} selected</span>
        </div>
        {#if grouped.restart.length > 0}
          <label class="section restart">
            <input
              type="checkbox"
              class="ys-check sm"
              checked={plans.coverage(grouped.restart, selected).all}
              indeterminate={plans.coverage(grouped.restart, selected).some}
              onchange={() => toggleAll(grouped.restart)}
              aria-label="Select all restart-required packages"
            />
            <span class="sdot"></span>RESTART REQUIRED
          </label>
          {#each grouped.restart as u (u.package)}
            <UpdateCard
              update={u}
              restart
              compact={density === "compact"}
              selected={selected.includes(u.package)}
              onToggle={() => (plan = plans.togglePackage(plan, u.package))}
              onremove={handleRemove}
              onShowDeps={(reverse) => handleShowDeps(u, reverse)}
            />
          {/each}
        {/if}
        {#each grouped.repos as r (r.name)}
          <label class="section repo" style={`--c: ${repoColorVar(r.name, "--ys-pending")}`}>
            <input
              type="checkbox"
              class="ys-check sm"
              checked={plans.coverage(r.updates, selected).all}
              indeterminate={plans.coverage(r.updates, selected).some}
              onchange={() => toggleAll(r.updates)}
              aria-label={`Select all ${r.name} packages`}
            />
            <span class="sdot"></span>{r.name.toUpperCase()}
            <span class="scount">{r.updates.length}</span>
          </label>
          {#each r.updates as u (u.package)}
            <UpdateCard
              update={u}
              compact={density === "compact"}
              selected={selected.includes(u.package)}
              onToggle={() => (plan = plans.togglePackage(plan, u.package))}
              onremove={handleRemove}
              onShowDeps={(reverse) => handleShowDeps(u, reverse)}
            />
          {/each}
        {/each}
        {#if grouped.blocked.length > 0}
          <div class="section blocked-section">
            <span class="sdot"></span>NOT APPLICABLE — NO AUR HELPER
            <span class="scount">{grouped.blocked.length}</span>
          </div>
          {#each grouped.blocked as u (u.package)}
            <UpdateCard
              update={u}
              blocked
              {blockedReason}
              compact={density === "compact"}
              onremove={handleRemove}
              onShowDeps={(reverse) => handleShowDeps(u, reverse)}
            />
          {/each}
        {/if}
      </main>
    </div>

    <footer class="footer">
      <div class="foot-left">
        <div class="seg">
          <button class:active={density === "roomy"} onclick={() => (density = "roomy")}>Roomy</button>
          <button class:active={density === "compact"} onclick={() => (density = "compact")}>Compact</button>
        </div>
      </div>
      <div class="foot-right">
        {#if plan.checkedHosts.length > 0}
          <button class="btn cyan" onclick={() => run(plans.bulkLaunches(plan))}>Update All Remote ({plan.checkedHosts.length})</button>
        {/if}
        <div class="split" class:split-caret={primary.restart}>
          <button
            class="btn primary main"
            disabled={primary.disabled}
            title={primary.disabled ? "Nothing here can be applied from this machine" : undefined}
            onclick={() => runPrimary(true)}
          >{primary.label}</button>
          {#if primary.restart}
            <button class="btn primary caret" onclick={() => (primaryMenu = !primaryMenu)} aria-label="More update options">
              <svg viewBox="0 0 24 24"><path d="M6 9l6 6 6-6" /></svg>
            </button>
            {#if primaryMenu}
              <div class="primary-menu">
                <button onclick={() => runPrimary(false)}>Update only (no restart)</button>
              </div>
            {/if}
          {/if}
        </div>
      </div>
    </footer>
  {/if}
</div>

{#if plan.pending}
  <PartialUpdateWarning
    selected={plan.pending.packages.length}
    total={plan.pending.total}
    host={plan.pending.hostName}
    onconfirm={confirmPartialUpdate}
    oncancel={() => (plan = plans.cancelPending(plan))}
  />
{/if}

{#if showDeps}
  <DependencyTree packageName={showDeps.pkg} reverse={showDeps.reverse} repository={showDeps.repo} hostname={showDeps.host} onclose={() => (showDeps = null)} />
{/if}

<svelte:window
  onkeydown={(e) => {
    if (e.key !== "Escape") return;
    // Dismiss whichever overlay is open first, rather than hiding the whole
    // window out from under it.
    if (plan.pending) plan = plans.cancelPending(plan);
    else if (showDeps) showDeps = null;
    else onclose();
  }}
/>

<style>
  .dialog {
    display: flex;
    flex-direction: column;
    height: 100%;
    background: var(--ys-ground);
    color: var(--ys-text);
    overflow: hidden;
  }

  .header {
    display: flex;
    align-items: center;
    gap: 10px;
    height: 50px;
    padding: 0 18px;
    background: var(--ys-titlebar);
    border-bottom: 1px solid var(--ys-line-softer);
  }
  .title { font-family: var(--font-display); font-weight: 600; font-size: 15px; }
  .drag-spacer { flex: 1; align-self: stretch; }
  /* Let clicks on the reticle/title/pill fall through to the header so the
     whole bar drags; keep the right-side chrome actions clickable. */
  .header > * { pointer-events: none; }
  .header > .chrome-actions { pointer-events: auto; }
  .chrome-actions { display: flex; align-items: center; gap: 12px; }
  .count-pill {
    font-family: var(--font-mono);
    font-weight: 600;
    font-size: 11px;
    color: var(--ys-violet-text);
    background: color-mix(in srgb, var(--ys-violet-600) 16%, transparent);
    border: 1px solid color-mix(in srgb, var(--ys-violet-600) 35%, transparent);
    border-radius: 9px;
    padding: 1px 9px;
  }
  /* Sits next to the count pill so the header never implies the listed rows and
     the pending-work number are the same set. */
  .blocked-pill {
    font-family: var(--font-mono);
    font-weight: 600;
    font-size: 10px;
    letter-spacing: 0.5px;
    color: var(--ys-text-muted);
    background: color-mix(in srgb, var(--ys-pending) 14%, transparent);
    border: 1px solid color-mix(in srgb, var(--ys-pending) 40%, transparent);
    border-radius: 9px;
    padding: 1px 8px;
  }

  /* Names the active device in the header once the sidebar collapses to a
     single host — otherwise the last remote device is left unlabeled (#12). */
  .active-host {
    display: inline-flex; align-items: center; gap: 6px;
    font-family: var(--font-body); font-weight: 600; font-size: 12px;
    color: var(--ys-text-muted);
    max-width: 200px; overflow: hidden; white-space: nowrap; text-overflow: ellipsis;
  }
  .active-host .dot { width: 7px; height: 7px; border-radius: 50%; flex: none; background: var(--ys-pending); }
  .active-host.reboot { color: var(--ys-danger); }
  .active-host.reboot .dot { background: var(--ys-danger); }

  .notice {
    display: flex; align-items: center; gap: 8px;
    margin: 0 18px 8px; padding: 8px 12px;
    border: 1px solid color-mix(in srgb, var(--ys-pending) 45%, transparent);
    background: color-mix(in srgb, var(--ys-pending) 12%, transparent);
    border-radius: 11px;
  }
  .notice-dot {
    flex: none; width: 6px; height: 6px; border-radius: 50%;
    background: var(--ys-pending);
  }
  .notice.bad {
    border-color: color-mix(in srgb, var(--ys-danger) 50%, transparent);
    background: color-mix(in srgb, var(--ys-danger) 12%, transparent);
  }
  .notice.bad .notice-dot { background: var(--ys-danger); }
  .notice-line { display: block; overflow-wrap: anywhere; }
  .notice-close {
    margin-left: auto; padding: 0 4px; border: none; background: none;
    color: var(--ys-text-muted); font-size: 16px; line-height: 1; cursor: pointer;
  }
  /* The dot and border carry the warning color; the text itself stays on the
     normal text color, which is the only way it clears AA contrast against the
     tinted background at this size in the light theme. */
  .notice-text {
    font-family: var(--font-mono); font-size: 11px; line-height: 1.45;
    color: var(--ys-text);
  }

  .search { position: relative; padding: 12px 18px 8px; }
  .search-icon {
    position: absolute; left: 30px; top: 50%; transform: translateY(-30%);
    width: 16px; height: 16px; fill: none; stroke: var(--ys-text-dim);
    stroke-width: 1.7; stroke-linecap: round; pointer-events: none;
  }
  .search input {
    width: 100%;
    background: var(--ys-surface-input);
    border: 1px solid var(--ys-line);
    border-radius: 11px;
    padding: 9px 12px 9px 34px;
    color: var(--ys-text);
    font-family: var(--font-body);
    font-size: 13px;
    outline: none;
  }
  .search input::placeholder { color: var(--ys-text-dim); }
  .search input:focus { border-color: var(--ys-violet-600); }

  .body { display: flex; gap: 14px; padding: 0 18px; flex: 1; min-height: 0; }

  .sidebar { width: 240px; flex: none; overflow-y: auto; display: flex; flex-direction: column; gap: 8px; padding: 2px; }
  .sidebar-head { display: flex; align-items: center; gap: 9px; padding: 2px 12px 4px; }
  .sidebar-head-label {
    font-family: var(--font-mono); font-weight: 600; font-size: 11px;
    letter-spacing: 1.5px; text-transform: uppercase; color: var(--ys-text-dim);
  }
  .host {
    display: flex; align-items: center; gap: 9px;
    padding: 10px 11px; border-radius: 10px;
    background: var(--ys-surface-row);
    border: 1px solid var(--ys-line-soft);
    cursor: pointer; text-align: left; width: 100%;
    transition: border-color 0.13s ease, background 0.13s ease;
  }
  .host:hover { border-color: var(--ys-line); }
  .host.active { background: color-mix(in srgb, var(--ys-violet-600) 14%, transparent); border-color: color-mix(in srgb, var(--ys-violet-600) 55%, transparent); }
  .host.reboot { border-color: color-mix(in srgb, var(--ys-danger) 45%, transparent); }
  .host.active.reboot { border-color: color-mix(in srgb, var(--ys-violet-600) 60%, transparent); background: color-mix(in srgb, var(--ys-violet-600) 16%, transparent); }
  .host-spacer { width: 16px; height: 16px; flex: none; }
  .dot { width: 8px; height: 8px; border-radius: 50%; flex: none; background: var(--ys-pending); }
  .host.reboot .dot { background: var(--ys-danger); }
  .host-name { font-family: var(--font-body); font-weight: 600; font-size: 13px; flex: 1; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .host.reboot .host-name { color: var(--ys-danger); }
  .host-count {
    font-family: var(--font-mono); font-weight: 600; font-size: 11px;
    color: var(--ys-text-dim); background: var(--ys-surface);
    border-radius: 8px; padding: 0 7px; min-width: 22px; text-align: center;
  }
  .host-blocked {
    font-family: var(--font-mono); font-weight: 600; font-size: 10px;
    color: var(--ys-text-muted);
    background: color-mix(in srgb, var(--ys-pending) 14%, transparent);
    border: 1px solid color-mix(in srgb, var(--ys-pending) 40%, transparent);
    border-radius: 7px; padding: 0 5px; flex: none;
  }
  .host.active .host-count { color: var(--ys-violet-text); background: color-mix(in srgb, var(--ys-violet-600) 22%, transparent); }
  .host.reboot .host-count { color: var(--ys-danger); background: color-mix(in srgb, var(--ys-danger) 18%, transparent); }

  .list { flex: 1; min-width: 0; overflow-y: auto; display: flex; flex-direction: column; gap: 9px; padding: 0 2px 8px; }
  /* Pinned to the top of the scroller so select-all stays reachable no matter
     how far down the list you are. The negative margins let its background
     cover the list's side padding, which rows would otherwise scroll through. */
  .list-head {
    position: sticky; top: 0; z-index: 2;
    display: flex; align-items: center; justify-content: space-between; gap: 12px;
    margin: 0 -2px; padding: 4px 2px 6px;
    background: var(--ys-ground);
  }
  .select-all {
    display: flex; align-items: center; gap: 9px; cursor: pointer;
    font-family: var(--font-mono); font-weight: 600; font-size: 11px;
    letter-spacing: 1.5px; color: var(--ys-text-dim);
  }
  .select-all:hover { color: var(--ys-text-muted); }
  .sel-label { font-family: var(--font-mono); font-weight: 600; font-size: 12px; color: var(--ys-text-muted); }
  .section {
    display: flex; align-items: center; gap: 8px;
    font-family: var(--font-mono); font-weight: 600; font-size: 11px;
    letter-spacing: 2px; color: var(--ys-text-dim);
    margin-top: 6px; padding-left: 2px;
    cursor: pointer;
  }
  .section:first-of-type { margin-top: 0; }
  .sdot { width: 6px; height: 6px; border-radius: 50%; }
  .section.restart { color: var(--ys-danger); }
  .section.restart .sdot { background: var(--ys-danger); }
  .section.blocked-section { color: var(--ys-text-muted); }
  .section.blocked-section .sdot { background: var(--ys-pending); }
  .section.repo .sdot { background: var(--c, var(--ys-pending)); }
  .scount {
    font-family: var(--font-mono); font-weight: 600; font-size: 10px;
    color: var(--ys-text-dim); background: var(--ys-surface);
    border-radius: 7px; padding: 0 6px;
  }

  .footer {
    display: flex; align-items: center; justify-content: space-between;
    gap: 12px; padding: 10px 18px;
    background: var(--ys-titlebar); border-top: 1px solid var(--ys-line-softer);
  }
  .foot-left { display: flex; align-items: center; gap: 12px; }
  .foot-right { display: flex; align-items: center; gap: 10px; }

  .seg { display: flex; background: var(--ys-surface); border: 1px solid var(--ys-line); border-radius: 999px; padding: 3px; gap: 2px; }
  .seg button { font-family: var(--font-body); font-weight: 600; font-size: 12px; color: var(--ys-text-dim); padding: 5px 14px; border-radius: 999px; cursor: pointer; }
  .seg button.active { background: var(--ys-violet-600); color: #fff; }

  .btn { font-family: var(--font-display); font-weight: 600; font-size: 13px; border-radius: 19px; padding: 9px 18px; cursor: pointer; white-space: nowrap; }
  .btn.ghost { background: var(--ys-surface); color: var(--ys-text-muted); border: 1px solid var(--ys-line); }
  .btn.ghost:hover { border-color: var(--ys-violet-500); color: var(--ys-text); }
  .btn.cyan { background: color-mix(in srgb, var(--ys-cyan) 14%, transparent); color: var(--ys-cyan-text); border: 1px solid color-mix(in srgb, var(--ys-cyan) 45%, transparent); }
  .btn.cyan:hover { background: color-mix(in srgb, var(--ys-cyan) 22%, transparent); }
  .btn.primary { background: linear-gradient(var(--ys-violet-500), var(--ys-violet-600)); color: #fff; border: none; }
  .btn.primary:hover { background: linear-gradient(var(--ys-violet-400), var(--ys-violet-500)); }
  .btn:disabled { opacity: 0.45; cursor: not-allowed; }
  .btn.primary:disabled:hover { background: linear-gradient(var(--ys-violet-500), var(--ys-violet-600)); }

  .split { position: relative; display: flex; box-shadow: var(--ys-glow); border-radius: 19px; }
  /* Only flatten the main button's right corners when the caret segment is shown. */
  .split-caret .main { border-top-right-radius: 0; border-bottom-right-radius: 0; }
  .split .caret { border-top-left-radius: 0; border-bottom-left-radius: 0; padding: 9px 8px; background: var(--ys-violet-700); display: flex; align-items: center; }
  .split .caret svg { width: 14px; height: 14px; fill: none; stroke: #fff; stroke-width: 2.2; stroke-linecap: round; stroke-linejoin: round; }
  .primary-menu {
    position: absolute; right: 0; bottom: calc(100% + 6px); z-index: 20;
    background: var(--ys-surface); border: 1px solid var(--ys-line); border-radius: 10px; padding: 5px; min-width: 200px;
  }
  .primary-menu button { width: 100%; text-align: left; font-family: var(--font-body); font-size: 13px; color: var(--ys-text); padding: 7px 10px; border-radius: 6px; cursor: pointer; }
  .primary-menu button:hover { background: color-mix(in srgb, var(--ys-violet-600) 20%, transparent); }

  .centered { flex: 1; display: flex; align-items: center; justify-content: center; }
  .muted { color: var(--ys-text-dim); font-family: var(--font-body); }
  .spinner { width: 28px; height: 28px; border-radius: 50%; border: 3px solid var(--ys-line); border-top-color: var(--ys-violet-500); animation: spin 0.8s linear infinite; }
  @keyframes spin { to { transform: rotate(360deg); } }

  /* ── Checking state (surface #6) ───────────────────────────── */
  .title-spinner {
    width: 18px; height: 18px; flex: none; border-radius: 50%;
    border: 2px solid color-mix(in srgb, var(--ys-cyan) 28%, transparent);
    border-top-color: var(--ys-cyan); animation: spin 0.85s linear infinite;
  }
  .checking-pill {
    font-family: var(--font-mono); font-weight: 600; font-size: 11px; letter-spacing: 1px;
    color: var(--ys-cyan-text);
    background: color-mix(in srgb, var(--ys-cyan) 14%, transparent);
    border: 1px solid color-mix(in srgb, var(--ys-cyan) 40%, transparent);
    border-radius: 9px; padding: 1px 9px;
  }
  .progressbar {
    height: 2px; position: relative; overflow: hidden;
    background: var(--ys-titlebar); border-bottom: 1px solid var(--ys-line-softer);
  }
  .progressbar-seg {
    position: absolute; top: 0; height: 100%; width: 34%; border-radius: 999px;
    background: linear-gradient(90deg, transparent, var(--ys-cyan), transparent);
    animation: indeterminate 1.3s ease-in-out infinite;
  }
  @keyframes indeterminate { 0% { left: -38%; } 100% { left: 104%; } }

  .checking-body { padding-top: 16px; }
  .scan-host {
    display: flex; align-items: center; gap: 9px; padding: 10px 11px; border-radius: 10px;
    background: var(--ys-surface-row); border: 1px solid var(--ys-line-soft);
  }
  .scan-host.reboot { border-color: color-mix(in srgb, var(--ys-danger) 40%, transparent); }
  .scan-host .dot { background: var(--ys-text-dim); opacity: 0.45; }
  .scan-host .dot.done { background: var(--ys-good); opacity: 1; }
  .scan-host .dot.err { background: var(--ys-danger); opacity: 1; }
  .scan-host .host-name { color: var(--ys-text-muted); }
  .scan-spinner {
    width: 12px; height: 12px; flex: none; border-radius: 50%;
    border: 2px solid color-mix(in srgb, var(--ys-cyan) 25%, transparent);
    border-top-color: var(--ys-cyan); animation: spin 0.8s linear infinite;
  }
  .scan-count {
    font-family: var(--font-mono); font-weight: 600; font-size: 11px;
    color: var(--ys-text-dim); min-width: 22px; text-align: right;
  }

  .hero {
    flex: 1; min-width: 0; display: flex; flex-direction: column;
    align-items: center; justify-content: center; gap: 16px; text-align: center; padding-bottom: 16px;
  }
  .hero-spin { position: relative; width: 84px; height: 84px; display: flex; align-items: center; justify-content: center; }
  .hero-spin::before {
    content: ""; position: absolute; inset: -36px; border-radius: 50%;
    background: radial-gradient(circle, var(--ys-bloom), transparent 68%);
  }
  .hero-ring {
    position: absolute; inset: 0; border-radius: 50%;
    border: 3px solid color-mix(in srgb, var(--ys-violet-500) 20%, transparent);
    border-top-color: var(--ys-violet-500); animation: spin 0.9s linear infinite;
  }
  .hero-reticle { position: relative; opacity: 0.32; }
  .hero-core {
    position: absolute; width: 9px; height: 9px; border-radius: 50%;
    background: var(--ys-violet-500); box-shadow: 0 0 12px -1px var(--ys-violet-500);
    animation: corepulse 1.5s ease-in-out infinite;
  }
  @keyframes corepulse {
    0%, 100% { transform: scale(0.7); opacity: 0.55; }
    50% { transform: scale(1.15); opacity: 1; }
  }
  .hero-title { font-family: var(--font-display); font-weight: 600; font-size: 18px; color: var(--ys-text); }
  .hero-readout {
    font-family: var(--font-mono); font-weight: 600; font-size: 11px;
    letter-spacing: 1px; color: var(--ys-text-dim);
  }

  .checking-footer { justify-content: space-between; }
  .started { font-family: var(--font-mono); font-weight: 600; font-size: 12px; color: var(--ys-text-dim); }
  .btn.ghost.cancel:hover { border-color: var(--ys-danger); color: var(--ys-danger); }

  :global(.ys-check) {
    appearance: none; -webkit-appearance: none;
    width: 18px; height: 18px; flex: none;
    border-radius: 5px; border: 1.5px solid var(--ys-checkbox-border);
    background: var(--ys-surface-input); cursor: pointer; position: relative;
    transition: background 0.12s ease, border-color 0.12s ease;
  }
  :global(.ys-check.sm) { width: 16px; height: 16px; }
  :global(.ys-check:hover) { border-color: var(--ys-violet-500); }
  :global(.ys-check:checked),
  :global(.ys-check:indeterminate) { background: var(--ys-violet-600); border-color: var(--ys-violet-600); }
  :global(.ys-check:checked::after) {
    content: ""; position: absolute; left: 5px; top: 1.5px;
    width: 5px; height: 9px; border: solid #fff; border-width: 0 2px 2px 0; transform: rotate(45deg);
  }
  :global(.ys-check.sm:checked::after) { left: 4.5px; top: 1px; width: 4.5px; height: 8px; }
  /* Partial selection — a horizontal bar instead of the tick. */
  :global(.ys-check:indeterminate::after) {
    content: ""; position: absolute; left: 4px; top: 7px;
    width: 8px; height: 0; border-top: 2px solid #fff; border-radius: 1px;
  }
  :global(.ys-check.sm:indeterminate::after) { left: 3.5px; top: 6px; width: 7px; }
</style>
