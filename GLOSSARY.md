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

### Failure and recovery

**Freeze**:
The **Supervisor** is alive and reports a **Tunnel**, but no traffic flows and akon neither
recovers nor exits. A reconnect that keeps retrying without progress is also a freeze.
_Avoid_: hang, stall

**Stale session**:
A recorded **Session** whose **Tunnel** interface no longer exists.
_Avoid_: dead session

**Recovery**:
The **Supervisor** bringing back a **Tunnel** that carries traffic, with no user action.
_Avoid_: self-heal, auto-reconnect

**Force reconnect**:
The user's explicit `akon vpn on --force`, which ends the current **Session** and starts a
new one.
_Avoid_: reset
