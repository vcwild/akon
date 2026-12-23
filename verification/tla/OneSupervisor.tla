--------------------------- MODULE OneSupervisor ---------------------------
(***************************************************************************)
(* Several `akon vpn on` commands and one `akon vpn off` on the same host. *)
(*                                                                         *)
(*   vpn on   run_vpn_on and run_vpn_on_native in src/cli/vpn.rs           *)
(*   vpn off  run_vpn_off and stop_recorded_session in src/cli/vpn.rs      *)
(*   the lock SupervisorLock in src/cli/lock.rs                            *)
(*                                                                         *)
(* One action is one file operation, one signal or one login. A switch is  *)
(* TRUE for the code; FALSE takes one guard out, and TLC must then find a  *)
(* violation.                                                              *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS
    On,             \* the `vpn on` commands, as numbers from 1
    TakesLock,      \* a supervisor holds the lock from before its login
    OffReadsLock,   \* `vpn off` also stops the lock's holder
    OffHoldsLock,   \* `vpn off` holds the lock while it cleans up
    OffReadsAgain,  \* `vpn off` reads the state file again before it cleans up
    OnCleansUp      \* a new supervisor undoes what a dead one left behind

VARIABLES
    pc,         \* what each `vpn on` does
    asked,      \* the supervisors that got SIGTERM
    state,      \* the supervisor in the state file, or 0
    lock,       \* the holder of the lock, 0 for none, OFF for `vpn off`
    host,       \* the supervisors whose tun and routes are on the host
    off,        \* what `vpn off` does
    target,     \* the supervisor that `vpn off` stops
    found,      \* the supervisor in the state file when `vpn off` started, or 0
    before      \* the supervisors that ran when `vpn off` started

OFF == 1000
vars == <<pc, asked, state, lock, host, off, target, found, before>>

Busy == {"cleaning", "connecting", "running"}

TypeOK ==
    /\ pc \in [On -> {"idle", "checked", "cleaning", "connecting", "running", "gone"}]
    /\ off \in {"idle", "asking", "stopping", "cleaning", "forgetting", "done"}
    /\ state \in On \cup {0} /\ found \in On \cup {0}
    /\ lock \in On \cup {0, OFF}

Init ==
    /\ pc = [p \in On |-> "idle"]
    /\ asked = {} /\ state = 0 /\ lock = 0 /\ host = {}
    /\ off = "idle" /\ target = 0 /\ found = 0 /\ before = {}

Alive(p) == p # 0 /\ pc[p] \in Busy \cup {"checked"}

\* run_vpn_on: a live supervisor in the state file ends the command.
OnReadsState(p) ==
    /\ pc[p] = "idle"
    /\ pc' = [pc EXCEPT ![p] = IF Alive(state) THEN "gone" ELSE "checked"]
    /\ UNCHANGED <<asked, state, lock, host, off, target, found, before>>

OnTakesLock(p) ==
    /\ pc[p] = "checked"
    /\ IF ~TakesLock
         THEN pc' = [pc EXCEPT ![p] = "cleaning"] /\ UNCHANGED lock
         ELSE IF lock = 0
           THEN pc' = [pc EXCEPT ![p] = "cleaning"] /\ lock' = p
           ELSE pc' = [pc EXCEPT ![p] = "gone"] /\ UNCHANGED lock
    /\ UNCHANGED <<asked, state, host, off, target, found, before>>

\* clean_up_after_crash: the plan in the state file, when its akon is dead. A
\* stop that comes now waits for the next step.
OnUndoesCrash(p) ==
    /\ pc[p] = "cleaning"
    /\ pc' = [pc EXCEPT ![p] = "connecting"]
    /\ IF Alive(state) THEN UNCHANGED <<host, state>>
       ELSE /\ host' = IF OnCleansUp THEN host \ {state} ELSE host
            /\ state' = 0
    /\ UNCHANGED <<asked, lock, off, target, found, before>>

\* native_connect_once: the tun and the routes, then the state file.
OnConnects(p) ==
    /\ pc[p] = "connecting" /\ p \notin asked
    /\ pc' = [pc EXCEPT ![p] = "running"]
    /\ host' = host \cup {p} /\ state' = p
    /\ UNCHANGED <<asked, lock, off, target, found, before>>

\* The supervisor stops, on SIGTERM or because recovery gave up. It undoes its
\* host changes, removes the state file and exits, which frees the lock.
OnStops(p) ==
    /\ pc[p] \in {"connecting", "running"}
    /\ pc' = [pc EXCEPT ![p] = "gone"]
    /\ host' = host \ {p}
    /\ state' = IF pc[p] = "running" THEN 0 ELSE state
    /\ lock' = IF lock = p THEN 0 ELSE lock
    /\ UNCHANGED <<asked, off, target, found, before>>

\* SIGKILL, a crash or the OOM killer: nothing is undone.
OnDies(p) ==
    /\ pc[p] = "running"
    /\ pc' = [pc EXCEPT ![p] = "gone"]
    /\ lock' = IF lock = p THEN 0 ELSE lock
    /\ UNCHANGED <<asked, state, host, off, target, found, before>>

\* find_session: the state file and the lock.
OffStarts ==
    /\ off = "idle"
    /\ target' = IF OffReadsLock /\ lock # 0 THEN lock ELSE state
    /\ found' = state
    /\ before' = {p \in On : pc[p] \in Busy}
    /\ off' = IF target' = 0 THEN "done" ELSE "asking"
    /\ UNCHANGED <<pc, asked, state, lock, host>>

\* SIGTERM. The supervisor can finish its login between the read and this step.
OffAsks ==
    /\ off = "asking"
    /\ asked' = asked \cup {target} /\ off' = "stopping"
    /\ UNCHANGED <<pc, state, lock, host, target, found, before>>

\* A new akon that already took the lock keeps the host's settings.
OffSeesExit ==
    /\ off = "stopping" /\ ~Alive(target)
    /\ IF ~OffHoldsLock THEN off' = "cleaning" /\ UNCHANGED lock
       ELSE IF lock = 0 THEN off' = "cleaning" /\ lock' = OFF
       ELSE off' = "done" /\ UNCHANGED lock
    /\ UNCHANGED <<pc, asked, state, host, target, found, before>>

\* replay_recorded_plan needs a plan. All sessions pin the same server, so this
\* also takes that route from any other session.
OffCleansHost ==
    /\ off = "cleaning"
    /\ host' = IF found # 0 \/ (OffReadsAgain /\ state # 0) THEN {} ELSE host
    /\ off' = "forgetting"
    /\ UNCHANGED <<pc, asked, state, lock, target, found, before>>

OffForgetsSession ==
    /\ off = "forgetting"
    /\ state' = 0 /\ off' = "done"
    /\ lock' = IF lock = OFF THEN 0 ELSE lock
    /\ UNCHANGED <<pc, asked, host, target, found, before>>

Next ==
    \/ \E p \in On : OnReadsState(p)
    \/ \E p \in On : OnTakesLock(p)
    \/ \E p \in On : OnUndoesCrash(p)
    \/ \E p \in On : OnConnects(p)
    \/ \E p \in On : OnStops(p)
    \/ \E p \in On : OnDies(p)
    \/ OffStarts
    \/ OffAsks
    \/ OffSeesExit
    \/ OffCleansHost
    \/ OffForgetsSession

Spec == Init /\ [][Next]_vars

(* ---- properties ---- *)

\* Two supervisors would take the session from each other for ever.
OneSupervisor == Cardinality({p \in On : pc[p] \in Busy}) <= 1

\* A session that ran when `vpn off` started has ended when it is done.
OffEndsTheSession == off = "done" => \A p \in before : pc[p] \notin Busy

\* Each running supervisor keeps its host changes and its state file.
RunningIsComplete == \A p \in On : pc[p] = "running" => p \in host /\ state = p

\* A new session finds the host as it was before akon. Otherwise it records what
\* a dead akon changed as the host's own settings, and they never come back.
NothingLeftBehind == \A p \in On : pc[p] = "running" => host = {p}
=============================================================================
