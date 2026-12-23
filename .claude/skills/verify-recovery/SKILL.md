---
name: verify-recovery
version: 1.0.0
description: Use when you change akon's supervisor, recovery ladder, network watch, data-plane pump, lock, or vpn on/off. Runs the TLA+ models, Lean proofs and their tests. Do NOT use for the F5 parsers.
metadata:
    author: Victor Wildner <dev@vcwild.com>
    tags: [verification, tla, lean, concurrency]
---

# Verify the recovery of the tunnel

## Purpose

akon promises that a broken tunnel comes back by itself, and that one akon at a time
is in charge of the host. The parts that keep this promise run at the same time, and
the bad orders are too rare for a normal test. Two TLA+ models check every order of
their steps. A Lean proof checks the retry rules for every sequence of calls.

## Prerequisites

- Java 11 or later and Python 3.9 or later. The runner downloads TLC 1.7.4 once and
  checks its checksum. `TLA2TOOLS=/path/to/tla2tools.jar` uses your own copy.
- Lean, in the version that `verification/lean/lean-toolchain` names. `LEAN=/path/to/lean`
  names the binary when it is not on the `PATH`.
- For the namespace tests: Linux with `unshare`, `ip`, `nft`, `nsenter` and `ss`.

## Does my change need this?

List the covered files that changed since the sync commit, which is `v3.0.0`:

```bash
git diff --stat v3.0.0 -- akon-core/src/vpn/f5/backend.rs \
  akon-core/src/vpn/f5/netwatch.rs akon-core/src/vpn/recovery.rs \
  src/cli/vpn.rs src/cli/lock.rs src/cli/supervision.rs
```

| Check | Covers |
| --- | --- |
| `verification/tla/Recovery.tla` | `Pump::run`, `Pump::report`, `Pump::lose`, `Pump::end` in `backend.rs`; `NetWatch::next`, `NetWatch::read_now`, `Evaluator::settle` in `netwatch.rs`; `Supervisor::run`, `recover`, `try_resume`, `try_login`, `forget_old_faults` in `src/cli/vpn.rs` |
| `verification/tla/OneSupervisor.tla` | `run_vpn_on`, `run_vpn_on_native`, `take_charge`, `clean_up_after_crash`, `find_session`, `stop_recorded_session` in `src/cli/vpn.rs`; `lock.rs`; `is_akon` in `supervision.rs` |
| `verification/lean/Ladder.lean` | all of `Ladder` in `recovery.rs` |

A change to other functions, to log text or to output needs none of this. A new `await`,
a new `select!` branch, a new channel or a new step on the state file does.

## Run it

1. Check the models. It takes a few seconds.

   ```bash
   python3 verification/check.py --verbose
   ```

   Every line starts with `ok`. The first line of each model is the code as it is, and it
   must pass. Each other line takes one guard out, and it must break the named rule.

2. Check the proofs and the traces.

   ```bash
   verification/lean/check.sh
   ```

3. Run the tests that hold the real code to the models.

   ```bash
   cargo test --features test-actors --bin akon
   cargo test -p akon-core --features test-actors --lib vpn::
   cargo test -p akon-core --test ladder_conformance_tests
   ```

   `any_order_of_faults_roams_and_sleeps_ends_with_a_working_tunnel` runs the real
   supervisor through 40 random stories. After a change to the supervisor, run more:
   `AKON_TEST_SEEDS=1000..1200 cargo test --features test-actors --bin akon any_order`.
   A failure prints its seed.

4. Run the real binary against the test server. CI runs this too, in the `recovery` job.

   ```bash
   cargo build --workspace --features test-actors --bins
   AKON_RUN_TUN_TESTS=1 cargo test --features test-actors --test recovery_netns_tests
   ```

Read every TLA+ result with the `/statechart` skill. It tells each violation as its
shortest path.

## What each rule guards

| Rule | Harm when it breaks | Guard in the code | Test on the code |
| --- | --- | --- | --- |
| `WatchNeverSticks` | akon waits for ever for a network that is back | `read_now` repeats a failed read or pin | `a_failed_read_is_repeated_until_the_network_shows_up` |
| `SleepIsNeverForgotten` | the first packets after a wake go into a dead tunnel | `NetWatch::slept` | `a_sleep_is_kept_until_the_network_is_back` |
| `ReturnStartsAtOnce` | up to 30 s without the tunnel after a roam | `ladder.network_back()` in `Supervisor::run` | `a_network_return_resumes_at_once_after_many_recoveries` |
| `NoNeedlessRecovery` | a good connection is replaced again | `forget_old_faults` | `a_fault_of_the_replaced_connection_starts_no_second_recovery` |
| `FaultIsNeverLost`, `TunnelComesBack` | the tunnel stays dead | `Pump::reported`, `waiting` in `Supervisor::run` | `a_fault_of_the_new_connection_is_kept` |
| `OneSupervisor` | two akons take the session from each other | `take_charge` | `two_vpn_on_at_once_leave_one_supervisor` |
| `OffEndsTheSession` | the VPN comes up after `akon vpn off` | `find_session` asks the lock first | `vpn_off_stops_an_akon_that_still_connects` |
| `RunningIsComplete` | `akon vpn off` removes a new session's routes | the lock in `stop_recorded_session` | `cleaning_up_leaves_a_new_akon_alone` |
| `NothingLeftBehind` | the host keeps akon's route and `rp_filter` for good | `clean_up_after_crash`, with the lock held | `vpn_on_after_a_crash_undoes_what_the_dead_akon_left` |

## A real bug or a model error?

1. Take the shortest path and find the code for each step. The action names and their
   comments name the functions.
2. If one step cannot happen in the code, the model is wrong. Correct the model.
3. If every step can happen, write it as a test on the real code. Use `supervisor_tests`
   in `src/cli/vpn.rs`, the tests in `netwatch.rs`, or a scenario in
   `test-support/recovery_netns.py`.
4. When the test fails, the bug is real. Fix the code and keep the test.

Keep the rule as it is. A rule that is made weaker until it passes checks nothing.

## Update it after an intended change

1. Change the model to match the new code. One action is one step between two awaits.
2. For a new guard, add a `CONSTANT` switch and a file in `verification/tla/broken/`. Its
   first line is `\* breaks: <rule>`.
3. For the ladder, change `Ladder.lean`, then run `verification/lean/check.sh --update`.
4. Run all four steps above.
5. Read the diff of the covered functions once more. When the models describe them, set
   the commit in "Does my change need this?" to the one you checked. Pull requests are
   squashed, so name a commit on `main` or a release tag.

## Limitations

- TLC checks up to 3 breaks of the path, 1 failed read and 2 failed attempts, or 3
  `vpn on` commands and 1 `vpn off`. A bug that needs more stays unseen.
- Time is an order of steps in the models. The Lean proof covers the lengths of the
  retry gaps. The namespace tests measure seconds.
- The Lean model counts real time. `Ladder::slept` moves the ladder's times back by the
  length of a sleep, and only unit tests cover it.
- The models leave out DNS, the TLS and PPP bytes, a suspend in the microseconds between
  a takeover and the supervisor's answer, and an akon 2 that runs without the lock.

## Troubleshooting

| Error | Cause | Solution |
| --- | --- | --- |
| `FAIL <name>: pass, expected <rule>` | the rule can no longer fail | check that the switch still removes the guard |
| `FAIL <name>: error` | TLC could not read the model | run with `--verbose` and read the line number |
| `the committed traces are stale` | the model changed | run `verification/lean/check.sh --update` |
| `ladder_conformance_tests` fails | the ladder and the model differ | decide which one is right, then change the other |
| `unshare: Operation not permitted` | the host blocks user namespaces | use the `recovery` job in CI |
