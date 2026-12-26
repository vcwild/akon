# Changelog

All notable changes to akon are documented here. This project adheres to
[Semantic Versioning](https://semver.org/).

## [3.0.3] — 2026-12-26

### Fixed

- **`akon vpn on` waits for a new one-time code.** The server takes each code once.
  A second login within 30 s sent the same code, and akon then blamed the PIN. akon
  now remembers which code it used, says that it waits, and connects with the next
  one. The wait is 30 s at most.
- When the server rejects a login, akon says that the PIN or the one-time code is the
  cause. The tips name a code that another program used.

## [3.0.2] — 2026-12-23

This release fixes a local privilege escalation. Install it on every host that has
akon 2.0.0 to 3.0.1, first of all on hosts with more than one user.

### Security

- **A forged state file no longer makes akon change the host.** After a crash,
  akon undoes the changes that `/tmp/akon_vpn_state.json` lists. Versions 2.0.0 to
  3.0.1 did not check that list. A local user could write one and make akon change
  network settings, routes and interfaces that need `CAP_NET_ADMIN`. If an
  administrator ran akon with `sudo`, akon made these changes as root, and that can
  give the local user full control of the host. akon now undoes only the changes that
  it makes itself.
- **akon ignores the state file of another user.** `akon vpn on` stops and names the
  file and its owner. `akon vpn off`, `akon vpn status` and `akon setup` show a warning
  and go on without the file. When a running akon is behind that file, `akon vpn on` and
  `akon vpn status` stop and name that akon. Before, a file that another user created
  during the login could also stop or crash the running akon.
- **`akon setup` hides the TOTP secret and the PIN while you type.** Earlier versions
  show both on the screen.

### Changed

- `akon vpn off` after a crash no longer deletes the tunnel interface. The kernel
  already deletes it when akon exits.
- `Cargo.lock` lists 173 packages instead of 345, because akon no longer names crates
  that it does not use. The other packages keep their versions.
- `akon vpn off` stops a running akon whose state file is damaged. If that akon also
  hangs, the command says that host changes can remain.
- `akon vpn off` no longer reports success when another akon still controls the host's
  network. It also undoes a session that akon recorded just before it hung.
- `akon vpn off` reports an error when the running akon belongs to another user.
  Before, it waited 17 s and then reported success.
- On a host with several users, `akon vpn status` shows only your own session, or one
  that root started.

## [3.0.1] — 2026-12-23

This release removes session cookies from the debug log. Install it if you use
`AKON_F5_DEBUG=1`.

### Security

- **akon hides session cookies and session ids in the debug log.** Versions
  2.0.0 to 3.0.0 write them in full when you set `AKON_F5_DEBUG=1`. Another
  person can use such a value to enter your VPN session until the session ends.
  The debug log now shows `<hidden>` in place of each value. It still shows the
  name and the address of the VPN server.

### Clean an old log

Do these steps before you share a log from versions 2.0.0 to 3.0.0.

1. Copy the log without the HTTP lines:

   ```bash
   grep -vF '[f5-http]' ~/.local/share/akon/vpn.log > akon-shared.log
   ```

2. Make sure that the copy contains no cookie:

   ```bash
   grep -cE '(MRHSession|F5_ST|sess)=' akon-shared.log
   ```

   The command prints `0`.

### Changed

- The README tells you where the log is, and how to make a debug log for a bug
  report.

## [3.0.0] — 2026-12-23

akon now recovers a frozen tunnel by itself, usually within a few seconds.
`--force` is no longer necessary. This release removes config keys, so read the
upgrade notes before you install it.

### Upgrade notes

1. Delete the `[reconnection]` table from `~/.config/akon/config.toml`. This
   step is optional, because akon 3.0.0 ignores the table.
2. Install akon 3.0.0 with `make install` or with the `.deb` or `.rpm` package.
3. Restart the VPN:

   ```bash
   akon vpn off && akon vpn on
   ```

4. Check the status:

   ```bash
   akon vpn status
   ```

   The output shows `Active: active (connected)`.

If a script reads the output of `akon vpn status`, update it for the new
wording and exit codes in the breaking changes below.

### ⚠️ Breaking changes

- **The `[reconnection]` table has no effect.** akon 3.0.0 removes all of its
  keys:
  - `max_attempts`, `base_interval_secs`, `backoff_multiplier` and
    `max_interval_secs`. The recovery timing is built in.
  - `health_check_endpoint`, `health_check_interval_secs` and
    `consecutive_failures_threshold`. The periodic HTTP health check is gone.
- **`akon setup` no longer asks for reconnection settings.**
- **`akon vpn status` has new wording and a new exit code.** A connected VPN
  shows `active (connected)` instead of `active (running)`. The new states are
  `active (recovering)`, `active (waiting for network)`, `inactive (stopped)`
  and `failed (frozen)`. The exit codes are:
  - 0: connected, recovering or waiting for the network.
  - 1: not connected, or stopped after recovery gave up.
  - 2: the akon process died and left its state behind. `akon vpn off`
    cleans up.
  - 3: the supervisor is frozen. This code is new.

### Added

- **Detection of a dead tunnel without probe traffic.** akon reads the TCP
  state of the tunnel connection. Sent data that waits 3 s for an
  acknowledgement makes the path suspect. Silence for twice the poll interval
  of the server plus 5 s also makes the path suspect. For a 30 s poll, that is
  65 s.
- **Session resume.** akon resumes the same session over a new connection,
  usually in about 30 ms. The tun device, the routes and DNS stay in place.
  akon logs in again only when the server refuses the resume. The gap between
  logins starts at 35 s and doubles up to 5 minutes. akon stops after 15 failed
  attempts in a row, and a network return starts that count again. When the
  server ends a tunnel, akon resumes at once. A server does so 30 s after a
  resume took over a tunnel that it still held.
- **Network watch.** akon follows the physical network through rtnetlink.
  While the network is down, recovery waits. When the network comes back, akon
  restores the route to the VPN server. Then it resumes at once after a fault,
  a sleep or a change of local address.
- **Loop guard.** akon drops a packet for the VPN server that the routes send
  into the tunnel.
- **Supervisor state.** The supervisor writes its phase and a heartbeat to the
  state file, and `akon vpn status` reports them. `akon vpn on` replaces a
  frozen supervisor without `--force`.
- **One akon at a time.** A supervisor holds a lock from before its login until
  it exits. A second `akon vpn on` says that akon already connects, and stops.
- **Clean stop on SIGTERM.** `akon vpn off` asks the supervisor to stop, and
  the supervisor logs out of the VPN session. After 15 s, `akon vpn off` stops
  the supervisor by force and restores the host network itself.
- **Diagnostics.** Each line of the background log has a timestamp. When the
  path turns suspect, akon logs the TCP state of the connection.

### Changed

- **akon reads the PIN and the TOTP secret once.** The supervisor keeps them in
  locked memory for the whole session, so a recovery never waits for the
  keyring. See `docs/adr/0004-keep-pin-and-totp-in-supervisor-memory.md`.
- **`akon setup` stops a running VPN first.**
- **Each connection step has a deadline.**
  - TCP connect and TLS handshake: 2 s each.
  - Each HTTP request: 5 s.
  - `systemctl` and `resolvectl`: 5 s, then akon kills them.
  - Netlink replies: 1 s.
  - Keyring read: 30 s.
  - Server name lookup: 10 s.
- **The kernel ends a dead tunnel connection after 45 s.** akon sets
  `TCP_USER_TIMEOUT` on the connection. Keepalive probes start after 35 s of
  idle time.
- **IPv6 is off on the tun device.** The tunnel carries IPv4 only, so the
  kernel no longer sends router solicitations into it.
- **Smaller binary.** akon no longer depends on `reqwest` or `url`. The release
  binary goes from 5.8 MiB to 4.5 MiB.

### Fixed

- **`akon vpn off` during a connect.** It said that no VPN was active, and the
  VPN came up afterwards. It now stops the akon that connects.
- **Ctrl-C and `akon vpn off` during a login.** They waited for the login to
  end. They now end it at once.
- **Reused PID.** `akon vpn off` could stop another program that had the PID of
  an akon that died.
- **Closed terminal.** The VPN stopped when `akon vpn on` was the terminal's own
  command and the terminal closed.
- **Crash.** `akon vpn on` left the host changes of an akon that died in place.
  It now undoes them first.
- **Rejected credentials.** akon sent the same rejected credentials up to 15
  times, which can lock an account. It now sends them once.
- **Server restart.** A server that answers HTTP 503 while it starts no longer
  counts as rejected credentials.
- **Full disk.** The VPN stopped when the log file could not grow. akon now
  drops log lines until the disk has space.
- **Split routes.** The kernel refused a route such as `10.1.2.3/16`. A route
  that held the server's own address sent the tunnel into itself. Both now work.
- **Server answers.** akon now reads chunked HTTP bodies, quotes and entities in
  login forms, and names that are not ASCII in the VPN profile. An answer that
  is cut off is an error. An answer without an end no longer fills the memory.
- **TOTP secrets.** akon refused a valid secret whose last character had unused
  bits set.
- **Keepalive replies.** Each Echo-Reply to the server carried a wrong magic
  number and one byte too many.
- **Logout.** akon sent the logout inside the tunnel, where the server ignores
  it. Each stop left the session open on the server. akon now logs out over a
  new connection.
- **Split frames.** The data plane lost the frames that a TLS read split in
  two, including the Echo-Requests of the server.
- **Slow lookups.** akon resolved the server name for each request. A lookup
  through a dead tunnel could hang for about 2 minutes. akon now resolves the
  name once per session.
- **Missing PIN.** `akon vpn on` reported a missing keyring entry only after a
  60 s timeout. It now reports the error at once.

### Development

- TLA+ models check the order of the steps in recovery and in the `akon vpn`
  commands. A Lean proof checks the retry rules. Property tests check the
  protocol code with generated inputs. See `verification/` and ADR 0005.
- The default test run no longer uses the session keyring. The tests that use
  it run only with `AKON_RUN_KEYRING_TESTS=1`.
- Namespace tests run `akon vpn on` against a test server and break the path.
  They run only with `AKON_RUN_TUN_TESTS=1`.
- `Cargo.lock` is in the repository.

## [2.1.1] — 2026-06-22

### Fixed

- **Packaging: declare the `libcap` dependency.** The post-install scripts run
  `setcap cap_net_admin+ep` to grant the `CAP_NET_ADMIN` akon needs to create the
  TUN device. `setcap` was not declared as a package dependency, so on a host
  without it the install only printed a warning and akon silently failed to
  connect until libcap was installed manually. The `.deb` now depends on
  `libcap2-bin` and the `.rpm` requires `libcap`, so the package manager pulls it
  in automatically.

## [2.1.0] — 2026-06-22

Reliability and UX hardening for the native F5 client. No breaking changes;
upgrade in place.

### Fixed

- **Stable long-lived tunnels (no more periodic drops).** The F5 server runs
  dead-peer-detection by sending LCP Echo-Requests (~every 30 s) and tearing the
  tunnel down after a few go unanswered (~149 s). The data plane previously
  ignored inbound LCP control frames, so the server declared the client dead and
  dropped the connection on a fixed interval. akon now replies to the server's
  Echo-Requests with an Echo-Reply, keeping the tunnel up indefinitely.
- **Robust reconnection.** Supervision is now event-driven: a dropped tunnel is
  detected immediately (rather than by polling) and reconnects, regenerating a
  fresh OTP per attempt so time-based one-time passwords are not reused.
- **No password prompts for DNS.** A scoped polkit rule authorizes the
  `systemd-resolved` DNS operations akon needs, so `vpn on`/`off` no longer
  prompt for a password mid-connection.
- **`vpn off` no longer prints spurious errors.** DNS revert no longer leaks
  `Failed to resolve interface "tunN": No such device` when the link is already
  gone (resolved auto-reverts in that case).

### Added

- **Background mode** for `akon vpn on` (returns your terminal once connected);
  use `--foreground` to keep it attached.
- **`vpn status`** reflects the real tunnel interface state rather than a process
  handle.
- **Timestamped debug logs** under `AKON_F5_DEBUG=1`, with periodic throughput
  summaries instead of per-packet dumps, for readable soak logs.

## [2.0.0] — 2026-06-21

### ⚠️ Breaking changes

akon is now a **native, in-process F5 BIG-IP SSL VPN client** written in pure
Rust. The `openconnect` delegation has been **removed entirely**. See
`docs/adr/0002-remove-openconnect-native-f5-is-the-only-backend.md`.

- **`openconnect` is no longer used or required.** akon no longer spawns
  `openconnect` (or any child process) for the VPN protocol, and the
  `openconnect`/`procps` package dependencies are gone.
- **Runtime model changed: no `sudo`.** akon runs as your user (so the keyring
  stays accessible). The only privilege needed is `CAP_NET_ADMIN` for the TUN
  device and route setup, granted once as a **file capability**:

  ```bash
  sudo setcap cap_net_admin+ep "$(command -v akon)"
  ```

  Packaging post-install scripts and `make install` now do this automatically
  (and remove the legacy `/etc/sudoers.d/akon` passwordless-sudo file). Requires
  `libcap` (`setcap`): `apt install libcap2-bin` / `dnf install libcap`.
- **Config: the `native_backend` flag is removed.** The native backend is always
  used for `protocol = "f5"`. A leftover `native_backend = …` line is harmlessly
  ignored.
- **Protocol scope is F5.** Other openconnect protocol identifiers remain
  parseable in config for forward-compatibility but are not implemented by the
  native client.

### Added

- Native F5 client: F5 framing (encap + HDLC/FCS16), PPP (LCP/IPCP/IP6CP)
  negotiation, HTTP auth + XML config, TLS transport, and orchestration behind a
  backend-agnostic `VpnBackend` boundary — all validated test-first against an
  in-memory test-actors framework and byte-exact wire vectors.
- **In-process netlink** configuration of the TUN device, addresses, MTU, and
  routes (no `ip`/`sysctl` child processes), enabling true rootless operation.
- **Guaranteed host restore:** `akon vpn off` replays a persisted host-teardown
  plan (tun, server-pin route, `rp_filter`, DNS) — idempotent, and works even if
  the `vpn on` process was killed.
- In-process health-checked reconnection (honors the `[reconnection]` config).
- Containerized rootless validation and gated production sign-off tests.

### Removed

- `openconnect_backend`, `cli_connector`, `output_parser`, the openconnect
  `process` module, `connection_event`, `system_effects`, and the spawned
  reconnection daemon.
- Dependencies: `which`, `bindgen`, `daemonize` (and `regex` from akon-core).
- openconnect-specific error variants (`OpenConnectError`, `ProcessSpawnError`,
  `TerminationError`, `ParseError`).

### Migration

1. Update akon (or `make install`).
2. Ensure the capability is set: `getcap "$(command -v akon)"` should show
   `cap_net_admin=ep`; if not, run the `setcap` command above.
3. Remove any `native_backend = …` line from `~/.config/akon/config.toml`
   (optional — it is ignored).
4. Run akon **without** `sudo`: `akon vpn on`. You may uninstall `openconnect`.
