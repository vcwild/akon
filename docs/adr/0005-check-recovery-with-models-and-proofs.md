# ADR 0005: Check recovery with TLA+ models and a Lean proof

* Status: Accepted
* Deciders: akon maintainers
* Date: 2026-12-22
* Related: ADR 0004 (secrets in the supervisor's memory)

## Context

The supervisor, the data-plane pump and the network watch run at the same time, and a
user can run `akon vpn` commands at any moment. Several bugs needed a rare order of
steps: a failed read of the network during a roam, a second `akon vpn on` during a
connect, a fault that arrived during a recovery. Unit tests and the namespace scenarios
passed with all of these bugs in place.

## Decision

The order of steps is checked with models, and the models are tied to the real code.

- Two TLA+ models in `verification/tla/` cover recovery and overlapping commands. Each
  guard in the code has a switch in the model. A run without the guard must fail.
- A Lean model in `verification/lean/` proves the retry rules of the recovery ladder for
  every sequence of calls. It prints traces, and a Rust test replays them through the
  real ladder.
- Each bug that a model finds gets a test on the real code. Random stories drive the
  real supervisor and pump against the in-memory server.
- CI runs the models, the proofs and the namespace scenarios on each pull request.

## Considered options

1. **TLA+ and Lean with tests on the real code** (chosen). TLC tries every order within
   a bound, in seconds. Lean covers sequences of any length.
2. **Only random tests on the real code.** They need no second description of the code.
   They reach a rare order by luck, and a pass says little about the orders they missed.
3. **`loom` or `shuttle`.** They run the real code, but they replace the runtime, and
   akon depends on tokio's network, signal and process types.

## Consequences

- A change to the covered functions needs a matching change to a model. The skill
  `.claude/skills/verify-recovery/SKILL.md` lists these functions and the steps.
- The models need Java and Python, and the proofs need Lean. `cargo test` needs none of
  them.
- A pass covers the model within its bounds. The code can still differ from the model,
  so the tests on the real code stay necessary.
