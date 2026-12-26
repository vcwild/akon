//! The recovery ladder: when akon resumes the session, when it logs in again,
//! and when it gives up.
//!
//! Recovery has two rungs. A resume opens a new connection for the same
//! session. A login is needed only when the server refuses the resume. The
//! ladder spaces attempts so akon never floods the server, and stops after
//! [`MAX_FAILURES`] failed attempts in a row.
//!
//! The ladder is pure: the caller passes the time and the jitter, so tests can
//! drive it without waiting.

use std::time::{Duration, Instant};

/// The minimum gaps between the starts of resume attempts. The first attempt
/// starts at once, and the last gap repeats.
const RESUME_GAPS: [Duration; 6] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
    Duration::from_secs(30),
];

/// How far a gap may move either way, so many clients do not retry in step.
const JITTER: f64 = 0.2;

/// The resume gaps start again from the first after this long with no attempt.
const QUIET_RESET: Duration = Duration::from_secs(300);

/// The minimum gap between the starts of two logins. After it, the
/// server's 15 to 30 s "no favorites" window has passed, and there is usually a
/// new TOTP code. akon still checks the code before each login. The gap doubles after each login, also one
/// that worked, so a session that keeps dying does not log in every 35 s.
const LOGIN_GAP: Duration = Duration::from_secs(35);

/// The largest gap between logins.
const LOGIN_GAP_MAX: Duration = Duration::from_secs(300);

/// The login gaps start again from the first after this long with no login.
/// It must be at least 710 s. Then the quiet time pays for the short first
/// gaps, and the long-term limit stays at one login per [`LOGIN_GAP_MAX`]. See
/// `login_rate_long_term` in `verification/lean/Ladder.lean`.
const LOGIN_QUIET: Duration = Duration::from_secs(900);

/// akon stops after this many failed attempts in a row.
pub const MAX_FAILURES: u32 = 15;

/// One kind of recovery attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rung {
    /// Resume the session over a new connection.
    Resume,
    /// Log in again, which starts a new session.
    Login,
}

/// What the supervisor should do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Start an attempt on this rung now.
    Attempt(Rung),
    /// Wait this long, then ask again.
    Wait(Duration),
    /// Give up: too many attempts failed in a row.
    Stop,
}

/// The state of recovery for one supervisor.
#[derive(Debug, Clone)]
pub struct Ladder {
    rung: Rung,
    /// Resume attempts since the gaps last started again.
    resumes: usize,
    last_resume: Option<Instant>,
    /// The next resume skips its gap.
    resume_now: bool,
    /// The gap between the last login and the next one.
    login_gap: Duration,
    last_login: Instant,
    failures: u32,
}

impl Ladder {
    /// A ladder for a supervisor whose last login started at `login_at`.
    pub fn new(login_at: Instant) -> Self {
        Self {
            rung: Rung::Resume,
            resumes: 0,
            last_resume: None,
            resume_now: false,
            login_gap: LOGIN_GAP,
            last_login: login_at,
            failures: 0,
        }
    }

    /// The step to take at `now`. `jitter` is a random value from -1 to 1
    /// that moves a resume gap by up to 20% either way.
    pub fn next(&mut self, now: Instant, jitter: f64) -> Step {
        if self.failures >= MAX_FAILURES {
            return Step::Stop;
        }
        let ready_at = match self.rung {
            Rung::Resume => self.resume_ready_at(now, jitter),
            Rung::Login => Some(self.last_login + self.login_gap),
        };
        match ready_at {
            Some(at) if at > now => Step::Wait(at - now),
            _ => Step::Attempt(self.rung),
        }
    }

    /// When the next resume may start, or `None` for at once.
    fn resume_ready_at(&mut self, now: Instant, jitter: f64) -> Option<Instant> {
        let last = self.last_resume?;
        if now.saturating_duration_since(last) >= QUIET_RESET {
            self.resumes = 0;
            return None;
        }
        if self.resume_now {
            return None;
        }
        let gap = RESUME_GAPS[(self.resumes.max(1) - 1).min(RESUME_GAPS.len() - 1)];
        Some(last + gap.mul_f64(1.0 + JITTER * jitter.clamp(-1.0, 1.0)))
    }

    /// Record that an attempt on `rung` started at `now`. Every attempt counts
    /// toward the gaps, whatever its result.
    pub fn started(&mut self, rung: Rung, now: Instant) {
        match rung {
            Rung::Resume => {
                self.resumes += 1;
                self.last_resume = Some(now);
                self.resume_now = false;
            }
            Rung::Login => {
                let gap = if now.saturating_duration_since(self.last_login) >= LOGIN_QUIET {
                    LOGIN_GAP
                } else {
                    self.login_gap
                };
                self.login_gap = (gap * 2).min(LOGIN_GAP_MAX);
                self.last_login = now;
            }
        }
    }

    /// The tunnel carries traffic again: the failure count resets, and the next
    /// recovery starts with a resume. The gaps stay, since the tunnel may die
    /// again at once.
    pub fn succeeded(&mut self) {
        self.failures = 0;
        self.rung = Rung::Resume;
    }

    /// An attempt failed.
    pub fn failed(&mut self) {
        self.failures += 1;
    }

    /// The server refused a resume, so the session is gone: the attempt
    /// failed, and recovery moves to logins.
    pub fn refused(&mut self) {
        self.failures += 1;
        self.rung = Rung::Login;
    }

    /// The session cannot carry on in place, though nothing failed: recovery
    /// moves to logins.
    pub fn needs_login(&mut self) {
        self.rung = Rung::Login;
    }

    /// The physical network came back: the next resume may go at once, and the
    /// failure count starts again. On a network that comes and goes, each return
    /// costs an attempt, so akon would stop within minutes. The gaps between
    /// logins stay, since they spare the login server. A stop stays a stop.
    pub fn network_back(&mut self) {
        self.resume_now = true;
        if self.failures < MAX_FAILURES {
            self.failures = 0;
        }
    }

    /// The host slept for `slept`, which [`Instant`] does not count. The gaps are
    /// about real time, at the server and for a TOTP code, so they count it.
    pub fn slept(&mut self, slept: Duration) {
        for at in std::iter::once(&mut self.last_login).chain(&mut self.last_resume) {
            *at = at.checked_sub(slept).unwrap_or(*at);
        }
    }

    /// The user asked for an attempt now: the next resume skips its gap, and
    /// the gap before a login drops back to its minimum.
    pub fn hurry(&mut self) {
        self.resume_now = true;
        self.login_gap = LOGIN_GAP;
    }

    /// Failed attempts in a row.
    pub fn failures(&self) -> u32 {
        self.failures
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: fn(u64) -> Duration = Duration::from_secs;

    #[test]
    fn the_first_resume_starts_at_once() {
        let t0 = Instant::now();
        let mut ladder = Ladder::new(t0);

        assert_eq!(ladder.next(t0, 0.0), Step::Attempt(Rung::Resume));
    }

    #[test]
    fn resume_gaps_double_up_to_30_s() {
        let t0 = Instant::now();
        let mut ladder = Ladder::new(t0);
        let mut now = t0;
        let mut gaps = Vec::new();
        for _ in 0..8 {
            ladder.started(Rung::Resume, now);
            ladder.failed();
            match ladder.next(now, 0.0) {
                Step::Wait(gap) => {
                    gaps.push(gap.as_secs());
                    now += gap;
                }
                other => panic!("expected a wait, got {other:?}"),
            }
            assert_eq!(ladder.next(now, 0.0), Step::Attempt(Rung::Resume));
        }

        assert_eq!(gaps, [1, 2, 4, 8, 16, 30, 30, 30]);
    }

    #[test]
    fn a_network_return_starts_the_failure_count_again() {
        let mut ladder = Ladder::new(Instant::now());
        for _ in 1..MAX_FAILURES {
            ladder.failed();
        }
        ladder.network_back();
        assert_eq!(ladder.failures(), 0);

        for _ in 0..MAX_FAILURES {
            ladder.failed();
        }
        ladder.network_back();
        assert_eq!(ladder.next(Instant::now(), 0.0), Step::Stop);
    }

    #[test]
    fn jitter_moves_a_gap_by_up_to_20_percent() {
        let t0 = Instant::now();
        let mut ladder = Ladder::new(t0);
        for _ in 0..4 {
            ladder.started(Rung::Resume, t0);
        }

        assert_eq!(
            ladder.next(t0, 1.0),
            Step::Wait(Duration::from_millis(9600))
        );
        assert_eq!(
            ladder.next(t0, -1.0),
            Step::Wait(Duration::from_millis(6400))
        );
    }

    #[test]
    fn successful_resumes_still_count_toward_the_gaps() {
        let t0 = Instant::now();
        let mut ladder = Ladder::new(t0);
        ladder.started(Rung::Resume, t0);
        ladder.succeeded();
        ladder.started(Rung::Resume, t0 + S(1));
        ladder.succeeded();

        assert_eq!(ladder.next(t0 + S(1), 0.0), Step::Wait(S(2)));
    }

    #[test]
    fn the_gaps_start_again_after_5_quiet_minutes() {
        let t0 = Instant::now();
        let mut ladder = Ladder::new(t0);
        for _ in 0..6 {
            ladder.started(Rung::Resume, t0);
        }

        assert_eq!(ladder.next(t0 + S(300), 0.0), Step::Attempt(Rung::Resume));
        ladder.started(Rung::Resume, t0 + S(300));
        assert_eq!(ladder.next(t0 + S(300), 0.0), Step::Wait(S(1)));
    }

    #[test]
    fn the_gaps_start_again_after_5_quiet_minutes_with_a_nudge() {
        let nudges: [fn(&mut Ladder); 2] = [Ladder::network_back, Ladder::hurry];
        for nudge in nudges {
            let t0 = Instant::now();
            let mut ladder = Ladder::new(t0);
            for _ in 0..6 {
                ladder.started(Rung::Resume, t0);
                ladder.failed();
            }

            nudge(&mut ladder);

            assert_eq!(ladder.next(t0 + S(300), 0.0), Step::Attempt(Rung::Resume));
            ladder.started(Rung::Resume, t0 + S(300));
            ladder.failed();
            assert_eq!(ladder.next(t0 + S(300), 0.0), Step::Wait(S(1)));
        }
    }

    #[test]
    fn a_nudge_skips_one_gap_only() {
        let t0 = Instant::now();
        let mut ladder = Ladder::new(t0);
        ladder.started(Rung::Resume, t0);
        ladder.failed();
        ladder.network_back();
        assert_eq!(ladder.next(t0, 0.0), Step::Attempt(Rung::Resume));

        ladder.started(Rung::Resume, t0);
        ladder.failed();

        assert_eq!(ladder.next(t0, 0.0), Step::Wait(S(2)));
    }

    #[test]
    fn a_refused_resume_moves_to_a_login_35_s_after_the_last_one() {
        let t0 = Instant::now();
        let mut ladder = Ladder::new(t0);
        ladder.started(Rung::Resume, t0 + S(10));
        ladder.refused();

        assert_eq!(ladder.next(t0 + S(10), 0.0), Step::Wait(S(25)));
        assert_eq!(ladder.next(t0 + S(35), 0.0), Step::Attempt(Rung::Login));
    }

    #[test]
    fn login_gaps_double_up_to_5_minutes() {
        let t0 = Instant::now();
        let mut ladder = Ladder::new(t0);
        ladder.needs_login();
        let mut now = t0;
        let mut gaps = Vec::new();
        for _ in 0..5 {
            if let Step::Wait(gap) = ladder.next(now, 0.0) {
                now += gap;
            }
            ladder.started(Rung::Login, now);
            ladder.failed();
            if let Step::Wait(gap) = ladder.next(now, 0.0) {
                gaps.push(gap.as_secs());
            }
        }

        assert_eq!(gaps, [70, 140, 280, 300, 300]);
    }

    #[test]
    fn a_session_that_keeps_dying_logs_in_every_5_minutes() {
        let t0 = Instant::now();
        let mut ladder = Ladder::new(t0);
        let mut now = t0;
        let mut logins = Vec::new();
        while logins.len() < 7 {
            match ladder.next(now, 0.0) {
                Step::Wait(gap) => now += gap,
                Step::Attempt(Rung::Resume) => {
                    ladder.started(Rung::Resume, now);
                    ladder.refused();
                }
                Step::Attempt(Rung::Login) => {
                    ladder.started(Rung::Login, now);
                    ladder.succeeded();
                    logins.push(now);
                }
                Step::Stop => panic!("each login worked"),
            }
        }

        let gaps: Vec<u64> = logins.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect();
        assert_eq!(gaps, [70, 140, 280, 300, 300, 300]);
    }

    #[test]
    fn the_login_gaps_start_again_after_15_minutes_with_no_login() {
        let t0 = Instant::now();
        let after_a_login_at = |second: Duration| {
            let mut ladder = Ladder::new(t0);
            ladder.needs_login();
            ladder.started(Rung::Login, t0 + S(35));
            ladder.started(Rung::Login, t0 + S(35) + second);
            ladder.next(t0 + S(35) + second, 0.0)
        };

        assert_eq!(after_a_login_at(S(899)), Step::Wait(S(140)));
        assert_eq!(after_a_login_at(S(900)), Step::Wait(S(70)));
    }

    #[test]
    fn a_sleep_counts_toward_every_gap() {
        let t0 = Instant::now();
        let mut ladder = Ladder::new(t0);
        // Three short days at the desk, each with a login: the gap is 280 s.
        ladder.needs_login();
        for _ in 0..3 {
            ladder.started(Rung::Login, t0);
        }
        assert_eq!(ladder.next(t0 + S(60), 0.0), Step::Wait(S(220)));

        ladder.slept(S(2 * 3600));

        assert_eq!(ladder.next(t0 + S(60), 0.0), Step::Attempt(Rung::Login));
    }

    #[test]
    fn a_success_resets_the_failures_and_returns_to_resumes() {
        let t0 = Instant::now();
        let mut ladder = Ladder::new(t0);
        ladder.refused();
        ladder.started(Rung::Login, t0 + S(35));
        ladder.succeeded();

        assert_eq!(ladder.failures(), 0);
        assert_eq!(ladder.next(t0 + S(36), 0.0), Step::Attempt(Rung::Resume));
    }

    #[test]
    fn fifteen_failures_in_a_row_stop_recovery() {
        let t0 = Instant::now();
        let mut ladder = Ladder::new(t0);
        for _ in 0..MAX_FAILURES - 1 {
            ladder.failed();
        }
        assert_ne!(ladder.next(t0 + S(3600), 0.0), Step::Stop);

        ladder.failed();

        assert_eq!(ladder.next(t0 + S(3600), 0.0), Step::Stop);
    }

    #[test]
    fn a_resume_goes_at_once_when_the_network_comes_back() {
        let t0 = Instant::now();
        let mut ladder = Ladder::new(t0);
        for at in 0..4 {
            ladder.started(Rung::Resume, t0 + S(at));
            ladder.failed();
        }
        assert!(matches!(ladder.next(t0 + S(4), 0.0), Step::Wait(_)));

        ladder.network_back();

        assert_eq!(ladder.next(t0 + S(4), 0.0), Step::Attempt(Rung::Resume));
    }

    #[test]
    fn the_login_gap_holds_when_the_network_comes_back() {
        let t0 = Instant::now();
        let mut ladder = Ladder::new(t0);
        ladder.refused();

        ladder.network_back();

        assert_eq!(ladder.next(t0 + S(1), 0.0), Step::Wait(S(34)));
    }

    #[test]
    fn a_hurry_skips_the_resume_gap_and_shortens_the_login_gap() {
        let t0 = Instant::now();
        let mut ladder = Ladder::new(t0);
        ladder.started(Rung::Resume, t0);
        ladder.failed();
        ladder.hurry();
        assert_eq!(ladder.next(t0, 0.0), Step::Attempt(Rung::Resume));

        ladder.refused();
        ladder.started(Rung::Login, t0 + S(35));
        ladder.failed();
        assert_eq!(ladder.next(t0 + S(36), 0.0), Step::Wait(S(69)));
        ladder.hurry();

        assert_eq!(ladder.next(t0 + S(36), 0.0), Step::Wait(S(34)));
    }
}
