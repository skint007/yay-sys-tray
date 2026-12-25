import assert from "node:assert/strict";
import { test } from "node:test";
import type { HostReport, UpdateInfo } from "../src/lib/types.ts";
import * as p from "../src/lib/updatePlan.ts";

function upd(name: string, extra: Partial<UpdateInfo> = {}): UpdateInfo {
  return {
    package: name, old_version: "1.0-1", new_version: "1.1-1", description: "",
    repository: "extra", url: "", requires_restart: false, blocked: false, ...extra,
  };
}

function host(key: string, updates: UpdateInfo[], extra: Partial<HostReport> = {}): HostReport {
  return { key, name: key, updates, reboot_needed: false, error: null, aur_error: null, ...extra };
}

const kernel = upd("linux", { repository: "core", requires_restart: true });
const blockedPkg = upd("yay-bin", { repository: "aur", blocked: true });

/** A plan on these hosts with packages selected on the first one. */
function planOn(hosts: HostReport[], selected: string[] = []): p.Plan {
  return p.setPackages(p.reconcile(p.newPlan(), hosts), selected, true);
}

test("nothing selected updates the whole host", () => {
  const hosts = [host("local", [kernel, upd("jq")])];
  const plan = planOn(hosts);
  assert.equal(p.primary(plan, hosts).label, "Update All & Restart (2)");
  assert.deepEqual(p.requestPrimary(plan, hosts, true).launch, {
    host: "local", action: { kind: "update_all" }, restart: true,
  });
});

test("selecting everything is a full upgrade and needs no warning", () => {
  const hosts = [host("local", [upd("jq"), upd("vim")])];
  const step = p.requestPrimary(planOn(hosts, ["jq", "vim"]), hosts, false);
  assert.equal(step.launch?.action.kind, "update_all");
  assert.equal(step.plan.pending, null);
});

test("a complete selection is judged without the updates nobody can pick", () => {
  const hosts = [host("web", [upd("jq"), blockedPkg])];
  const plan = planOn(hosts, ["jq"]);
  assert.equal(p.primary(plan, hosts).label, "Update All (1)");
});

test("a restart follows the selected packages, not the host", () => {
  const hosts = [host("local", [kernel, upd("jq"), upd("vim")])];
  assert.equal(p.primary(planOn(hosts, ["jq"]), hosts).label, "Update Selected (1)");
  assert.equal(p.primary(planOn(hosts, ["linux"]), hosts).label, "Update Selected & Restart (1)");
  const plan = { ...planOn(hosts, ["jq"]), warnPartial: false };
  assert.equal(p.requestPrimary(plan, hosts, true).launch?.restart, false);
});

test("'update only' declines a restart the packages call for", () => {
  const hosts = [host("local", [kernel])];
  assert.equal(p.requestPrimary(planOn(hosts), hosts, false).launch?.restart, false);
});

test("a host with only blocked updates has nothing to run", () => {
  const hosts = [host("web", [blockedPkg])];
  const plan = planOn(hosts);
  assert.equal(p.primary(plan, hosts).disabled, true);
  assert.equal(p.requestPrimary(plan, hosts, false).launch, null);
  assert.deepEqual(p.bulkHosts(hosts), []);
});

test("a partial update waits for confirmation, then runs what was described", () => {
  const hosts = [host("web", [upd("jq"), upd("vim")])];
  const held = p.requestPrimary(planOn(hosts, ["jq"]), hosts, false);
  assert.equal(held.launch, null);
  assert.deepEqual([held.plan.pending?.packages, held.plan.pending?.total], [["jq"], 2]);

  // The selection moves on while the warning is open.
  const moved = p.togglePackage(held.plan, "vim");
  const confirmed = p.confirmPending(moved, false);
  assert.deepEqual(confirmed.launch, {
    host: "web", action: { kind: "update", packages: ["jq"] }, restart: false,
  });
  assert.equal(confirmed.plan.pending, null);
  assert.equal(confirmed.plan.warnPartial, true);
});

test("the warning can be turned off for good", () => {
  const hosts = [host("web", [upd("jq"), upd("vim")])];
  const held = p.requestPrimary(planOn(hosts, ["jq"]), hosts, false);
  const { plan } = p.confirmPending(held.plan, true);
  assert.equal(p.requestPrimary(plan, hosts, false).launch?.action.kind, "update");
});

test("cancelling the warning launches nothing", () => {
  const hosts = [host("web", [upd("jq"), upd("vim")])];
  const held = p.requestPrimary(planOn(hosts, ["jq"]), hosts, false).plan;
  assert.equal(p.confirmPending(p.cancelPending(held), false).launch, null);
});

test("a warning is dropped once it describes something else", () => {
  const web = host("web", [upd("jq"), upd("vim")]);
  const db = host("db", [upd("git")]);
  const held = p.requestPrimary(planOn([web, db], ["jq"]), [web, db], false).plan;
  const after = (hosts: HostReport[], rechecking: string[] = []) =>
    p.reconcile(held, hosts, rechecking).pending;

  assert.ok(after([web, db]), "unchanged results keep it");
  assert.ok(after([web, db], ["db"]), "another host's re-check keeps it");
  assert.ok(after([web]), "another host going away keeps it");
  assert.equal(after([web, db], ["web"]), null, "its own host is being re-checked");
  assert.equal(after([db]), null, "its host is gone");
  assert.equal(after([host("web", [upd("vim"), upd("fd")]), db]), null, "its package is gone");
  assert.equal(after([host("web", [upd("jq"), upd("vim"), upd("fd")]), db]), null, "more is on offer");
  assert.equal(p.scanStarted(held).pending, null, "every result is being replaced");
});

test("new results prune selections that are no longer on offer", () => {
  const before = [host("web", [upd("jq"), upd("vim")]), host("db", [upd("git")])];
  let plan = planOn(before, ["jq", "vim"]);
  plan = p.toggleAllHosts(plan, before);
  assert.deepEqual(plan.checkedHosts, ["web", "db"]);

  plan = p.reconcile(plan, [host("web", [upd("vim"), blockedPkg])]);
  assert.deepEqual(plan.selected, { web: ["vim"] });
  assert.deepEqual(plan.checkedHosts, ["web"]);

  // Its only update can no longer be applied: not selectable, not in the bulk.
  plan = p.reconcile(plan, [host("web", [upd("vim", { blocked: true })])]);
  assert.deepEqual([plan.selected, plan.checkedHosts], [{}, []]);
});

test("the active host survives new results as long as it is listed", () => {
  const hosts = [host("local", [upd("jq")]), host("web", [upd("vim")])];
  const plan = p.activate(planOn(hosts), "web");
  assert.equal(p.reconcile(plan, hosts).activeHost, "web");
  assert.equal(p.reconcile(plan, [hosts[0], host("web", [])]).activeHost, "local");
  assert.equal(p.reconcile(plan, []).activeHost, "");
});

test("a search filter hides packages without deselecting them", () => {
  const hosts = [host("local", [upd("jq"), upd("vim"), upd("git")])];
  let plan = planOn(hosts, ["jq"]);
  const visible = p.group(hosts[0], "VIM").visible.map((u) => u.package);
  assert.deepEqual(visible, ["vim"]);
  plan = p.setPackages(plan, visible, true);
  assert.deepEqual(plan.selected.local, ["jq", "vim"]);
  plan = p.setPackages(plan, visible, false);
  assert.deepEqual(plan.selected.local, ["jq"]);
});

test("this machine is never part of the bulk update", () => {
  const hosts = [host("local", [kernel]), host("web", [upd("jq")])];
  let plan = p.toggleAllHosts(planOn(hosts), hosts);
  assert.deepEqual(p.bulkLaunches(plan), [
    { host: "web", action: { kind: "update_all" }, restart: true },
  ]);
  plan = p.toggleAllHosts(plan, hosts);
  assert.deepEqual(plan.checkedHosts, []);
});

test("updates are grouped restart first, then by repository, blocked apart", () => {
  const updates = [
    upd("zlib", { repository: "core" }), upd("odd", { repository: "" }), upd("tool", { repository: "paw" }),
    upd("aur-pkg", { repository: "aur" }), upd("b"), upd("a"), kernel, blockedPkg,
  ];
  const groups = p.group(host("web", updates), "");
  assert.deepEqual(groups.restart.map((u) => u.package), ["linux"]);
  assert.deepEqual(groups.repos.map((r) => r.name), ["core", "extra", "paw", "aur", "other"]);
  assert.deepEqual(groups.repos[1].updates.map((u) => u.package), ["a", "b"]);
  assert.deepEqual(groups.blocked.map((u) => u.package), ["yay-bin"]);
  assert.ok(!groups.visible.includes(blockedPkg));
});

test("a group checkbox knows none, some and all", () => {
  const updates = [upd("a"), upd("b")];
  assert.deepEqual(p.coverage(updates, []), { all: false, some: false });
  assert.deepEqual(p.coverage(updates, ["a"]), { all: false, some: true });
  assert.deepEqual(p.coverage(updates, ["a", "b", "c"]), { all: true, some: false });
  assert.deepEqual(p.coverage([], ["a"]), { all: false, some: false });
});
