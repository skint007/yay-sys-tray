# Yay Update Checker

A tray app that watches a set of Arch machines for pending package updates and
launches updates on them.

## Language

### The fleet

**Fleet**:
Every host the app watches: this machine and the remote hosts found on the tailnet.
_Avoid_: Machines, servers, peers (a peer is anything on the tailnet, watched or not)

**Host**:
One machine in the fleet. The one running the app is the **local** host; the others are **remote**.
_Avoid_: Device, target, scope

**Host check**:
Working out what is pending on one host. The same procedure for local and remote hosts.
_Avoid_: Scan (that is the whole fleet)

**Host report**:
What the last host check learned, including why it failed if it did.
_Avoid_: Check result

**Scan**:
A host check of every host in the fleet, together.
_Avoid_: Full check, refresh

**Re-check**:
A host check of a single host after a run on it ended.

### Updates

**Pending update**:
A package on a host with a newer version available.

**Blocked update**:
A pending update nothing here can apply: an AUR package on a remote host without an AUR helper. Listed, never counted as work.
_Avoid_: Not applicable, skipped

**Actionable update**:
A pending update that is not blocked. Every count of work counts these.

**Clean**:
The fleet has nothing pending and every host was reached. Anything unknown is not clean.
_Avoid_: Up to date (only for wording shown to the user)

**Update plan**:
What the user has picked across the fleet, and what running it would do.
_Avoid_: Selection (one part of it)

**Partial update**:
Applying some, but not all, of a host's actionable updates.

### Runs

**Run**:
An update or removal on one host, in a terminal the user can see.
_Avoid_: Task, process

**Launch**:
Starting a run. It either opens a terminal or says why it could not.

**Remote job**:
An update on a remote host that survives losing the connection that started it.
_Avoid_: Session (that is tmux's word, and the window's)

**Watcher**:
The visible half of a remote job, inside the user's terminal. Closing it does not end the job.

### The window

**Window session**:
From the window being opened to it being closed. The window itself may be destroyed and rebuilt between sessions.
