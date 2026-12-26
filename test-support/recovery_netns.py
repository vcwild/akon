#!/usr/bin/env python3
"""Run the real `akon vpn on` against the F5 test server, break the path, and
measure how long user traffic stops.

Run it as root of a fresh user, network and mount namespace, never on the host:

    unshare -rnm --propagation private -- python3 -I recovery_netns.py \
        --akon target/debug/akon --server target/debug/f5_test_server \
        --scenario blackhole

The server runs in a second network namespace behind a veth pair, so the host
side has a real gateway, a default route and a pin route. akon must be built
with `--features test-actors`, which lets it read its PIN, OTP secret and CA from
the environment and leave DNS alone.

Scenarios:
  blackhole  user traffic flows; the router drops the tunnel connection.
  silent     the tunnel is idle; the router drops the tunnel connection.
  pin        user traffic flows; the pin route to the server disappears.
  roam       user traffic flows; the host moves to a new address.
  relogin    user traffic flows; the session expires, so akon logs in again.
  two_on     a second `akon vpn on` starts while the first still connects.
  off_early  `akon vpn off` runs while `akon vpn on` still connects.
  crash      akon is killed, then `akon vpn on` and `akon vpn off` run. The second
             login comes at once, so it has to wait for a new one-time code.
  crash_off  akon is killed, then only `akon vpn off` runs.
  stuck_off  akon hangs, so `akon vpn off` has to kill it.
  stuck_lost akon hangs, and its state file is damaged.
  pipe       a pipe that nobody writes to replaces the state file.
  hidden     another user's file replaces the state file of a running akon.
  forged     `akon vpn off` gets a state file that akon did not write.
  foreign    another user's file is at the path of the state file.
  hangup     the terminal closes as soon as `akon vpn on` returns.

The last line of output is one JSON object with the measurements.
"""

import argparse
import json
import os
import pty
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

SERVER_IP = "198.51.100.10"
GATEWAY = "192.0.2.1"
HOST_IP = "192.0.2.2"
ROAM_IP = "192.0.2.3"
TUN_IP = "10.20.30.40"
PORT = 8443
POLL_SECS = 6
# Any address the full tunnel routes into the tun. The test server echoes it.
ECHO_TARGET = ("203.0.113.7", 7777)
PING_EVERY = 0.1
# The supervisor writes its heartbeat to the state file this often.
HEARTBEAT_SECS = 10
# The recovery starts its logins at least this far apart.
LOGIN_GAP_SECS = 35


def run(*args, ns=None, stdin=None):
    """Run a command, in the server's network namespace when `ns` is a pid."""
    cmd = (["nsenter", "-t", str(ns), "-n", "--"] if ns else []) + list(args)
    done = subprocess.run(cmd, input=stdin, capture_output=True, text=True)
    if done.returncode != 0:
        raise RuntimeError(f"{' '.join(cmd)} failed: {done.stderr.strip()}")
    return done.stdout


def hide_host_buses():
    """Keep akon and its children off the host's D-Bus and systemd sockets, so
    nothing here can reach the host's DNS, keyring or desktop."""
    for path in ("/run/dbus", "/run/systemd", "/run/user"):
        if os.path.isdir(path):
            run("mount", "-t", "tmpfs", "none", path)


def wait_for(what, check, timeout):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        found = check()
        if found:
            return found
        time.sleep(0.05)
    raise RuntimeError(f"timed out after {timeout} s waiting for {what}")


class Lines:
    """Collect a process's output lines with the time each arrived."""

    def __init__(self, name, stream):
        self.name = name
        self.lines = []
        self.lock = threading.Lock()
        threading.Thread(target=self._read, args=(stream,), daemon=True).start()

    def _read(self, stream):
        for line in stream:
            with self.lock:
                self.lines.append((time.monotonic(), line.rstrip("\n")))

    def first(self, text, after=0.0):
        with self.lock:
            return next((t for t, line in self.lines if t > after and text in line), None)

    def since(self, after):
        with self.lock:
            return [line for t, line in self.lines if t > after]


class Pinger:
    """Send a UDP datagram into the tunnel every 100 ms and record each echo."""

    def __init__(self):
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.sock.settimeout(0.05)
        self.replies = []
        self.lock = threading.Lock()
        self.sending = threading.Event()
        threading.Thread(target=self._send, daemon=True).start()
        threading.Thread(target=self._receive, daemon=True).start()

    def _send(self):
        seq = 0
        while True:
            self.sending.wait()
            seq += 1
            try:
                self.sock.sendto(seq.to_bytes(8, "big"), ECHO_TARGET)
            except OSError:
                pass
            time.sleep(PING_EVERY)

    def _receive(self):
        while True:
            try:
                self.sock.recvfrom(64)
            except (socket.timeout, OSError):
                continue
            with self.lock:
                self.replies.append(time.monotonic())

    def replies_after(self, after):
        with self.lock:
            return [t for t in self.replies if t > after]

    def longest_gap(self, start, end):
        """The longest time without an echo between `start` and `end`."""
        with self.lock:
            times = [start] + [t for t in self.replies if start < t < end] + [end]
        return max(b - a for a, b in zip(times, times[1:]))


def tun_state():
    """The tun's interface index and IPv4 address, or None when it is gone."""
    for link in json.loads(run("ip", "-j", "-4", "addr", "show")):
        if link["ifname"].startswith("tun"):
            addrs = [a["local"] for a in link.get("addr_info", [])]
            return (link["ifindex"], addrs[0] if addrs else None)
    return None


def tun_ipv6_off():
    """Whether akon turned IPv6 off on its tun, so it holds no IPv6 address.
    With IPv6 on, the kernel's router solicitations go into the tunnel and
    wake the acknowledgement watch, and the silent scenario never reaches the
    silence watch."""
    names = [link["ifname"] for link in json.loads(run("ip", "-j", "link", "show"))
             if link["ifname"].startswith("tun")]
    if not names:
        return False
    with open(f"/proc/sys/net/ipv6/conf/{names[0]}/disable_ipv6") as f:
        disabled = f.read().strip() == "1"
    links = json.loads(run("ip", "-j", "-6", "addr", "show", "dev", names[0]) or "[]")
    return disabled and not any(link.get("addr_info") for link in links)


def tunnel_port():
    """The local port of akon's established connection to the server."""
    out = run("ss", "-Htn", "state", "established", f"( dport = :{PORT} )")
    ports = [line.split()[2].rsplit(":", 1)[1] for line in out.splitlines() if line.strip()]
    return int(ports[0]) if len(ports) == 1 else None


def pin_route():
    out = run("ip", "-4", "route", "show", f"{SERVER_IP}/32")
    return out.strip() or None


def start_server(server_bin, work):
    cert = os.path.join(work, "server.pem")
    env = dict(
        os.environ,
        AKON_F5_LISTEN=f"0.0.0.0:{PORT}",
        AKON_F5_SAN=SERVER_IP,
        AKON_F5_CERT_OUT=cert,
        AKON_F5_ASSIGNED_IP=TUN_IP,
        AKON_F5_POLL_SECS=str(POLL_SECS),
    )
    server = subprocess.Popen(
        ["unshare", "-n", "--", server_bin],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    lines = Lines("server", server.stdout)
    wait_for("the server's network namespace", lambda: os.readlink(
        f"/proc/{server.pid}/ns/net") != os.readlink("/proc/self/ns/net"), 5)

    run("ip", "link", "set", "lo", "up")
    run("ip", "link", "add", "phy0", "type", "veth", "peer", "name", "srv0",
        "netns", str(server.pid))
    run("ip", "addr", "add", f"{HOST_IP}/24", "dev", "phy0")
    run("ip", "link", "set", "phy0", "up")
    run("ip", "route", "add", "default", "via", GATEWAY, "dev", "phy0")

    ns = server.pid
    run("ip", "link", "set", "lo", "up", ns=ns)
    run("ip", "addr", "add", f"{GATEWAY}/24", "dev", "srv0", ns=ns)
    run("ip", "addr", "add", f"{SERVER_IP}/32", "dev", "lo", ns=ns)
    run("ip", "link", "set", "srv0", "up", ns=ns)

    wait_for("the server certificate", lambda: os.path.exists(cert), 10)
    return server, lines, cert


def akon_env(work, cert):
    config_dir = os.path.join(work, "config")
    os.makedirs(config_dir, exist_ok=True)
    with open(os.path.join(config_dir, "config.toml"), "w") as f:
        f.write(f'[vpn]\nserver = "{SERVER_IP}:{PORT}"\nusername = "tester"\nprotocol = "f5"\n')
    return dict(
        PATH=os.environ.get("PATH", "/usr/bin:/bin"),
        HOME=work,
        XDG_DATA_HOME=os.path.join(work, "data"),
        AKON_CONFIG_DIR=config_dir,
        AKON_STATE_FILE=os.path.join(work, "state.json"),
        AKON_TEST_CA_FILE=cert,
        AKON_TEST_NO_DNS="1",
        AKON_TEST_PIN="1234",
        AKON_TEST_OTP_SECRET="JBSWY3DPEHPK3PXP",
        RUST_LOG="info",
    )


def start_akon(akon_bin, work, cert):
    akon = subprocess.Popen(
        [akon_bin, "vpn", "on", "--foreground"],
        env=akon_env(work, cert),
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    return akon, Lines("akon", akon.stdout)


def drop_connection(ns, port):
    """Make the router drop the connection that uses local `port`, both ways."""
    rules = (
        "table inet fault {\n"
        f"  chain input {{ type filter hook input priority 0; tcp sport {port} drop; }}\n"
        f"  chain output {{ type filter hook output priority 0; tcp dport {port} drop; }}\n"
        "}\n"
    )
    run("nft", "-f", "-", ns=ns, stdin=rules)


def scenario_blackhole(ctx):
    drop_connection(ctx["server_ns"], ctx["port"])


def scenario_pin(ctx):
    run("ip", "route", "del", f"{SERVER_IP}/32")


def scenario_roam(ctx):
    run("ip", "addr", "del", f"{HOST_IP}/24", "dev", "phy0")
    run("ip", "addr", "add", f"{ROAM_IP}/24", "dev", "phy0")
    run("ip", "route", "replace", "default", "via", GATEWAY, "dev", "phy0")


def scenario_relogin(args, work, cert, server_ns):
    """The server ends the session, and the new login brings a new tun."""
    akon, lines = start_akon(args.akon, work, cert)
    try:
        pinger = Pinger()
        pinger.sending.set()
        started = time.monotonic()
        wait_for("echoes", lambda: len(pinger.replies_after(started)) >= 5, 50)
        before = tun_state()
        # Logins are at least 35 s apart.
        time.sleep(LOGIN_GAP_SECS + 1)
        fault_at = time.monotonic()
        os.kill(server_ns, signal.SIGUSR1)
        wait_for("a new login", lambda: lines.first("logged in again", fault_at), 20)
        time.sleep(3)
        return {
            "outage_ms": round(pinger.longest_gap(fault_at - 0.5, time.monotonic()) * 1000),
            "new_tun": before[0] != tun_state()[0],
            "log": lines.since(fault_at)[-20:],
        }
    finally:
        stop(akon)


def block_server(ns):
    """Drop every new and running connection to the server."""
    rules = (
        "table inet fault {\n"
        f"  chain input {{ type filter hook input priority 0; tcp dport {PORT} drop; }}\n"
        "}\n"
    )
    run("nft", "-f", "-", ns=ns, stdin=rules)


def unblock_server(ns):
    run("nft", "delete", "table", "inet", "fault", ns=ns)


def link_indexes():
    """Each interface's index by its name. /sys shows the host's interfaces."""
    return {link["ifname"]: link["ifindex"]
            for link in json.loads(run("ip", "-j", "link", "show"))}


def tun_count():
    return sum(name.startswith("tun") for name in link_indexes())


def scenario_two_on(args, work, cert, server_ns):
    """Two supervisors would take the session from each other for ever."""
    block_server(server_ns)
    started = [start_akon(args.akon, work, cert)]
    time.sleep(0.2)
    started.append(start_akon(args.akon, work, cert))
    time.sleep(0.3)
    unblock_server(server_ns)
    try:
        wait_for("a tunnel", tun_state, 20)
        time.sleep(4)
        return {
            "running": sum(akon.poll() is None for akon, _ in started),
            "tunnels": tun_count(),
            "exit_codes": sorted(akon.poll() for akon, _ in started
                                 if akon.poll() is not None),
            "connections_lost": sum("tunnel connection lost" in line
                                    for _, lines in started for line in lines.since(0)),
            # The second akon waits a few seconds, and by then the first can be up.
            "refused": any("is already connect" in line
                           for _, lines in started for line in lines.since(0)),
            "log": [lines.since(0)[-12:] for _, lines in started],
        }
    finally:
        for akon, _ in started:
            stop(akon)


def scenario_off_early(args, work, cert, server_ns):
    """The server answers only after the user has already given up."""
    block_server(server_ns)
    akon, lines = start_akon(args.akon, work, cert)
    try:
        time.sleep(0.5)
        asked_at = time.monotonic()
        off = subprocess.run([args.akon, "vpn", "off"], env=akon_env(work, cert),
                             capture_output=True, text=True)
        off_ms = round((time.monotonic() - asked_at) * 1000)
        unblock_server(server_ns)
        time.sleep(4)
        return {
            "off_ms": off_ms,
            "off_exit": off.returncode,
            "off_said": off.stdout.splitlines(),
            "running": int(akon.poll() is None),
            "tunnels": tun_count(),
            "log": lines.since(0)[-12:],
        }
    finally:
        stop(akon)


def rp_filter(value=None):
    path = "/proc/sys/net/ipv4/conf/all/rp_filter"
    if value is not None:
        with open(path, "w") as f:
            f.write(value)
    with open(path) as f:
        return f.read().strip()


def host_state():
    return {"rp_filter": rp_filter(), "pin": pin_route(), "tunnels": tun_count()}


def scenario_crash(args, work, cert, server_ns):
    """The next `vpn on` finds the host as the killed akon left it."""
    # Both logins must come in one 30 s period, so that the second has to wait.
    if time.time() % 30 > 15:
        time.sleep(30 - time.time() % 30)
    rp_filter("1")
    before = host_state()
    akon, _ = start_akon(args.akon, work, cert)
    wait_for("a tunnel", tun_state, 20)
    akon.kill()
    akon.wait()
    left_behind = host_state()
    akon, lines = start_akon(args.akon, work, cert)
    try:
        wait_for("a second tunnel", tun_state, 50)
        time.sleep(1)
        off = subprocess.run([args.akon, "vpn", "off"], env=akon_env(work, cert),
                             capture_output=True, text=True)
        return {
            "before": before,
            "left_behind": left_behind,
            "after": host_state(),
            "off_exit": off.returncode,
            "log": lines.since(0),
        }
    finally:
        stop(akon)


def scenario_crash_off(args, work, cert, server_ns):
    """`vpn off` undoes what a killed akon left on the host."""
    rp_filter("1")
    before = host_state()
    akon, _ = start_akon(args.akon, work, cert)
    wait_for("a tunnel", tun_state, 20)
    akon.kill()
    akon.wait()
    left_behind = host_state()
    off = akon_once(args, akon_env(work, cert), "off")
    return {"before": before, "left_behind": left_behind, "after": host_state(), "off": off}


def scenario_stuck_off(args, work, cert, server_ns):
    """Nothing is left when `vpn off` returns, though akon undid nothing itself."""
    rp_filter("1")
    before = host_state()
    akon, _ = start_akon(args.akon, work, cert)
    wait_for("a tunnel", tun_state, 20)
    akon.send_signal(signal.SIGSTOP)
    off = akon_once(args, akon_env(work, cert), "off")
    after = host_state()
    return {"before": before, "after": after, "off": off, "akon_exit": akon.wait(5)}


def scenario_stuck_lost(args, work, cert, server_ns):
    """Without a plan nobody can undo the changes, so `vpn off` must say so."""
    akon, _ = start_akon(args.akon, work, cert)
    wait_for("a tunnel", tun_state, 20)
    path = akon_env(work, cert)["AKON_STATE_FILE"]
    wait_for("the state file", lambda: os.path.exists(path), 5)
    akon.send_signal(signal.SIGSTOP)
    with open(path, "w") as f:
        f.write("not JSON")
    return {"off": akon_once(args, akon_env(work, cert), "off"), "akon_exit": akon.wait(5)}


def scenario_pipe(args, work, cert, server_ns):
    """akon lives on without its state file, and `vpn off` still stops it."""
    before = host_state()
    akon, lines = start_akon(args.akon, work, cert)
    wait_for("a tunnel", tun_state, 20)
    path = akon_env(work, cert)["AKON_STATE_FILE"]
    wait_for("the state file", lambda: os.path.exists(path), 5)
    os.mkfifo(path + ".pipe")
    os.replace(path + ".pipe", path)
    time.sleep(HEARTBEAT_SECS + 2)
    asked_at = time.monotonic()
    off = akon_once(args, akon_env(work, cert), "off")
    return {"off_ms": round((time.monotonic() - asked_at) * 1000), "off": off,
            "before": before, "after": host_state(), "akon_exit": akon.wait(5),
            "log": lines.since(0)[-8:]}


def akon_once(args, env, command):
    done = subprocess.run([args.akon, "vpn", command], env=env, capture_output=True, text=True)
    return {"exit": done.returncode, "said": (done.stdout + done.stderr).splitlines()}


def other_programs_network():
    """What a forged plan goes after: settings, a route and a VPN of others."""
    def sysctl(key):
        with open(f"/proc/sys/net/ipv4/{key}") as f:
            return f.read().strip()
    return {
        "ip_unprivileged_port_start": sysctl("ip_unprivileged_port_start"),
        "route_localnet": sysctl("conf/all/route_localnet"),
        "wg0": "wg0" in link_indexes(),
        "route": run("ip", "-4", "route", "show", "10.0.0.0/8").strip(),
    }


def scenario_forged(args, work, cert, server_ns):
    """akon lends its capability to nobody, whatever the state file says."""
    run("ip", "link", "add", "wg0", "type", "veth", "peer", "name", "wg1")
    run("ip", "route", "add", "10.0.0.0/8", "via", GATEWAY)
    before = other_programs_network()
    env = akon_env(work, cert)
    with open(env["AKON_STATE_FILE"], "w") as f:
        json.dump({"teardown_plan": {
            "device": "wg0",
            "ifindex": link_indexes()["wg0"],
            "extra_routes": ["10.0.0.0/8"],
            "rp_filter_restore": [
                ["net.ipv4.ip_unprivileged_port_start", "0"],
                ["net.ipv4.conf.all.route_localnet", "1"],
            ],
        }}, f)
    off = akon_once(args, env, "off")
    return {"before": before, "after": other_programs_network(), "off": off,
            "state_file_left": os.path.exists(env["AKON_STATE_FILE"])}


def mount_foreign_file(path):
    """Put a file of a user that this namespace does not know at `path`, as a
    read-only mount, so that nothing here can change it. Returns the owner."""
    run("mount", "--bind", "/etc/passwd", path)
    run("mount", "-o", "remount,bind,ro", path)
    return os.stat(path).st_uid


def scenario_hidden(args, work, cert, server_ns):
    """The commands name the running akon, and `vpn off` still stops it."""
    before = host_state()
    akon, _ = start_akon(args.akon, work, cert)
    wait_for("a tunnel", tun_state, 20)
    env = akon_env(work, cert)
    path = env["AKON_STATE_FILE"]
    wait_for("the state file", lambda: os.path.exists(path), 5)
    if mount_foreign_file(path) == 0:
        stop(akon)
        return {"skipped": "run this as a normal user"}
    return {"pid": akon.pid, "status": akon_once(args, env, "status"),
            "on": akon_once(args, env, "on"), "off": akon_once(args, env, "off"),
            "before": before, "after": host_state(), "akon_exit": akon.wait(5)}


def scenario_foreign(args, work, cert, server_ns):
    """A file of another user is there before akon starts."""
    env = akon_env(work, cert)
    path = env["AKON_STATE_FILE"]
    with open(path, "w"):
        pass
    owner = mount_foreign_file(path)
    if owner == 0:
        return {"skipped": "run this as a normal user"}
    return {"owner": owner, "status": akon_once(args, env, "status"),
            "off": akon_once(args, env, "off"), "on": akon_once(args, env, "on"),
            "tunnels": tun_count()}


def scenario_hangup(args, work, cert, server_ns):
    """`terminal -e "akon vpn on"`: akon's parent leads the terminal's session,
    so its exit hangs up every process left in that session."""
    env = akon_env(work, cert)
    pid, terminal = pty.fork()
    if pid == 0:
        os.execve(args.akon, [args.akon, "vpn", "on"], env)
    said = b""
    while True:
        try:
            chunk = os.read(terminal, 4096)
        except OSError:  # the last process closed the terminal
            break
        if not chunk:
            break
        said += chunk
    _, status = os.waitpid(pid, 0)
    os.close(terminal)
    time.sleep(3)
    tunnels = tun_count()
    off = subprocess.run([args.akon, "vpn", "off"], env=env, capture_output=True, text=True)
    return {
        "on_exit": os.waitstatus_to_exitcode(status),
        "on_said": said.decode(errors="replace").splitlines()[-12:],
        "tunnels": tunnels,
        "off_exit": off.returncode,
        "off_said": off.stdout.splitlines(),
        "tunnels_after_off": tun_count(),
    }


def stop(akon):
    akon.send_signal(signal.SIGTERM)
    try:
        akon.wait(timeout=20)
    except subprocess.TimeoutExpired:
        akon.kill()


COMMANDS = {
    "relogin": scenario_relogin,
    "two_on": scenario_two_on,
    "off_early": scenario_off_early,
    "crash": scenario_crash,
    "crash_off": scenario_crash_off,
    "stuck_off": scenario_stuck_off,
    "stuck_lost": scenario_stuck_lost,
    "pipe": scenario_pipe,
    "hidden": scenario_hidden,
    "forged": scenario_forged,
    "foreign": scenario_foreign,
    "hangup": scenario_hangup,
}
BUSY = {"blackhole": scenario_blackhole, "pin": scenario_pin, "roam": scenario_roam}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--akon", required=True)
    parser.add_argument("--server", required=True)
    parser.add_argument("--scenario", required=True, choices=sorted([*BUSY, *COMMANDS, "silent"]))
    args = parser.parse_args()

    # A fresh network namespace has one link, lo, and a user namespace from
    # `unshare -r` maps root to one outside uid.
    with open("/proc/self/uid_map") as f:
        init_user_ns = f.read().split() == ["0", "0", "4294967295"]
    links = [link["ifname"] for link in json.loads(run("ip", "-j", "link", "show"))]
    if init_user_ns or links != ["lo"]:
        sys.exit("refusing to run outside a fresh namespace; use unshare -rnm")

    hide_host_buses()
    work = tempfile.mkdtemp(prefix="akon-netns-")
    server, server_lines, cert = start_server(args.server, work)
    if args.scenario in COMMANDS:
        try:
            report = COMMANDS[args.scenario](args, work, cert, server.pid)
            print(json.dumps({"scenario": args.scenario, "ok": True, **report}))
        finally:
            server.kill()
            server.wait()
        return
    akon = None
    result = {"scenario": args.scenario}
    try:
        started = time.monotonic()
        akon, akon_lines = start_akon(args.akon, work, cert)
        pinger = Pinger()
        pinger.sending.set()
        wait_for("echoes through the tunnel", lambda: len(pinger.replies_after(started)) >= 5, 20)
        result["connect_ms"] = round((pinger.replies_after(started)[0] - started) * 1000)

        before = tun_state()
        result["tun_ipv6_off"] = tun_ipv6_off()
        port = wait_for("one tunnel connection", tunnel_port, 5)
        ctx = {"server_ns": server.pid, "port": port}
        result["pin_before"] = pin_route()

        if args.scenario == "silent":
            # Let akon learn the server's poll interval from two polls, then
            # go quiet so only the silence watch can notice the dead path.
            pinger.sending.clear()
            time.sleep(2 * POLL_SECS + 2)
            fault_at = time.monotonic()
            drop_connection(ctx["server_ns"], port)
            resumed = wait_for("a resume", lambda: akon_lines.first("resumed the session", fault_at), 40)
            result["detect_ms"] = round((resumed - fault_at) * 1000)
            again = time.monotonic()
            pinger.sending.set()
            wait_for("echoes after the resume", lambda: pinger.replies_after(again), 5)
            result["first_echo_ms"] = round((pinger.replies_after(again)[0] - again) * 1000)
        else:
            time.sleep(1)
            fault_at = time.monotonic()
            BUSY[args.scenario](ctx)
            wait_for("echoes after the fault", lambda: len(pinger.replies_after(fault_at + 0.5)) >= 5, 30)
            time.sleep(2)
            result["outage_ms"] = round(pinger.longest_gap(fault_at - 0.5, time.monotonic()) * 1000)
            resumed = akon_lines.first("resumed the session", fault_at)
            result["resume_ms"] = round((resumed - fault_at) * 1000) if resumed else None

        after = tun_state()
        result["same_tunnel"] = before is not None and before == after
        result["tunnel"] = {"before": before, "after": after}
        result["pin_after"] = pin_route()
        result["connections"] = sum("TLS session from" in line for line in server_lines.since(started))
        result["akon_after_fault"] = akon_lines.since(fault_at)
        result["ok"] = True
    except Exception as e:  # report everything we have
        result["ok"] = False
        result["error"] = str(e)
        if akon is not None:
            result["akon_log"] = akon_lines.since(0)[-60:]
        result["server_log"] = server_lines.since(0)[-20:]
    finally:
        if akon is not None:
            stop(akon)
        server.kill()
        server.wait()
    print(json.dumps(result))
    sys.exit(0 if result["ok"] else 1)


if __name__ == "__main__":
    main()
