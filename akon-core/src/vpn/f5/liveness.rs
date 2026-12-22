//! Timers that catch a tunnel connection that stopped carrying traffic while
//! TCP still holds it open. Per packet they cost one counter update and two
//! flag checks.
//!
//! - **Unacknowledged data.** Once a frame is sent, the pump reads the
//!   socket's TCP state once a second until the server has acknowledged
//!   everything. Data that waits [`ACK_STALL`] for an acknowledgement makes the
//!   path suspect.
//! - **Silence.** The server polls the client at a fixed interval, 30 s for F5.
//!   Nothing received for twice that interval plus [`SILENCE_MARGIN`] makes the
//!   path suspect. The check arms once two polls have shown the interval.
//!
//! Neither timer sends anything to the server.

use crate::vpn::transport::{SendState, SendWatch};
use std::pin::Pin;
use std::time::Duration;
use tokio::time::{Instant, Sleep};

/// How often to read the TCP state while sent data is unacknowledged.
pub(crate) const ACK_CHECK: Duration = Duration::from_secs(1);

/// How long sent data may wait for an acknowledgement.
pub(crate) const ACK_STALL: Duration = Duration::from_secs(3);

/// The longest clock tick of a kernel. The time since the last acknowledgement
/// comes in whole ticks, so it can be off by one.
const KERNEL_TICK: Duration = Duration::from_millis(10);

/// How often to look at the received-byte counter.
pub(crate) const SILENCE_CHECK: Duration = Duration::from_secs(5);

/// Added to twice the poll interval to give the silence limit.
pub(crate) const SILENCE_MARGIN: Duration = Duration::from_secs(5);

/// Polls closer together than this do not count as the interval.
const POLL_FLOOR: Duration = Duration::from_secs(5);

/// What made the path suspect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Suspicion {
    /// Sent data waited this long for an acknowledgement.
    Unacknowledged(Duration),
    /// Nothing arrived for this long.
    Silent(Duration),
}

/// What a check of the TCP state found.
#[derive(Debug, PartialEq, Eq)]
enum AckCheck {
    /// Everything sent is acknowledged. Wait for the next send.
    Idle,
    /// Data is waiting, but not for long yet. Check again at this time.
    Again(Instant),
    /// Data waited too long.
    Stalled(Duration),
}

/// Tracks how long sent data has waited for an acknowledgement.
#[derive(Debug, Default)]
struct AckWatch {
    wait: Option<Wait>,
}

/// A stretch of unacknowledged data.
#[derive(Debug)]
struct Wait {
    /// Since when the waiting data has gone without an acknowledgement, at the
    /// latest: the first send, or the check that last saw one arrive.
    since: Instant,
    /// The last check, or the first send before any check.
    checked: Instant,
}

impl AckWatch {
    fn armed(&self) -> bool {
        self.wait.is_some()
    }

    /// Start a stretch at `now`. Returns the time of the first check.
    fn arm(&mut self, now: Instant) -> Instant {
        self.wait = Some(Wait {
            since: now,
            checked: now,
        });
        now + ACK_CHECK
    }

    fn disarm(&mut self) {
        self.wait = None;
    }

    fn check(&mut self, now: Instant, state: SendState) -> AckCheck {
        let Some(wait) = &mut self.wait else {
            return AckCheck::Idle;
        };
        if state.unacked == 0 {
            self.disarm();
            return AckCheck::Idle;
        }
        if state.since_last_ack < now - wait.checked + KERNEL_TICK {
            // An acknowledgement arrived since the last check. The data that
            // waits now may be newer than it, so its wait counts from here.
            wait.since = now;
        }
        wait.checked = now;
        let waited = now - wait.since;
        if waited >= ACK_STALL {
            self.disarm();
            return AckCheck::Stalled(waited);
        }
        AckCheck::Again(now + ACK_CHECK)
    }
}

/// Tracks the server's poll interval and how long nothing has arrived.
#[derive(Debug)]
struct SilenceWatch {
    last_poll: Option<Instant>,
    /// The shortest gap seen between two polls.
    interval: Option<Duration>,
    /// The received-byte count at the last check.
    seen: u64,
    /// When the last check saw the count unchanged for the first time.
    quiet_since: Instant,
}

impl SilenceWatch {
    fn new(now: Instant, received: u64) -> Self {
        Self {
            last_poll: None,
            interval: None,
            seen: received,
            quiet_since: now,
        }
    }

    /// A poll arrived at `now`.
    fn polled(&mut self, now: Instant) {
        if let Some(previous) = self.last_poll {
            let gap = now - previous;
            if gap >= POLL_FLOOR {
                self.interval = Some(self.interval.map_or(gap, |interval| interval.min(gap)));
            }
        }
        self.last_poll = Some(now);
    }

    /// How long the connection may stay silent, once the interval is known.
    fn limit(&self) -> Option<Duration> {
        self.interval.map(|interval| interval * 2 + SILENCE_MARGIN)
    }

    /// Look at the counter. Returns whether data arrived since the last check,
    /// and the suspicion when the silence has gone on too long.
    fn check(&mut self, now: Instant, received: u64) -> (bool, Option<Suspicion>) {
        if received != self.seen {
            self.seen = received;
            self.quiet_since = now;
            return (true, None);
        }
        let quiet = now - self.quiet_since;
        match self.limit() {
            Some(limit) if quiet >= limit => {
                self.quiet_since = now;
                (false, Some(Suspicion::Silent(quiet)))
            }
            _ => (false, None),
        }
    }

    /// A new connection took over. Its polls follow their own schedule, and the
    /// interval stays.
    fn restart(&mut self, now: Instant, received: u64) {
        self.last_poll = None;
        self.seen = received;
        self.quiet_since = now;
    }
}

/// Both timers of one session, plus the connection whose TCP state they read.
pub(crate) struct Liveness {
    watch: Option<Box<dyn SendWatch>>,
    ack: AckWatch,
    silence: SilenceWatch,
    /// Bytes received over the whole session.
    received: u64,
    /// Time since boot, suspended time included, when data last arrived, to
    /// the nearest [`SILENCE_CHECK`].
    last_rx: Duration,
    ack_timer: Pin<Box<Sleep>>,
    silence_timer: Pin<Box<Sleep>>,
}

impl Liveness {
    /// Start watching the connection that `watch` reads.
    pub(crate) fn new(watch: Option<Box<dyn SendWatch>>) -> Self {
        let now = Instant::now();
        Self {
            watch,
            ack: AckWatch::default(),
            silence: SilenceWatch::new(now, 0),
            received: 0,
            last_rx: boottime(),
            ack_timer: Box::pin(tokio::time::sleep_until(now)),
            silence_timer: Box::pin(tokio::time::sleep_until(now + SILENCE_CHECK)),
        }
    }

    /// A new connection took over. Watch it from now on.
    pub(crate) fn restart(&mut self, watch: Option<Box<dyn SendWatch>>) {
        let now = Instant::now();
        self.watch = watch;
        self.ack.disarm();
        self.silence.restart(now, self.received);
        self.last_rx = boottime();
        self.silence_timer.as_mut().reset(now + SILENCE_CHECK);
    }

    /// The connection is gone. Close the watch's copy of its socket.
    pub(crate) fn detach(&mut self) {
        self.watch = None;
        self.ack.disarm();
    }

    /// A frame went to the connection.
    pub(crate) fn sent(&mut self) {
        if self.watch.is_some() && !self.ack.armed() {
            let first_check = self.ack.arm(Instant::now());
            self.ack_timer.as_mut().reset(first_check);
        }
    }

    /// `bytes` arrived from the connection.
    pub(crate) fn received(&mut self, bytes: usize) {
        self.received += bytes as u64;
    }

    /// The server polled.
    pub(crate) fn polled(&mut self) {
        self.silence.polled(Instant::now());
    }

    /// The kernel's view of the watched connection, for the log.
    pub(crate) fn describe(&self) -> Option<String> {
        self.watch.as_ref()?.describe()
    }

    /// Time since data last arrived, suspended time included.
    pub(crate) fn idle(&self) -> Duration {
        boottime().saturating_sub(self.last_rx)
    }

    /// Wait until the path looks dead.
    pub(crate) async fn suspect(&mut self) -> Suspicion {
        loop {
            tokio::select! {
                () = &mut self.ack_timer, if self.ack.armed() => {
                    let state = self.watch.as_ref().map(|watch| watch.read());
                    let check = match state {
                        Some(Ok(state)) => self.ack.check(Instant::now(), state),
                        _ => {
                            self.ack.disarm();
                            AckCheck::Idle
                        }
                    };
                    match check {
                        AckCheck::Idle => {}
                        AckCheck::Again(at) => self.ack_timer.as_mut().reset(at),
                        AckCheck::Stalled(waited) => return Suspicion::Unacknowledged(waited),
                    }
                }
                () = &mut self.silence_timer => {
                    let now = Instant::now();
                    self.silence_timer.as_mut().reset(now + SILENCE_CHECK);
                    let (arrived, suspicion) = self.silence.check(now, self.received);
                    if arrived {
                        self.last_rx = boottime();
                    }
                    if let Some(suspicion) = suspicion {
                        return suspicion;
                    }
                }
            }
        }
    }
}

/// Time since boot, suspended time included.
pub(crate) fn boottime() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid timespec for the call to fill in.
    unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    fn waiting(unacked: u32, since_last_ack: Duration) -> SendState {
        SendState {
            unacked,
            since_last_ack,
        }
    }

    #[test]
    fn data_acknowledged_in_time_ends_the_stretch() {
        let start = Instant::now();
        let mut ack = AckWatch::default();
        assert_eq!(ack.arm(start), start + ACK_CHECK);

        let check = ack.check(start + secs(1), waiting(0, Duration::ZERO));

        assert_eq!(check, AckCheck::Idle);
        assert!(!ack.armed());
    }

    #[test]
    fn data_waiting_three_seconds_on_an_idle_connection_stalls() {
        let start = Instant::now();
        let mut ack = AckWatch::default();
        ack.arm(start);
        // The last acknowledgement is a minute old, from before this send.
        let old = |at: u64| waiting(2, secs(60 + at));

        assert_eq!(
            ack.check(start + secs(1), old(1)),
            AckCheck::Again(start + secs(2))
        );
        assert_eq!(
            ack.check(start + secs(2), old(2)),
            AckCheck::Again(start + secs(3))
        );
        assert_eq!(
            ack.check(start + secs(3), old(3)),
            AckCheck::Stalled(secs(3))
        );
        assert!(!ack.armed());
    }

    #[test]
    fn a_busy_connection_stalls_three_seconds_after_its_last_acknowledgement() {
        let start = Instant::now();
        let mut ack = AckWatch::default();
        ack.arm(start);
        // Traffic flowed for a minute with prompt acknowledgements.
        for at in 1..60 {
            assert!(matches!(
                ack.check(start + secs(at), waiting(10, Duration::from_millis(30))),
                AckCheck::Again(_)
            ));
        }

        // The last acknowledgement arrives one clock tick before 60 s.
        for at in 60..63 {
            assert!(matches!(
                ack.check(start + secs(at), waiting(10, secs(at - 60) + KERNEL_TICK)),
                AckCheck::Again(_)
            ));
        }
        assert_eq!(
            ack.check(start + secs(63), waiting(10, secs(3) + KERNEL_TICK)),
            AckCheck::Stalled(secs(3))
        );
    }

    #[test]
    fn a_send_long_after_the_last_acknowledgement_gets_its_own_three_seconds() {
        let ms = Duration::from_millis;
        let start = Instant::now();
        let mut ack = AckWatch::default();
        ack.arm(start);
        // The first frame is acknowledged after 1 ms. The next goes out at
        // 900 ms and is acknowledged at 3200 ms, 2.3 s later. Each check comes
        // 5 ms late.
        for at in 1..=3 {
            assert!(
                matches!(
                    ack.check(start + secs(at) + ms(5), waiting(1, secs(at) + ms(4))),
                    AckCheck::Again(_)
                ),
                "suspect at {at} s"
            );
        }
        assert_eq!(
            ack.check(start + secs(4) + ms(5), waiting(0, ms(805))),
            AckCheck::Idle
        );
    }

    #[test]
    fn an_acknowledgement_within_a_clock_tick_of_the_send_counts() {
        let start = Instant::now();
        let mut ack = AckWatch::default();
        ack.arm(start);
        // The first frame is acknowledged at once. Another one goes out before
        // the first check and is acknowledged at 3400 ms.
        for at in 1..=3 {
            assert!(
                matches!(
                    ack.check(start + secs(at), waiting(1, secs(at))),
                    AckCheck::Again(_)
                ),
                "suspect at {at} s"
            );
        }
        // It moves the wait to the first check only, however it is rounded.
        assert_eq!(
            ack.check(start + secs(4), waiting(1, secs(4))),
            AckCheck::Stalled(secs(3))
        );
    }

    #[test]
    fn silence_waits_for_the_poll_interval() {
        let start = Instant::now();
        let mut silence = SilenceWatch::new(start, 0);
        assert_eq!(silence.check(start + secs(600), 0), (false, None));

        silence.polled(start + secs(10));
        silence.polled(start + secs(40));

        assert_eq!(silence.limit(), Some(secs(65)));
    }

    #[test]
    fn polls_closer_than_the_floor_do_not_set_the_interval() {
        let start = Instant::now();
        let mut silence = SilenceWatch::new(start, 0);

        silence.polled(start);
        silence.polled(start + secs(1));
        assert_eq!(silence.limit(), None);
        silence.polled(start + secs(31));
        silence.polled(start + secs(91));

        assert_eq!(silence.limit(), Some(secs(65)), "the shortest gap counts");
    }

    #[test]
    fn silence_past_the_limit_is_suspect_and_data_resets_it() {
        let start = Instant::now();
        let mut silence = SilenceWatch::new(start, 0);
        silence.polled(start);
        silence.polled(start + secs(30));

        assert_eq!(silence.check(start + secs(35), 100), (true, None));
        assert_eq!(silence.check(start + secs(95), 100), (false, None));
        assert_eq!(
            silence.check(start + secs(100), 100),
            (false, Some(Suspicion::Silent(secs(65))))
        );
        assert_eq!(
            silence.check(start + secs(105), 100),
            (false, None),
            "the next suspicion needs another full limit"
        );
    }

    /// A send watch that reports whatever the test sets.
    struct Scripted(Arc<Mutex<SendState>>);

    impl SendWatch for Scripted {
        fn read(&self) -> std::io::Result<SendState> {
            Ok(*self.0.lock().unwrap())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stall_is_suspected_three_seconds_after_the_send() {
        let state = Arc::new(Mutex::new(waiting(1, secs(120))));
        let mut liveness = Liveness::new(Some(Box::new(Scripted(Arc::clone(&state)))));
        let start = Instant::now();

        liveness.sent();
        let suspicion = liveness.suspect().await;

        let Suspicion::Unacknowledged(waited) = suspicion else {
            panic!("{suspicion:?}");
        };
        let close_to_three = |d: Duration| d >= secs(3) && d < secs(3) + ACK_CHECK / 10;
        assert!(close_to_three(waited), "{waited:?}");
        assert!(close_to_three(start.elapsed()), "{:?}", start.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn acknowledged_data_raises_no_suspicion() {
        let state = Arc::new(Mutex::new(waiting(0, Duration::ZERO)));
        let mut liveness = Liveness::new(Some(Box::new(Scripted(state))));

        liveness.sent();
        let suspicion = tokio::time::timeout(secs(30), liveness.suspect()).await;

        assert!(suspicion.is_err(), "{suspicion:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_without_a_watch_is_never_read() {
        let mut liveness = Liveness::new(None);

        liveness.sent();

        assert!(!liveness.ack.armed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_server_is_suspected_after_twice_its_poll_interval() {
        let mut liveness = Liveness::new(None);
        let start = Instant::now();
        liveness.polled();
        tokio::time::advance(secs(30)).await;
        liveness.polled();
        liveness.received(64);

        let suspicion = liveness.suspect().await;

        let Suspicion::Silent(quiet) = suspicion else {
            panic!("{suspicion:?}");
        };
        assert!(quiet >= secs(65), "{quiet:?}");
        let waited = start.elapsed() - secs(30);
        assert!(
            waited >= secs(65) && waited <= secs(65) + SILENCE_CHECK * 2,
            "{waited:?}"
        );
    }
}

#[cfg(test)]
mod properties {
    use super::*;
    use proptest::collection::vec;
    use proptest::prelude::*;

    const CHECK: u64 = SILENCE_CHECK.as_secs() * 1000;

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    /// Sends and their acknowledgements, in ms from the start.
    #[derive(Debug)]
    struct Traffic {
        /// When each frame was sent, and when the acknowledgement covering it
        /// arrived, if one did.
        frames: Vec<(u64, Option<u64>)>,
        /// The length of the kernel's clock tick. It counts whole ticks.
        tick: u64,
    }

    impl Traffic {
        /// Frames with the given gaps between them, each acknowledged after its
        /// delay. An acknowledgement covers every earlier frame too.
        fn acknowledged(sends: &[(u64, u64)], tick: u64) -> Self {
            let mut sent = 0;
            let mut frames = Vec::new();
            for (gap, delay) in sends {
                sent += gap;
                frames.push((sent, Some(sent + delay)));
            }
            let mut earliest = None;
            for (_, acked) in frames.iter_mut().rev() {
                *acked = (*acked).min(earliest.or(*acked));
                earliest = *acked;
            }
            Self { frames, tick }
        }

        /// What the kernel reports at `at`.
        fn state(&self, at: u64) -> SendState {
            let mut unacked = 0;
            let mut last_ack = None;
            for (_, acked) in self.frames.iter().filter(|(sent, _)| *sent <= at) {
                match acked {
                    Some(acked) if *acked <= at => last_ack = last_ack.max(Some(*acked)),
                    _ => unacked += 1,
                }
            }
            SendState {
                unacked,
                since_last_ack: last_ack.map_or(ms(3_600_000), |acked| {
                    ms((at / self.tick - acked / self.tick) * self.tick)
                }),
            }
        }

        /// Run the watch over the traffic as [`Liveness`] does, with every timer
        /// `late` ms late. Returns when it suspected the path.
        fn first_suspicion(&self, late: u64) -> Option<u64> {
            let start = Instant::now();
            let due = |at: Instant| (at - start).as_millis() as u64 + late;
            let mut ack = AckWatch::default();
            let mut check: Option<u64> = None;
            let mut sends = self.frames.iter().map(|(sent, _)| *sent).peekable();
            loop {
                let send = sends.next_if(|sent| check.map_or(true, |check| *sent <= check));
                if let Some(sent) = send {
                    if !ack.armed() {
                        check = Some(due(ack.arm(start + ms(sent))));
                    }
                    continue;
                }
                let at = check?;
                check = match ack.check(start + ms(at), self.state(at)) {
                    AckCheck::Idle => None,
                    AckCheck::Again(next) => Some(due(next)),
                    AckCheck::Stalled(_) => return Some(at),
                };
            }
        }
    }

    fn sends() -> impl Strategy<Value = Vec<(u64, u64)>> {
        // Many acknowledgements are quick, as on a healthy path.
        let delay = prop_oneof![0u64..20, 0u64..3_000];
        vec((0u64..4_000, delay), 1..30)
    }

    fn tick() -> impl Strategy<Value = u64> {
        prop_oneof![Just(1), Just(4), Just(10)]
    }

    proptest! {
        // The bad moments are a few ms wide, so look at more cases.
        #![proptest_config(ProptestConfig::with_cases(4096))]

        #[test]
        fn data_acknowledged_within_three_seconds_is_never_suspect(
            sends in sends(),
            tick in tick(),
            late in 0u64..20,
        ) {
            prop_assert_eq!(Traffic::acknowledged(&sends, tick).first_suspicion(late), None);
        }

        #[test]
        fn a_dead_path_is_suspect_three_to_four_seconds_after_the_first_lost_frame(
            sends in sends(),
            more in vec(1u64..2_000, 0..10),
            tick in tick(),
            late in 0u64..20,
        ) {
            // The path dies with the last acknowledgement. Later frames get none.
            let mut traffic = Traffic::acknowledged(&sends, tick);
            let last_ack = traffic.frames.iter().filter_map(|(_, acked)| *acked).max().unwrap();
            let mut sent = last_ack + 1;
            traffic.frames.push((sent, None));
            for gap in more {
                sent += gap;
                traffic.frames.push((sent, None));
            }

            let waited = traffic
                .first_suspicion(late)
                .and_then(|at| at.checked_sub(last_ack + 1));

            // Four checks at most, each late, from an acknowledgement that came up
            // to two clock ticks before the first of them.
            let ticks = KERNEL_TICK.as_millis() as u64 + tick;
            let longest = 4 * (1_000 + late) + ticks;
            prop_assert!(waited.is_some_and(|w| (3_000..=longest).contains(&w)), "{waited:?}");
        }
    }

    proptest! {
        #[test]
        fn a_server_that_keeps_polling_is_never_silent(
            shortest in 0u64..120_000,
            stretches in vec(0u64..=100, 2..20),
            mut check in 0..CHECK,
        ) {
            // Gaps between polls run from the shortest to twice the shortest.
            let start = Instant::now();
            let mut watch = SilenceWatch::new(start, 0);
            let mut at = 0;
            for (polls, stretch) in stretches.iter().enumerate() {
                at += shortest + shortest * stretch / 100;
                while check < at {
                    prop_assert_eq!(watch.check(start + ms(check), polls as u64).1, None);
                    check += CHECK;
                }
                watch.polled(start + ms(at));
                if let Some(limit) = watch.limit() {
                    prop_assert!(limit >= Duration::from_secs(2 * 5 + 5), "{limit:?}");
                }
            }
        }

        #[test]
        fn silence_is_suspect_within_two_checks_of_the_limit(
            interval in 5_000u64..120_000,
            polls in 2u64..6,
            mut check in 0..CHECK,
        ) {
            let start = Instant::now();
            let mut watch = SilenceWatch::new(start, 0);
            for poll in 1..=polls {
                while check < poll * interval {
                    watch.check(start + ms(check), poll - 1);
                    check += CHECK;
                }
                watch.polled(start + ms(poll * interval));
            }
            let last = polls * interval;
            let limit = 2 * interval + 5_000;

            while watch.check(start + ms(check), polls).1.is_none() {
                check += CHECK;
                prop_assert!(check - last <= limit + 2 * CHECK, "still trusted");
            }
            prop_assert!(check - last >= limit, "suspect after {} ms", check - last);
        }
    }
}
