------------------------------ MODULE Recovery ------------------------------
(***************************************************************************)
(* How a dead tunnel connection reaches the supervisor, and how the        *)
(* supervisor brings the tunnel back.                                      *)
(*                                                                         *)
(* Three parts of akon run at the same time:                               *)
(*   the pump       Pump::run in akon-core/src/vpn/f5/backend.rs           *)
(*   the watch      NetWatch::next in akon-core/src/vpn/f5/netwatch.rs     *)
(*   the supervisor Supervisor::run and recover in src/cli/vpn.rs          *)
(*                                                                         *)
(* One action is one step between two awaits. Each switch below is TRUE    *)
(* for the code. FALSE takes one guard out, and TLC must then find a       *)
(* violation: that shows the property can fail.                            *)
(***************************************************************************)
EXTENDS Naturals, Sequences

CONSTANTS
    MaxDrops,       \* how often the network or the server breaks the path
    MaxReadErrors,  \* how many netlink reads fail
    MaxMisses,      \* how many recovery attempts fail
    RereadOnError,  \* NetWatch::next reads again after a failed read
    ForgetOldFaults,\* a takeover discards the faults of the old connection
    ReturnSkipsGap, \* a network return lets the next resume start at once
    RemembersSleep  \* a sleep is kept until the network is up

VARIABLES
    net,        \* the kernel has a physical network
    moved,      \* the connection's local address is gone
    overslept,  \* the host slept while this connection carried the tunnel
    slept,      \* NetWatch::slept
    news,       \* a netlink notice waits, or a burst settles
    watchUp,    \* Network::up, the watch's last answer
    conn,       \* number of the connection that carries the tunnel
    path,       \* "good", "dead" while TCP still holds it open, or "lost"
    reported,   \* Pump::reported
    events,     \* the lifecycle channel: faults and takeovers
    sup,        \* what the supervisor does
    waiting,    \* a fault kept while the network is down, or 0
    cause,      \* the connection whose fault started this recovery, or 0
    byReturn,   \* the network's return started this recovery
    gap,        \* Ladder: the gap after the last resume still runs
    rung,       \* Ladder::rung
    drops, readErrors, misses

vars == <<net, moved, overslept, slept, news, watchUp, conn, path, reported, events, sup,
          waiting, cause, byReturn, gap, rung, drops, readErrors, misses>>

Fault(c) == [kind |-> "fault", conn |-> c]
Connected(c) == [kind |-> "connected", conn |-> c]

TypeOK ==
    /\ path \in {"good", "dead", "lost"}
    /\ sup \in {"watching", "recovering", "attempting", "answered"}
    /\ rung \in {"resume", "login"}
    /\ {net, moved, overslept, slept, news, watchUp, reported, byReturn, gap} \subseteq BOOLEAN

Init ==
    /\ net = TRUE /\ moved = FALSE /\ overslept = FALSE /\ slept = FALSE /\ news = FALSE /\ watchUp = TRUE
    /\ conn = 1 /\ path = "good" /\ reported = FALSE /\ events = <<>>
    /\ sup = "watching" /\ waiting = 0 /\ cause = 0 /\ byReturn = FALSE
    /\ gap = FALSE /\ rung = "resume"
    /\ drops = 0 /\ readErrors = 0 /\ misses = 0

(* ---- the world ---- *)

NetworkGoesDown ==
    /\ net /\ drops < MaxDrops
    /\ net' = FALSE /\ news' = TRUE /\ drops' = drops + 1
    /\ path' = IF path = "good" THEN "dead" ELSE path
    /\ UNCHANGED <<moved, overslept, slept, watchUp, conn, reported, events,
                   sup, waiting, cause, byReturn, gap, rung, readErrors, misses>>

\* A suspend, which also takes the network down. The model leaves out a suspend
\* in the microseconds between a takeover and the supervisor's answer.
HostSleeps ==
    /\ sup # "answered" /\ drops < MaxDrops
    /\ net' = FALSE /\ news' = TRUE /\ drops' = drops + 1
    /\ overslept' = TRUE /\ slept' = TRUE
    /\ path' = IF path = "good" THEN "dead" ELSE path
    /\ UNCHANGED <<moved, watchUp, conn, reported, events, sup, waiting,
                   cause, byReturn, gap, rung, readErrors, misses>>

\* The host gets its old address back and the connection works again, or it
\* gets a new address and the connection stays dead.
NetworkComesBack ==
    /\ ~net
    /\ net' = TRUE /\ news' = TRUE
    /\ \/ moved' = TRUE /\ path' = path
       \/ moved' = moved /\ path' = IF path = "dead" /\ ~moved THEN "good" ELSE path
    /\ UNCHANGED <<overslept, slept, watchUp, conn, reported, events, sup,
                   waiting, cause, byReturn, gap, rung, drops, readErrors, misses>>

\* The server stops answering on this connection, with the network up.
ServerGoesQuiet ==
    /\ net /\ path = "good" /\ drops < MaxDrops
    /\ path' = "dead" /\ drops' = drops + 1
    /\ UNCHANGED <<net, moved, overslept, slept, news, watchUp, conn, reported, events, sup,
                   waiting, cause, byReturn, gap, rung, readErrors, misses>>

(* ---- the pump ---- *)

Report ==
    /\ reported' = TRUE
    /\ events' = IF reported THEN events ELSE Append(events, Fault(conn))

\* Liveness::suspect: the connection stays in use.
PumpSuspectsPath ==
    /\ path = "dead" /\ ~reported
    /\ Report
    /\ UNCHANGED <<net, moved, overslept, slept, news, watchUp, conn, path, sup, waiting, cause,
                   byReturn, gap, rung, drops, readErrors, misses>>

\* Pump::lose: TCP gave up or the server closed the connection.
PumpLosesConnection ==
    /\ path = "dead"
    /\ path' = "lost"
    /\ Report
    /\ UNCHANGED <<net, moved, overslept, slept, news, watchUp, conn, sup, waiting, cause,
                   byReturn, gap, rung, drops, readErrors, misses>>

\* A resume finished: the new connection carries the tunnel.
PumpTakesOver ==
    /\ sup = "attempting" /\ rung = "resume" /\ net
    /\ conn' = conn + 1 /\ path' = "good" /\ moved' = FALSE
    /\ overslept' = FALSE
    /\ reported' = FALSE
    /\ events' = Append(events, Connected(conn + 1))
    /\ sup' = "answered"
    /\ UNCHANGED <<net, slept, news, watchUp, waiting, cause, byReturn, gap,
                   rung, drops, readErrors, misses>>

(* ---- the supervisor, which also polls the watch ---- *)

PollsWatch == sup \in {"watching", "recovering"}

WatchReadFails ==
    /\ PollsWatch /\ news /\ readErrors < MaxReadErrors
    /\ readErrors' = readErrors + 1
    /\ news' = RereadOnError
    /\ UNCHANGED <<net, moved, overslept, slept, watchUp, conn, path, reported, events, sup,
                   waiting, cause, byReturn, gap, rung, drops, misses>>

WatchSeesDown ==
    /\ PollsWatch /\ news /\ ~net
    /\ news' = FALSE /\ watchUp' = FALSE
    /\ slept' = (slept /\ RemembersSleep)
    /\ UNCHANGED <<net, moved, overslept, conn, path, reported, events, sup, waiting,
                   cause, byReturn, gap, rung, drops, readErrors, misses>>

\* Supervisor::run hears that the network is up.
WatchSeesUpWhileWatching ==
    /\ sup = "watching" /\ news /\ net
    /\ news' = FALSE /\ watchUp' = TRUE /\ waiting' = 0 /\ slept' = FALSE
    /\ IF waiting # 0 \/ moved \/ slept
         THEN /\ sup' = "recovering" /\ byReturn' = TRUE
              /\ cause' = conn
              /\ gap' = (gap /\ ~ReturnSkipsGap)
         ELSE UNCHANGED <<sup, byReturn, cause, gap>>
    /\ UNCHANGED <<net, moved, overslept, conn, path, reported, events, rung,
                   drops, readErrors, misses>>

\* recover hears it between two attempts.
WatchSeesUpWhileRecovering ==
    /\ sup = "recovering" /\ news /\ net
    /\ news' = FALSE /\ watchUp' = TRUE /\ gap' = FALSE /\ slept' = FALSE
    /\ UNCHANGED <<net, moved, overslept, conn, path, reported, events, sup, waiting,
                   cause, byReturn, rung, drops, readErrors, misses>>

SupervisorTakesEvent ==
    /\ sup = "watching" /\ events # <<>>
    /\ events' = Tail(events)
    /\ LET e == Head(events) IN
         IF e.kind = "connected" THEN UNCHANGED <<sup, waiting, cause, byReturn>>
         ELSE IF ~watchUp
           THEN waiting' = e.conn /\ UNCHANGED <<sup, cause, byReturn>>
           ELSE /\ sup' = "recovering" /\ cause' = e.conn /\ byReturn' = FALSE
                /\ UNCHANGED waiting
    /\ UNCHANGED <<net, moved, overslept, slept, news, watchUp, conn, path, reported, gap, rung,
                   drops, readErrors, misses>>

GapPasses ==
    /\ sup = "recovering" /\ watchUp /\ gap
    /\ gap' = FALSE /\ byReturn' = FALSE
    /\ UNCHANGED <<net, moved, overslept, slept, news, watchUp, conn, path, reported, events,
                   sup, waiting, cause, rung, drops, readErrors, misses>>

SupervisorStartsAttempt ==
    /\ sup = "recovering" /\ watchUp /\ ~gap
    /\ sup' = "attempting" /\ gap' = TRUE /\ byReturn' = FALSE
    /\ UNCHANGED <<net, moved, overslept, slept, news, watchUp, conn, path, reported, events,
                   waiting, cause, rung, drops, readErrors, misses>>

AttemptFails ==
    /\ sup = "attempting" /\ (~net \/ misses < MaxMisses)
    /\ sup' = "recovering"
    /\ misses' = IF net THEN misses + 1 ELSE misses
    /\ UNCHANGED <<net, moved, overslept, slept, news, watchUp, conn, path, reported, events,
                   waiting, cause, byReturn, gap, rung, drops, readErrors>>

\* The server refuses the resume, so the next attempt is a login.
ServerRefusesResume ==
    /\ sup = "attempting" /\ rung = "resume" /\ net /\ misses < MaxMisses
    /\ sup' = "recovering" /\ rung' = "login" /\ misses' = misses + 1
    /\ UNCHANGED <<net, moved, overslept, slept, news, watchUp, conn, path, reported, events,
                   waiting, cause, byReturn, gap, drops, readErrors>>

\* Every recovery ends with a new watch, which reads the network first.
NewWatch == watchUp' = net /\ news' = FALSE /\ slept' = FALSE

AfterConnected(q) ==
    LET last == CHOOSE i \in 1..Len(q) :
                  /\ q[i].kind = "connected"
                  /\ \A j \in (i+1)..Len(q) : q[j].kind # "connected"
    IN SubSeq(q, last + 1, Len(q))

SupervisorHearsResumed ==
    /\ sup = "answered"
    /\ sup' = "watching" /\ cause' = 0
    /\ events' = IF ForgetOldFaults THEN AfterConnected(events) ELSE events
    /\ NewWatch
    /\ UNCHANGED <<net, moved, overslept, conn, path, reported, waiting, byReturn, gap,
                   rung, drops, readErrors, misses>>

\* A login brings a new backend with its own pump and channel.
LoginWorks ==
    /\ sup = "attempting" /\ rung = "login" /\ net
    /\ conn' = conn + 1 /\ path' = "good" /\ moved' = FALSE
    /\ overslept' = FALSE /\ reported' = FALSE /\ events' = <<>>
    /\ sup' = "watching" /\ cause' = 0 /\ rung' = "resume"
    /\ NewWatch
    /\ UNCHANGED <<net, waiting, byReturn, gap, drops, readErrors, misses>>

Next ==
    \/ NetworkGoesDown
    \/ HostSleeps
    \/ NetworkComesBack
    \/ ServerGoesQuiet
    \/ PumpSuspectsPath
    \/ PumpLosesConnection
    \/ PumpTakesOver
    \/ WatchReadFails
    \/ WatchSeesDown
    \/ WatchSeesUpWhileWatching
    \/ WatchSeesUpWhileRecovering
    \/ SupervisorTakesEvent
    \/ GapPasses
    \/ SupervisorStartsAttempt
    \/ AttemptFails
    \/ ServerRefusesResume
    \/ SupervisorHearsResumed
    \/ LoginWorks

Fairness ==
    /\ WF_vars(NetworkComesBack)
    /\ WF_vars(PumpSuspectsPath)
    /\ WF_vars(PumpTakesOver)
    /\ WF_vars(WatchSeesDown)
    /\ WF_vars(WatchSeesUpWhileWatching)
    /\ WF_vars(WatchSeesUpWhileRecovering)
    /\ WF_vars(SupervisorTakesEvent)
    /\ WF_vars(GapPasses)
    /\ WF_vars(SupervisorStartsAttempt)
    /\ WF_vars(AttemptFails)
    /\ WF_vars(SupervisorHearsResumed)
    /\ WF_vars(LoginWorks)

Spec == Init /\ [][Next]_vars /\ Fairness

(* ---- properties ---- *)

\* A reported fault is always in the channel, kept, or being worked on.
FaultIsNeverLost ==
    (reported /\ path # "good" /\ sup = "watching") =>
        \/ waiting # 0
        \/ \E i \in 1..Len(events) : events[i].kind = "fault"

\* With no news left to read, the watch agrees with the kernel.
WatchNeverSticks == (net /\ ~news) => watchUp

\* Every recovery works on the connection that carries the tunnel now.
NoNeedlessRecovery == sup \in {"recovering", "attempting"} => cause = conn

\* A recovery that the network's return starts has no gap to wait for.
ReturnStartsAtOnce == (sup = "recovering" /\ byReturn) => ~gap

\* A connection that slept is replaced as soon as the network is back, before
\* the user's first packet has to find out that it is dead.
SleepIsNeverForgotten ==
    (sup = "watching" /\ watchUp /\ ~news) => ~overslept

\* However it breaks, the tunnel carries traffic again.
TunnelComesBack == []<>(path = "good")
=============================================================================
