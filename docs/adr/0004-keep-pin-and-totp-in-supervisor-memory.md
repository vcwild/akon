# ADR 0004: Hold the PIN and TOTP secret in the supervisor's memory

* Status: Accepted
* Deciders: akon maintainers
* Date: 2026-12-19
* Related: ADR 0001 (rootless netlink)

## Context

akon logs in with a PIN plus a time-based one-time password (TOTP). Both secrets come
from the Secret Service keyring. Before this decision, every reconnect read the keyring
again. A locked keyring makes that read wait for an unlock prompt. The read is a
synchronous D-Bus call on the async runtime, so it stalled the supervisor and every
recovery behind it.

In background mode, the parent process passed the PIN plus a one-time OTP to the
supervisor in the `AKON_VPN_PASSWORD` environment variable. The PIN then stayed in the
supervisor's environment for the whole session.

Most recoveries resume the existing session and need no credentials. A new login is
needed only when the server refuses a resume, for example after a long suspend.

## Decision

The supervisor reads the PIN and TOTP secret from the keyring once, when it starts. The
read runs off the async runtime, with a 30 s deadline. The supervisor keeps both secrets
in memory for its lifetime and generates each OTP from them. Recovery never reads the
keyring.

- The secrets live in `secrecy` types, which zero the memory on drop.
- Their pages are locked with `mlock`, so they never reach swap, and marked
  `MADV_DONTDUMP`, so core dumps leave them out.
- The `AKON_VPN_PASSWORD` environment handoff is removed.
- `akon setup` stops a connected session before its first prompt, the same way
  `akon vpn off` does. A supervisor never runs with outdated secrets.
- If the keyring is locked or missing at start, `akon vpn on` fails within the deadline
  with a message that names the keyring. It does not retry.

## Considered options

- **Read the keyring for every new login, with a deadline.** A locked keyring still
  fails the recovery, only later, and the user gets an unlock prompt in the middle of
  work.
- **Keep the environment handoff.** The PIN stays in the environment for the whole
  session anyway, and the OTP in it expires within a minute.

## Consequences

- An unlocked keyring hands the secrets to any process of the same user over D-Bus. The
  supervisor's memory is closed to those processes: it holds `CAP_NET_ADMIN`, so the
  kernel's ptrace access check denies other processes of the user that lack that
  capability. Root can read both. The exposure is no larger than the keyring's.
- Recovery never shows a prompt and never waits for the keyring.
- New secrets take effect with the next session. `akon setup` enforces that.
