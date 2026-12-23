# akon

akon is a command-line client that connects a Linux host to an F5 BIG-IP SSL VPN and
keeps that connection usable.

## Language

### Connection

**Session**:
One authenticated login to the VPN server, from authentication until logout or until the
server drops it.
_Avoid_: connection, login

**Tunnel**:
The encrypted link that carries IP packets between the host and the server for one
**Session**, together with the host network interface that belongs to it.
_Avoid_: VPN link, connection

**Supervisor**:
The long-running akon process that owns the **Tunnel** and replaces it when it fails.
_Avoid_: daemon, background process

**Teardown plan**:
The record of every change akon made to the host's networking for a **Tunnel**. akon keeps
it so the host can be restored even after the **Supervisor** dies.
_Avoid_: cleanup list

**Physical network**:
The network the host reaches the VPN server through, such as Wi-Fi or Ethernet. It carries
the **Tunnel**.
_Avoid_: underlay, uplink

**Pin route**:
The route that sends traffic for the VPN server through the **Physical network** instead of
into the **Tunnel**.
_Avoid_: server route, bypass route

### Failure and recovery

**Network back**:
The moment the **Physical network** can carry traffic again after a gap, such as after a
Wi-Fi roam or a resume from suspend.
_Avoid_: online, reconnected

**Freeze**:
The **Supervisor** is alive and reports a **Tunnel**, but no traffic flows and akon neither
recovers nor exits. A reconnect that keeps retrying without progress is also a freeze.
_Avoid_: hang, stall

**Stale session**:
A recorded **Session** whose **Tunnel** interface no longer exists.
_Avoid_: dead session

**Stop**:
The **Supervisor** ending on purpose: after `akon vpn off`, after an **Authentication
rejection**, or after too many failed attempts in a row. A stop logs the **Session** out
and restores the host.
_Avoid_: give up, crash

**Recovery**:
The **Supervisor** bringing back a **Tunnel** that carries traffic, with no user action.
_Avoid_: self-heal, auto-reconnect

**Suspect path**:
A **Tunnel** whose server has not acknowledged sent data for a short time. It is a reason
to start a **Hedged recovery**, not yet proof that the **Tunnel** is dead.
_Avoid_: dead tunnel, unhealthy connection

**Hedged recovery**:
A **Recovery** that opens a new connection for the same **Session** while the old one is
still open. The new connection takes the **Session** over, and akon drops the old one.
_Avoid_: reconnect, failover

**Authentication rejection**:
The server refusing the user's credentials. It is the one server answer that makes the
**Supervisor** stop at once instead of trying again.
_Avoid_: login failure, auth error

**Session resume**:
Bringing a **Tunnel** back on its existing **Session**, with no new login.
_Avoid_: re-auth, reconnect

**Force reconnect**:
The user's explicit `akon vpn on --force`, which ends the current **Session** and starts a
new one.
_Avoid_: reset
