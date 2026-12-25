// The update plan: what the user has picked across the fleet, and what running
// it would do. Plain data in, plain data out, so every rule about selections,
// the partial-update warning and restarts can be tested without a window.
//
// A plan never holds results. They are passed in with each call, and
// `reconcile` brings the plan in line whenever they change.

import type { HostReport, LaunchRequest, UpdateInfo } from "./types.ts";
import { repoRank, UNKNOWN_REPO } from "./repo.ts";

export const LOCAL = "local";

/** An update held back by the partial-update warning. A snapshot: a re-check can
 * land while the warning waits and move the active host or its selection. */
export interface PendingUpdate {
  host: string;
  hostName: string;
  packages: string[];
  /** How many updates the host offered when the warning opened. */
  total: number;
  restart: boolean;
}

export interface Plan {
  activeHost: string;
  /** Remote hosts ticked for the bulk update. */
  checkedHosts: string[];
  selected: Record<string, string[]>;
  pending: PendingUpdate | null;
  warnPartial: boolean;
}

export interface Step {
  plan: Plan;
  /** What to launch now, if anything. */
  launch: LaunchRequest | null;
}

export function newPlan(): Plan {
  return { activeHost: "", checkedHosts: [], selected: {}, pending: null, warnPartial: true };
}

/** Updates on a host that can actually be applied from here. */
export function actionable(host: HostReport): UpdateInfo[] {
  return host.updates.filter((u) => !u.blocked);
}

export function blockedCount(host: HostReport): number {
  return host.updates.length - actionable(host).length;
}

export function needsRestart(host: HostReport): boolean {
  return host.updates.some((u) => u.requires_restart);
}

/** Hosts with something to list. */
export function listed(hosts: HostReport[]): HostReport[] {
  return hosts.filter((h) => h.updates.length > 0);
}

/** Hosts the bulk update can include: remote, with something to apply. The bulk
 * update would open a terminal that could do nothing for any other. */
export function bulkHosts(hosts: HostReport[]): HostReport[] {
  return hosts.filter((h) => h.key !== LOCAL && actionable(h).length > 0);
}

function names(updates: UpdateInfo[]): string[] {
  return updates.map((u) => u.package);
}

/** Bring a plan in line with new results: anything it names that is no longer on
 * offer is dropped, so it can neither be launched nor inflate a count. */
export function reconcile(plan: Plan, hosts: HostReport[], rechecking: string[] = []): Plan {
  const shown = listed(hosts);
  const bulk = new Set(bulkHosts(hosts).map((h) => h.key));

  const selected: Record<string, string[]> = {};
  for (const [key, packages] of Object.entries(plan.selected)) {
    const host = shown.find((h) => h.key === key);
    if (!host) continue;
    const offered = new Set(names(actionable(host)));
    const kept = packages.filter((p) => offered.has(p));
    if (kept.length > 0) selected[key] = kept;
  }

  return {
    ...plan,
    activeHost: shown.some((h) => h.key === plan.activeHost)
      ? plan.activeHost
      : (shown[0]?.key ?? ""),
    checkedHosts: plan.checkedHosts.filter((k) => bulk.has(k)),
    selected,
    pending: stillDescribes(plan.pending, shown, rechecking) ? plan.pending : null,
  };
}

/** Whether a held-back update still matches what its host offers. A host being
 * re-checked is about to have its results replaced; another host's re-check says
 * nothing about this one. */
function stillDescribes(
  pending: PendingUpdate | null,
  hosts: HostReport[],
  rechecking: string[],
): boolean {
  if (!pending || rechecking.includes(pending.host)) return false;
  const host = hosts.find((h) => h.key === pending.host);
  if (!host) return false;
  const offered = names(actionable(host));
  return offered.length === pending.total && pending.packages.every((p) => offered.includes(p));
}

/** A full scan is replacing every result, so nothing may be confirmed against
 * the old ones. */
export function scanStarted(plan: Plan): Plan {
  return plan.pending ? { ...plan, pending: null } : plan;
}

export function activate(plan: Plan, host: string): Plan {
  return { ...plan, activeHost: host };
}

export function setPackages(plan: Plan, packages: string[], on: boolean): Plan {
  const current = plan.selected[plan.activeHost] ?? [];
  // Only the given packages change: ones hidden by the search filter keep their
  // selection, so the update acts on the full set the user built.
  const next = on
    ? [...new Set([...current, ...packages])]
    : current.filter((p) => !packages.includes(p));
  return { ...plan, selected: { ...plan.selected, [plan.activeHost]: next } };
}

export function togglePackage(plan: Plan, name: string): Plan {
  const on = !(plan.selected[plan.activeHost] ?? []).includes(name);
  return setPackages(plan, [name], on);
}

export function toggleHost(plan: Plan, host: string): Plan {
  return {
    ...plan,
    checkedHosts: plan.checkedHosts.includes(host)
      ? plan.checkedHosts.filter((k) => k !== host)
      : [...plan.checkedHosts, host],
  };
}

export function toggleAllHosts(plan: Plan, hosts: HostReport[]): Plan {
  const all = bulkHosts(hosts).map((h) => h.key);
  const allChecked = all.every((k) => plan.checkedHosts.includes(k));
  return { ...plan, checkedHosts: allChecked ? [] : all };
}

/** What the primary button would do. */
export interface Primary {
  /** Covers every update the host has to offer. */
  full: boolean;
  packages: string[];
  /** Something it applies calls for a reboot. */
  restart: boolean;
  label: string;
  disabled: boolean;
}

export function primary(plan: Plan, hosts: HostReport[]): Primary {
  const host = hosts.find((h) => h.key === plan.activeHost);
  if (!host) return { full: true, packages: [], restart: false, label: "Update", disabled: true };

  const offered = actionable(host);
  const packages = plan.selected[host.key] ?? [];
  // Selecting everything is a full upgrade by another route. Judged by name
  // against the whole host, not by count and not against the filtered list.
  // Blocked updates can't be selected, so they don't stand in the way.
  const complete = offered.length > 0 && offered.every((u) => packages.includes(u.package));
  const full = packages.length === 0 || complete;
  const applied = full ? offered : offered.filter((u) => packages.includes(u.package));
  const restart = applied.some((u) => u.requires_restart);
  return {
    full,
    packages,
    restart,
    label: `${full ? "Update All" : "Update Selected"}${restart ? " & Restart" : ""} (${applied.length})`,
    disabled: applied.length === 0,
  };
}

/** The primary button was pressed. A partial update is held for the warning
 * instead of launched, unless the user has turned the warning off. */
export function requestPrimary(plan: Plan, hosts: HostReport[], restart: boolean): Step {
  const host = hosts.find((h) => h.key === plan.activeHost);
  const next = primary(plan, hosts);
  if (!host || next.disabled) return { plan, launch: null };

  if (next.full) {
    // A real full upgrade, not a list of every name: the check ran against a
    // throwaway database, so naming packages would upgrade them against a
    // possibly stale one and miss anything published since (#37).
    return {
      plan,
      launch: { host: host.key, action: { kind: "update_all" }, restart: restart && next.restart },
    };
  }
  const update: PendingUpdate = {
    host: host.key,
    hostName: host.name,
    packages: [...next.packages],
    total: actionable(host).length,
    restart: restart && next.restart,
  };
  return plan.warnPartial
    ? { plan: { ...plan, pending: update }, launch: null }
    : { plan, launch: partialLaunch(update) };
}

export function cancelPending(plan: Plan): Plan {
  return { ...plan, pending: null };
}

/** The warning was confirmed: launch exactly what it described. */
export function confirmPending(plan: Plan, dontWarnAgain: boolean): Step {
  return {
    plan: { ...plan, pending: null, warnPartial: plan.warnPartial && !dontWarnAgain },
    launch: plan.pending && partialLaunch(plan.pending),
  };
}

function partialLaunch(update: PendingUpdate): LaunchRequest {
  return {
    host: update.host,
    action: { kind: "update", packages: update.packages },
    restart: update.restart,
  };
}

/** One full update per ticked host, each rebooting only if it needs to. */
export function bulkLaunches(plan: Plan): LaunchRequest[] {
  return plan.checkedHosts.map((host) => ({
    host,
    action: { kind: "update_all" },
    restart: true,
  }));
}

export interface Groups {
  restart: UpdateInfo[];
  repos: { name: string; updates: UpdateInfo[] }[];
  blocked: UpdateInfo[];
  /** Everything selectable on screen: what "select all" covers. */
  visible: UpdateInfo[];
}

/** A host's updates as the list shows them, under a search filter. */
export function group(host: HostReport | undefined, search: string): Groups {
  const byName = (a: UpdateInfo, b: UpdateInfo) => a.package.localeCompare(b.package);
  const query = search.toLowerCase();
  const matching = (host?.updates ?? [])
    .filter((u) => u.package.toLowerCase().includes(query))
    .sort(byName);

  const blocked = matching.filter((u) => u.blocked);
  const usable = matching.filter((u) => !u.blocked);
  const restart = usable.filter((u) => u.requires_restart);

  const byRepo = new Map<string, UpdateInfo[]>();
  for (const update of usable) {
    if (update.requires_restart) continue;
    const repo = update.repository || UNKNOWN_REPO;
    byRepo.set(repo, [...(byRepo.get(repo) ?? []), update]);
  }
  const repos = [...byRepo]
    .map(([name, updates]) => ({ name, updates }))
    .sort((a, b) => repoRank(a.name) - repoRank(b.name) || a.name.localeCompare(b.name));

  return { restart, repos, blocked, visible: [...restart, ...repos.flatMap((r) => r.updates)] };
}

/** How much of a set of updates is selected, for a tri-state checkbox. */
export function coverage(updates: UpdateInfo[], selected: string[]): { all: boolean; some: boolean } {
  const count = updates.filter((u) => selected.includes(u.package)).length;
  return { all: count > 0 && count === updates.length, some: count > 0 && count < updates.length };
}
