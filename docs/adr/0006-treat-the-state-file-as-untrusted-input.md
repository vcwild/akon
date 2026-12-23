# ADR 0006: Treat the state file as untrusted input

* Status: Accepted
* Deciders: akon maintainers
* Date: 2026-12-23
* Related: ADR 0001 (rootless netlink), ADR 0005 (models and proofs)

## Context

akon records its session in `/tmp/akon_vpn_state.json`. The file holds a teardown plan,
and `akon vpn off`, `akon vpn on` and `akon setup` replay that plan after a crash.

Any local user can create a file at this path, and any local user can start akon. The
binary has the file capability `CAP_NET_ADMIN`, so akon replayed each plan with rights
that its caller does not have. Under `sudo`, it replayed the plan as root. Versions 2.0.0
to 3.0.1 checked neither the plan nor the owner of the file.

## Decision

A plan from the state file does only what akon itself needs undone.

- `replay_recorded_plan` removes host routes (`/32`), sets `net.ipv4.conf.all.rp_filter`
  to `0`, `1` or `2`, and reverts the DNS of the tun. It ignores every other entry, and
  logs a warning for an entry that akon never records.
- A replay deletes no interface. The kernel deletes akon's tun when its akon exits, so an
  interface that still has the name belongs to another program.
- Every akon process, the supervisor included, reads the file only if it belongs to the
  user who runs akon, or to root. Under `sudo`, akon also accepts the user who called
  `sudo`.
- `akon vpn on` stops with an error when another user's file is in the way, because akon
  cannot record the new session there. The other commands ignore the file with a warning.
  `akon vpn status` fails when an akon runs behind that file, and names it.
  When a write to the file fails later, akon keeps the session and logs a warning.

The check of the plan is the security boundary. The check of the owner protects a user
from another user's file, but it cannot stop a caller who writes their own file.

## Considered options

1. **Check the plan and the owner, and keep the path** (chosen). The lock file next to the
   state file stays the same for all users and versions, so one akon at a time controls
   the host.
2. **Move the file to `$XDG_RUNTIME_DIR`.** Each user then has a separate lock, and two
   users can change the host's routes at the same time. An akon from before the change
   also stays invisible to the new `akon vpn off`.
3. **Install the binary for one group only.** This removes the capability from all other
   users. Each user must join the group and log in again before akon works. It is still
   possible later, in addition to this decision.

## Consequences

- A new kind of host change needs a new rule in `HostTeardownPlan::replayable`. Without
  the rule, akon does not undo that change after a crash. Add the change to
  `host_state` in `test-support/recovery_netns.py`, so that the crash scenarios check it.
- A caller can still remove a `/32` route, change the host-wide `rp_filter` or revert the
  DNS of another VPN's `tun<N>`. Any user who can start akon can already do more with
  `akon vpn on` and a server of their own.
- When akon hangs and its state file is damaged, `akon vpn off` kills akon and has no plan
  to replay. It says that akon's host changes can remain.
- On a host with several users, `akon vpn status` no longer shows another user's session.
- Root without `sudo`, as after `su`, believes only root's own file. `akon vpn off` still
  stops a running akon of any user, because it finds that akon through the lock. It does
  not undo what a dead akon of another user left behind.
- A local user who creates a file at this path stops `akon vpn on` for all other users.
  The same user could already do that with the lock file. The error message names the
  owner of the file.
