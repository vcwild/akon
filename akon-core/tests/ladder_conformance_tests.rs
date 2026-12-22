//! Replays call sequences from the Lean model of the recovery ladder through
//! the real one.
//!
//! `verification/lean/Ladder.lean` proves the retry rules for the model. This
//! test ties the proofs to the Rust code: both must give the same answers. To
//! change a rule, change the model too and run
//! `verification/lean/check.sh --update`.

use akon_core::vpn::recovery::{Ladder, Rung, Step};
use serde::Deserialize;
use std::time::{Duration, Instant};

const TRACES: &str = include_str!("fixtures/ladder_traces.jsonl");

/// The model rounds waits to whole milliseconds, and Rust uses floats for the
/// jitter.
const ROUNDING: Duration = Duration::from_millis(1);

/// One call on the ladder. Times are milliseconds since the ladder's start.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Call {
    /// The time, the jitter in permille, and the model's answer.
    Next(u64, i32, Answer),
    Started(Attempt, u64),
    Failed,
    Refused,
    NeedsLogin,
    Succeeded,
    NetworkBack,
    Hurry,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Attempt {
    Resume,
    Login,
}

impl From<Attempt> for Rung {
    fn from(attempt: Attempt) -> Self {
        match attempt {
            Attempt::Resume => Rung::Resume,
            Attempt::Login => Rung::Login,
        }
    }
}

/// What the model says `next` returns.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Answer {
    Resume,
    Login,
    Wait(u64),
    Stop,
}

impl Answer {
    fn matches(self, step: Step) -> bool {
        match (self, step) {
            (Answer::Resume, Step::Attempt(Rung::Resume))
            | (Answer::Login, Step::Attempt(Rung::Login))
            | (Answer::Stop, Step::Stop) => true,
            (Answer::Wait(ms), Step::Wait(gap)) => {
                let ms = Duration::from_millis(ms);
                ms.max(gap) - ms.min(gap) <= ROUNDING
            }
            _ => false,
        }
    }
}

fn traces() -> Vec<Vec<Call>> {
    TRACES
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn the_ladder_answers_like_the_proved_model() {
    let t0 = Instant::now();
    let at = |ms| t0 + Duration::from_millis(ms);

    for (trace, calls) in traces().iter().enumerate() {
        let mut ladder = Ladder::new(t0);
        for (i, call) in calls.iter().enumerate() {
            match *call {
                Call::Next(now, jitter, answer) => {
                    let step = ladder.next(at(now), f64::from(jitter) / 1000.0);
                    assert!(
                        answer.matches(step),
                        "line {}, call {i}: the model says {answer:?}, the ladder says {step:?}\n\
                         calls so far: {:?}",
                        trace + 1,
                        &calls[..=i],
                    );
                }
                Call::Started(attempt, now) => ladder.started(attempt.into(), at(now)),
                Call::Failed => ladder.failed(),
                Call::Refused => ladder.refused(),
                Call::NeedsLogin => ladder.needs_login(),
                Call::Succeeded => ladder.succeeded(),
                Call::NetworkBack => ladder.network_back(),
                Call::Hurry => ladder.hurry(),
            }
        }
    }
}

/// A fixture that lost its traces would let the test above pass with nothing
/// checked.
#[test]
fn the_traces_reach_every_answer() {
    let traces = traces();
    let count = |wanted: fn(&Answer) -> bool| {
        traces
            .iter()
            .flatten()
            .filter(|call| matches!(call, Call::Next(_, _, answer) if wanted(answer)))
            .count()
    };

    assert!(traces.len() >= 200);
    assert!(count(|a| matches!(a, Answer::Resume)) >= 100);
    assert!(count(|a| matches!(a, Answer::Login)) >= 100);
    assert!(count(|a| matches!(a, Answer::Wait(_))) >= 100);
    assert!(count(|a| matches!(a, Answer::Stop)) >= 10);
}
