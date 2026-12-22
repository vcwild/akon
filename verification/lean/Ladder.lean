/-!
# The recovery ladder's retry rules

A model of `Ladder` in `akon-core/src/vpn/recovery.rs`, and proofs that its
retry rules hold for every sequence of calls that the supervisor can make.

The names follow the Rust code. Times are milliseconds. Jitter is a permille,
so the Rust value 0.5 is 500 here.

`main` prints call sequences with the model's answers.
`akon-core/tests/ladder_conformance_tests.rs` replays them through the Rust
code, which ties these proofs to it. Run `check.sh` to check everything.
-/

namespace Recovery

/-! ## The model -/

inductive Rung where
  | resume
  | login
  deriving DecidableEq, Repr

inductive Step where
  | attempt (rung : Rung)
  | wait (ms : Nat)
  | stop
  deriving DecidableEq, Repr

def quietReset : Nat := 300000
def loginGapMin : Nat := 35000
def loginGapMax : Nat := 300000
def maxFailures : Nat := 15

/-- The gap after `n` resumes, before jitter. -/
def resumeGap : Nat → Nat
  | 0 | 1 => 1000
  | 2 => 2000
  | 3 => 4000
  | 4 => 8000
  | 5 => 16000
  | _ => 30000

/-- The gap moved by up to 20 %. It rounds up to a whole millisecond, so a
resume is ready at a whole millisecond here exactly when it is in Rust. -/
def jittered (gap : Nat) (jitter : Int) : Nat :=
  (gap * (5000 + max (-1000) (min jitter 1000)).toNat + 4999) / 5000

structure Ladder where
  rung : Rung
  resumes : Nat
  lastResume : Option Nat
  loginGap : Nat
  lastLogin : Nat
  failures : Nat
  deriving DecidableEq, Repr

namespace Ladder

def new (loginAt : Nat) : Ladder :=
  { rung := .resume, resumes := 0, lastResume := none,
    loginGap := loginGapMin, lastLogin := loginAt, failures := 0 }

/-- `Attempt` when `readyAt` has come, and otherwise the wait until then. -/
def stepAt (rung : Rung) (readyAt now : Nat) : Step :=
  if readyAt > now then .wait (readyAt - now) else .attempt rung

/-- The step to take, and the ladder after the question. Rust changes the
ladder in place, because a quiet time resets `resumes`. -/
def next (l : Ladder) (now : Nat) (jitter : Int) : Ladder × Step :=
  if l.failures ≥ maxFailures then (l, .stop)
  else match l.rung with
    | .login => (l, stepAt .login (l.lastLogin + l.loginGap) now)
    | .resume => match l.lastResume with
      | none => (l, .attempt .resume)
      | some last =>
        if now - last ≥ quietReset then ({ l with resumes := 0 }, .attempt .resume)
        else (l, stepAt .resume (last + jittered (resumeGap l.resumes) jitter) now)

def started (l : Ladder) (rung : Rung) (now : Nat) : Ladder :=
  match rung with
  | .resume => { l with resumes := l.resumes + 1, lastResume := some now }
  | .login => { l with lastLogin := now }

def succeeded (l : Ladder) : Ladder :=
  { l with failures := 0, rung := .resume, loginGap := loginGapMin }

def failed (l : Ladder) : Ladder :=
  { l with
    failures := l.failures + 1
    loginGap := if l.rung = .login then min (l.loginGap * 2) loginGapMax else l.loginGap }

def refused (l : Ladder) : Ladder :=
  { l with failures := l.failures + 1, rung := .login }

def needsLogin (l : Ladder) : Ladder := { l with rung := .login }

def networkBack (l : Ladder) : Ladder := { l with lastResume := none }

def hurry (l : Ladder) : Ladder :=
  { l with lastResume := none, loginGap := loginGapMin }

end Ladder

/-! ## The caller

`Sys.step` allows only what `recover`, `try_resume` and `try_login` in
`src/cli/vpn.rs` can do. The clock never goes back. An attempt starts only
right after `next` asked for it, at the same time. Each attempt gets at most
one result, and no other attempt starts before it. Only a resume can be
refused or need a login.

The user and the network may act at any moment, even during an attempt. That
is more than the real caller allows, so the proofs cover it too. -/

inductive Call where
  | next (now : Nat) (jitter : Int)
  | started (rung : Rung) (now : Nat)
  | failed
  | refused
  | needsLogin
  | succeeded
  | networkBack
  | hurry
  deriving DecidableEq, Repr

inductive Phase where
  | idle
  /-- The last call was `next`, and it asked for an attempt on this rung. -/
  | told (rung : Rung)
  /-- An attempt on this rung runs. -/
  | busy (rung : Rung)
  deriving DecidableEq, Repr

structure Sys where
  ladder : Ladder
  clock : Nat
  phase : Phase
  deriving DecidableEq, Repr

namespace Sys

/-- A new supervisor whose last login started at `loginAt`. -/
def init (loginAt : Nat) : Sys := ⟨.new loginAt, loginAt, .idle⟩

def afterNudge : Phase → Phase
  | .busy r => .busy r
  | _ => .idle

def afterNext : Step → Phase
  | .attempt r => .told r
  | _ => .idle

/-- The system after one call, or `none` when the caller cannot make it. -/
def step (s : Sys) : Call → Option Sys
  | .next now jitter =>
    match s.phase with
    | .busy _ => none
    | _ =>
      if now < s.clock then none
      else some ⟨(s.ladder.next now jitter).1, now, afterNext (s.ladder.next now jitter).2⟩
  | .started rung now =>
    if s.phase = .told rung ∧ now = s.clock then
      some { s with ladder := s.ladder.started rung now, phase := .busy rung }
    else none
  | .failed =>
    match s.phase with
    | .busy _ => some { s with ladder := s.ladder.failed, phase := .idle }
    | _ => none
  | .succeeded =>
    match s.phase with
    | .busy _ => some { s with ladder := s.ladder.succeeded, phase := .idle }
    | _ => none
  | .refused =>
    match s.phase with
    | .busy .resume => some { s with ladder := s.ladder.refused, phase := .idle }
    | _ => none
  | .needsLogin =>
    match s.phase with
    | .busy .resume => some { s with ladder := s.ladder.needsLogin, phase := .idle }
    | _ => none
  | .networkBack =>
    some { s with ladder := s.ladder.networkBack, phase := afterNudge s.phase }
  | .hurry => some { s with ladder := s.ladder.hurry, phase := afterNudge s.phase }

/-- The system after a sequence of calls, or `none` when the caller cannot
make that sequence. -/
def run (s : Sys) : List Call → Option Sys
  | [] => some s
  | c :: cs => match s.step c with
    | none => none
    | some s' => s'.run cs

end Sys

open Sys

/-! ## What the theorems count -/

def isResume : Call → Bool
  | .started .resume _ => true
  | _ => false

def isLogin : Call → Bool
  | .started .login _ => true
  | _ => false

def isAttempt : Call → Bool
  | .started _ _ => true
  | _ => false

/-- The network came back, or the user asked for an attempt now. -/
def isNudge : Call → Bool
  | .networkBack | .hurry => true
  | _ => false

/-- The failed attempts since the last success. -/
def failuresInARow (calls : List Call) : Nat :=
  calls.foldl (fun n c => match c with
    | .failed | .refused => n + 1
    | .succeeded => 0
    | _ => n) 0

/-! ## Invariants -/

/-- To prove a fact about every sequence, prove that each call keeps it. The
fact may also speak about the calls so far. -/
theorem run_induct {P : List Call → Sys → Prop} {Q : Call → Prop}
    (keep : ∀ pre c s s', Q c → P pre s → s.step c = some s' → P (pre ++ [c]) s')
    (cs pre : List Call) (s s' : Sys)
    (hq : ∀ c ∈ cs, Q c) (hp : P pre s) (hrun : s.run cs = some s') : P (pre ++ cs) s' := by
  induction cs generalizing pre s with
  | nil => simp_all [run]
  | cons c cs ih =>
    simp only [run] at hrun
    split at hrun
    · cases hrun
    · rename_i s₁ h₁
      have := ih (pre ++ [c]) s₁ (fun c hc => hq c (by simp [hc]))
        (keep pre c s s₁ (hq c (by simp)) hp h₁) hrun
      simpa using this

theorem run_append {s s' : Sys} {a b : List Call} (h : s.run (a ++ b) = some s') :
    ∃ m, s.run a = some m ∧ m.run b = some s' := by
  induction a generalizing s with
  | nil => exact ⟨s, rfl, h⟩
  | cons c a ih =>
    simp only [List.cons_append, run] at h ⊢
    split at h
    · cases h
    · rename_i h₁
      exact ih h

theorem run_cons {s s' : Sys} {c : Call} {cs : List Call} (h : s.run (c :: cs) = some s') :
    ∃ m, s.step c = some m ∧ m.run cs = some s' := by
  simp only [run] at h
  split at h
  · cases h
  · exact ⟨_, by assumption, h⟩

theorem jittered_bounds (gap : Nat) (j : Int) :
    4 * gap ≤ 5 * jittered gap j ∧ 5 * jittered gap j < 6 * gap + 5 := by
  have lo : 4000 ≤ (5000 + max (-1000) (min j 1000)).toNat := by omega
  have hi : (5000 + max (-1000) (min j 1000)).toNat ≤ 6000 := by omega
  unfold jittered
  generalize (5000 + max (-1000) (min j 1000)).toNat = k at lo hi
  have h₁ := Nat.mul_le_mul_left gap lo
  have h₂ := Nat.mul_le_mul_left gap hi
  omega

theorem resumeGap_bounds (n : Nat) : 1000 ≤ resumeGap n ∧ resumeGap n ≤ 30000 := by
  unfold resumeGap
  split <;> omega

/-- The gap that must have passed when `next` asks for an attempt. -/
def Ready (l : Ladder) (now : Nat) : Rung → Prop
  | .login => l.lastLogin + l.loginGap ≤ now
  | .resume => ∀ last, l.lastResume = some last →
      (last + quietReset ≤ now ∧ l.resumes = 0) ∨ 5 * last + 4 * resumeGap l.resumes ≤ 5 * now

/-- What `next` can do: it changes at most `resumes`, and it asks only for an
attempt that is ready. -/
theorem next_spec (l : Ladder) (now : Nat) (j : Int) :
    ((l.next now j).1 = l ∨
      ∃ last, l.lastResume = some last ∧ last + quietReset ≤ now ∧
        (l.next now j).1 = { l with resumes := 0 }) ∧
    ∀ r, (l.next now j).2 = .attempt r →
      r = l.rung ∧ l.failures < maxFailures ∧ Ready (l.next now j).1 now r := by
  unfold Ladder.next
  split
  · simp
  · rename_i hf
    have hf : l.failures < maxFailures := by omega
    split
    · rename_i hr
      refine ⟨.inl rfl, fun r h => ?_⟩
      simp only [Ladder.stepAt] at h
      split at h
      · cases h
      · cases h
        exact ⟨hr.symm, hf, by simp only [Ready]; omega⟩
    · rename_i hr
      split
      · rename_i hl
        refine ⟨.inl rfl, fun r h => ?_⟩
        cases h
        exact ⟨hr.symm, hf, by simp [Ready, hl]⟩
      · rename_i last hl
        split
        · rename_i hq
          have hq : last + quietReset ≤ now := by simp only [quietReset] at *; omega
          refine ⟨.inr ⟨last, hl, hq, rfl⟩, fun r h => ?_⟩
          cases h
          exact ⟨hr.symm, hf, by simp [Ready, hl, hq]⟩
        · refine ⟨.inl rfl, fun r h => ?_⟩
          simp only [Ladder.stepAt] at h
          split at h
          · cases h
          · cases h
            refine ⟨hr.symm, hf, ?_⟩
            have := jittered_bounds (resumeGap l.resumes) j
            simp only [Ready, hl, Option.some.injEq]
            rintro _ rfl
            right
            omega

/-- True in every state that the supervisor can reach. -/
structure Good (s : Sys) : Prop where
  gapLow : loginGapMin ≤ s.ladder.loginGap
  gapHigh : s.ladder.loginGap ≤ loginGapMax
  limit : s.ladder.failures ≤ maxFailures
  loginPast : s.ladder.lastLogin ≤ s.clock
  resumePast : ∀ last, s.ladder.lastResume = some last → last ≤ s.clock
  told : ∀ r, s.phase = .told r →
    r = s.ladder.rung ∧ s.ladder.failures < maxFailures ∧ Ready s.ladder s.clock r
  busy : ∀ r, s.phase = .busy r → r = s.ladder.rung ∧ s.ladder.failures < maxFailures

theorem good_init (t : Nat) : Good (init t) := by
  constructor <;> simp [init, Ladder.new, loginGapMin, loginGapMax]

/-- What a legal `next` does to the system. -/
theorem step_next {s s' : Sys} {now : Nat} {j : Int} (h : s.step (.next now j) = some s') :
    s.clock ≤ now ∧ s'.clock = now ∧ (∀ r, s.phase ≠ .busy r) ∧ (∀ r, s'.phase ≠ .busy r) ∧
    (s'.ladder = s.ladder ∨
      ∃ last, s.ladder.lastResume = some last ∧ last + quietReset ≤ now ∧
        s'.ladder = { s.ladder with resumes := 0 }) ∧
    ∀ r, s'.phase = .told r →
      r = s.ladder.rung ∧ s.ladder.failures < maxFailures ∧ Ready s'.ladder now r := by
  have spec := next_spec s.ladder now j
  simp only [step] at h
  split at h
  · cases h
  · rename_i hb
    split at h
    · cases h
    · cases h
      refine ⟨by omega, rfl, hb, ?_, spec.1, ?_⟩
      · intro r
        simp only [afterNext]
        split <;> simp
      · intro r hr
        refine spec.2 r ?_
        simp only [afterNext] at hr
        split at hr
        · cases hr
          assumption
        · cases hr

theorem step_started {s s' : Sys} {r : Rung} {now : Nat}
    (h : s.step (.started r now) = some s') :
    s.phase = .told r ∧ now = s.clock ∧
      s' = { s with ladder := s.ladder.started r now, phase := .busy r } := by
  simp only [step] at h
  split at h
  · rename_i hp
    exact ⟨hp.1, hp.2, by cases h; rfl⟩
  · cases h

theorem step_failed {s s' : Sys} (h : s.step .failed = some s') :
    (∃ r, s.phase = .busy r) ∧ s' = { s with ladder := s.ladder.failed, phase := .idle } := by
  simp only [step] at h
  split at h <;> cases h
  exact ⟨⟨_, by assumption⟩, rfl⟩

theorem step_succeeded {s s' : Sys} (h : s.step .succeeded = some s') :
    (∃ r, s.phase = .busy r) ∧
      s' = { s with ladder := s.ladder.succeeded, phase := .idle } := by
  simp only [step] at h
  split at h <;> cases h
  exact ⟨⟨_, by assumption⟩, rfl⟩

theorem step_refused {s s' : Sys} (h : s.step .refused = some s') :
    s.phase = .busy .resume ∧
      s' = { s with ladder := s.ladder.refused, phase := .idle } := by
  simp only [step] at h
  split at h <;> cases h
  exact ⟨by assumption, rfl⟩

theorem step_needsLogin {s s' : Sys} (h : s.step .needsLogin = some s') :
    s.phase = .busy .resume ∧
      s' = { s with ladder := s.ladder.needsLogin, phase := .idle } := by
  simp only [step] at h
  split at h <;> cases h
  exact ⟨by assumption, rfl⟩

theorem afterNudge_told (p : Phase) (r : Rung) : afterNudge p ≠ .told r := by
  cases p <;> simp [afterNudge]

theorem afterNudge_busy {p : Phase} {r : Rung} : afterNudge p = .busy r ↔ p = .busy r := by
  cases p <;> simp [afterNudge]

theorem good_step {s s' : Sys} {c : Call} (g : Good s) (h : s.step c = some s') : Good s' := by
  obtain ⟨gl, gh, lim, lp, rp, gt, gb⟩ := g
  cases c with
  | next now j =>
    obtain ⟨hc, hc', -, hb, hl, ht⟩ := step_next h
    rcases hl with hl | ⟨last, hlast, hq, hl⟩
    · constructor <;> simp only [hl, hc'] at *
      · exact gl
      · exact gh
      · exact lim
      · omega
      · intro last h; have := rp last h; omega
      · exact ht
      · intro r h; exact absurd h (hb r)
    · constructor <;> simp only [hl, hc'] at *
      · exact gl
      · exact gh
      · exact lim
      · omega
      · intro last h; have := rp last h; omega
      · exact ht
      · intro r h; exact absurd h (hb r)
  | started r now =>
    obtain ⟨hp, rfl, rfl⟩ := step_started h
    have := gt r hp
    cases r <;> constructor <;> simp_all [Ladder.started]
  | failed =>
    obtain ⟨⟨r, hr⟩, rfl⟩ := step_failed h
    have := (gb r hr).2
    constructor <;> simp only [Ladder.failed, loginGapMin, loginGapMax] at *
    · split <;> omega
    · split <;> omega
    · omega
    · exact lp
    · exact rp
    · simp
    · simp
  | succeeded =>
    obtain ⟨-, rfl⟩ := step_succeeded h
    constructor <;> simp_all [Ladder.succeeded, loginGapMin, loginGapMax]
  | refused =>
    obtain ⟨hr, rfl⟩ := step_refused h
    have := (gb _ hr).2
    constructor <;> simp_all [Ladder.refused]
    omega
  | needsLogin =>
    obtain ⟨-, rfl⟩ := step_needsLogin h
    constructor <;> simp_all [Ladder.needsLogin]
  | networkBack =>
    cases h
    constructor <;> simp_all [Ladder.networkBack, afterNudge_told, afterNudge_busy]
  | hurry =>
    cases h
    constructor <;>
      simp_all [Ladder.hurry, loginGapMin, loginGapMax, afterNudge_told, afterNudge_busy]

theorem good_run {s s' : Sys} {cs : List Call} (g : Good s) (h : s.run cs = some s') : Good s' :=
  run_induct (P := fun _ s => Good s) (Q := fun _ => True)
    (fun _ _ _ _ _ g h => good_step g h) cs [] s s' (by simp) g h

/-- A run that starts at `init` and splits after `pre` passes a good state. -/
theorem split_run {t : Nat} {s : Sys} {pre cs : List Call}
    (h : (init t).run (pre ++ cs) = some s) :
    ∃ m, (init t).run pre = some m ∧ Good m ∧ m.run cs = some s := by
  obtain ⟨m, h₁, h₂⟩ := run_append h
  exact ⟨m, h₁, good_run (good_init t) h₁, h₂⟩

/-! ## Rule a: recovery stops after 15 failed attempts in a row -/

theorem failures_match {t : Nat} {s : Sys} {cs : List Call}
    (h : (init t).run cs = some s) : s.ladder.failures = failuresInARow cs := by
  refine run_induct (P := fun pre s => s.ladder.failures = failuresInARow pre)
    (Q := fun _ => True) ?_ cs [] (init t) s (by simp) rfl h
  intro pre c s s' _ hp h
  simp only [failuresInARow, List.foldl_append, List.foldl_cons, List.foldl_nil] at hp ⊢
  cases c with
  | next now j =>
    obtain ⟨-, -, -, -, hl, -⟩ := step_next h
    rcases hl with hl | ⟨_, _, _, hl⟩ <;> simp [hl, hp]
  | started r now =>
    obtain ⟨-, -, rfl⟩ := step_started h
    cases r <;> simp [Ladder.started, hp]
  | failed => obtain ⟨-, rfl⟩ := step_failed h; simp [Ladder.failed, hp]
  | succeeded => obtain ⟨-, rfl⟩ := step_succeeded h; simp [Ladder.succeeded]
  | refused => obtain ⟨-, rfl⟩ := step_refused h; simp [Ladder.refused, hp]
  | needsLogin => obtain ⟨-, rfl⟩ := step_needsLogin h; simp [Ladder.needsLogin, hp]
  | networkBack => cases h; simp [Ladder.networkBack, hp]
  | hurry => cases h; simp [Ladder.hurry, hp]

/-- **Rule a.** `next` answers `stop` exactly when the last 15 or more results
since the last success were failures. The time and the jitter do not matter. -/
theorem stops_exactly_after_15_failures {t : Nat} {s : Sys} {cs : List Call}
    (h : (init t).run cs = some s) (now : Nat) (j : Int) :
    (s.ladder.next now j).2 = .stop ↔ 15 ≤ failuresInARow cs := by
  rw [← failures_match h]
  unfold Ladder.next Ladder.stepAt maxFailures
  constructor
  · intro h'
    split at h'
    · assumption
    · repeat' split at h'
      all_goals simp at h'
  · intro h'
    simp [h']

/-- After a stop no attempt starts any more, whatever the user or the network
does. -/
theorem a_stop_is_final {t : Nat} {s : Sys} {pre post : List Call}
    (h : (init t).run (pre ++ post) = some s)
    (stopped : 15 ≤ failuresInARow pre) : post.countP isAttempt = 0 := by
  obtain ⟨m, h₁, g, h₂⟩ := split_run h
  have hf : 15 ≤ m.ladder.failures := by rw [failures_match h₁]; exact stopped
  refine (run_induct
    (P := fun pre s => Good s ∧ 15 ≤ s.ladder.failures ∧ pre.countP isAttempt = 0)
    (Q := fun _ => True) ?_ post [] m s (by simp) ⟨g, hf, by simp⟩ h₂).2.2
  intro pre c s s' _ ⟨g, hf, hn⟩ h
  have g' := good_step g h
  have idle : ∀ r, s.phase ≠ .busy r := fun r hr => by
    have := (g.busy r hr).2; simp only [maxFailures] at this; omega
  refine ⟨g', ?_⟩
  simp only [List.countP_append, hn]
  cases c with
  | next now j =>
    obtain ⟨-, -, -, -, hl, -⟩ := step_next h
    rcases hl with hl | ⟨_, _, _, hl⟩ <;> simp [hl, hf, isAttempt]
  | started r now =>
    have := (g.told r (step_started h).1).2.1
    simp only [maxFailures] at this
    omega
  | failed => obtain ⟨⟨r, hr⟩, -⟩ := step_failed h; exact absurd hr (idle r)
  | succeeded => obtain ⟨⟨r, hr⟩, -⟩ := step_succeeded h; exact absurd hr (idle r)
  | refused => exact absurd (step_refused h).1 (idle _)
  | needsLogin => exact absurd (step_needsLogin h).1 (idle _)
  | networkBack => cases h; exact ⟨hf, rfl⟩
  | hurry => cases h; exact ⟨hf, rfl⟩

/-- 1 once recovery moved to logins. -/
def onLogins : Rung → Nat
  | .login => 1
  | .resume => 0

/-- 1 while an attempt runs. -/
def running : Phase → Nat
  | .busy _ => 1
  | _ => 0

/-- Without a success, at most 16 attempts start. The limit is 16 and not 15,
because a resume that needs a login is an attempt but not a failure. -/
theorem at_most_16_attempts_without_success {t : Nat} {s : Sys} {pre mid : List Call}
    (h : (init t).run (pre ++ mid) = some s) (noSuccess : ∀ c ∈ mid, c ≠ .succeeded) :
    mid.countP isAttempt ≤ 16 := by
  obtain ⟨m, -, g, h₂⟩ := split_run h
  have key := run_induct
    (P := fun pre s => Good s ∧ pre.countP isAttempt ≤
      s.ladder.failures + onLogins s.ladder.rung + running s.phase)
    (Q := fun c => c ≠ .succeeded) ?_ mid [] m s noSuccess ⟨g, by simp⟩ h₂
  · obtain ⟨g, hn⟩ := key
    simp only [List.nil_append] at hn
    have := g.limit
    have hl : onLogins s.ladder.rung ≤ 1 := by cases s.ladder.rung <;> simp [onLogins]
    have hr : running s.phase = 0 ∨ s.ladder.failures < maxFailures := by
      cases hp : s.phase with
      | busy r => exact .inr (g.busy r hp).2
      | _ => exact .inl rfl
    have : running s.phase ≤ 1 := by cases s.phase <;> simp [running]
    simp only [maxFailures] at *
    omega
  · intro pre c s s' hc ⟨g, hn⟩ h
    refine ⟨good_step g h, ?_⟩
    simp only [List.countP_append, List.countP_singleton]
    cases c with
    | next now j =>
      obtain ⟨-, -, hb, -, hl, -⟩ := step_next h
      have e : running s.phase = 0 := by
        cases hp : s.phase <;> simp_all [running]
      rcases hl with hl | ⟨_, _, _, hl⟩ <;> simp only [hl, isAttempt] <;> simp <;> omega
    | started r now =>
      obtain ⟨hp, -, rfl⟩ := step_started h
      cases r <;> simp_all [Ladder.started, isAttempt, running]
    | failed =>
      obtain ⟨⟨r, hr⟩, rfl⟩ := step_failed h
      simp [Ladder.failed, isAttempt, running, hr] at hn ⊢
      omega
    | succeeded => exact absurd rfl hc
    | refused =>
      obtain ⟨hr, rfl⟩ := step_refused h
      simp [Ladder.refused, isAttempt, running, onLogins, hr, ← (g.busy _ hr).1] at hn ⊢
      omega
    | needsLogin =>
      obtain ⟨hr, rfl⟩ := step_needsLogin h
      simp [Ladder.needsLogin, isAttempt, running, onLogins, hr, ← (g.busy _ hr).1] at hn ⊢
      omega
    | networkBack =>
      cases h
      cases hp : s.phase <;> simp_all [Ladder.networkBack, isAttempt, afterNudge, running]
    | hurry =>
      cases h
      cases hp : s.phase <;> simp_all [Ladder.hurry, isAttempt, afterNudge, running]

/-! ## Rule b: logins stay at least 35 s apart -/

/-- A call can only move the last login later. -/
theorem lastLogin_grows {s s' : Sys} {c : Call} (g : Good s) (h : s.step c = some s') :
    s.ladder.lastLogin ≤ s'.ladder.lastLogin := by
  cases c with
  | next now j =>
    obtain ⟨-, -, -, -, hl, -⟩ := step_next h
    rcases hl with hl | ⟨_, _, _, hl⟩ <;> simp [hl]
  | started r now =>
    obtain ⟨-, rfl, rfl⟩ := step_started h
    have := g.loginPast
    cases r <;> simp [Ladder.started, this]
  | failed => obtain ⟨-, rfl⟩ := step_failed h; simp [Ladder.failed]
  | succeeded => obtain ⟨-, rfl⟩ := step_succeeded h; simp [Ladder.succeeded]
  | refused => obtain ⟨-, rfl⟩ := step_refused h; simp [Ladder.refused]
  | needsLogin => obtain ⟨-, rfl⟩ := step_needsLogin h; simp [Ladder.needsLogin]
  | networkBack => cases h; simp [Ladder.networkBack]
  | hurry => cases h; simp [Ladder.hurry]

theorem lastLogin_grows_run {s s' : Sys} {cs : List Call} (g : Good s)
    (h : s.run cs = some s') : s.ladder.lastLogin ≤ s'.ladder.lastLogin :=
  (run_induct (P := fun _ m => Good m ∧ s.ladder.lastLogin ≤ m.ladder.lastLogin)
    (Q := fun _ => True)
    (fun _ _ _ _ _ p h => ⟨good_step p.1 h, Nat.le_trans p.2 (lastLogin_grows p.1 h)⟩)
    cs [] s s' (by simp) ⟨g, Nat.le_refl _⟩ h).2

/-- **Rule b.** Two logins never start less than 35 s apart, whatever happens
between them. -/
theorem logins_are_35_s_apart {t t₁ t₂ : Nat} {s : Sys} {pre mid : List Call}
    (h : (init t).run (pre ++ .started .login t₁ :: (mid ++ [.started .login t₂])) = some s) :
    t₁ + 35000 ≤ t₂ := by
  obtain ⟨m, -, g, h⟩ := split_run h
  obtain ⟨m₁, h₁, h⟩ := run_cons h
  obtain ⟨m₂, h₂, h⟩ := run_append h
  obtain ⟨m₃, h₃, -⟩ := run_cons h
  have g₁ := good_step g h₁
  have g₂ := good_run g₁ h₂
  have grow := lastLogin_grows_run g₁ h₂
  obtain ⟨-, -, rfl⟩ := step_started h₁
  obtain ⟨hp, rfl, -⟩ := step_started h₃
  have ready := (g₂.told _ hp).2.2
  have low := g₂.gapLow
  simp only [Ladder.started, Ready, loginGapMin] at *
  omega

/-- The first login of recovery starts at least 35 s after the supervisor's
own login. -/
theorem first_login_waits_35_s {t t₁ : Nat} {s : Sys} {pre : List Call}
    (h : (init t).run (pre ++ [.started .login t₁]) = some s) : t + 35000 ≤ t₁ := by
  obtain ⟨m, h₁, g, h⟩ := split_run h
  obtain ⟨_, h₃, -⟩ := run_cons h
  have grow := lastLogin_grows_run (good_init t) h₁
  obtain ⟨hp, rfl, -⟩ := step_started h₃
  have ready := (g.told _ hp).2.2
  have low := g.gapLow
  simp only [init, Ladder.new, Ready, loginGapMin] at *
  omega

/-- After a failed login the next login waits at least 70 s, unless the user
asks for an attempt. -/
theorem a_failed_login_doubles_the_gap {t t₁ t₂ : Nat} {s : Sys} {pre mid : List Call}
    (h : (init t).run
      (pre ++ .started .login t₁ :: .failed :: (mid ++ [.started .login t₂])) = some s)
    (noHurry : ∀ c ∈ mid, c ≠ .hurry) : t₁ + 70000 ≤ t₂ := by
  obtain ⟨m, -, g, h⟩ := split_run h
  obtain ⟨m₁, h₁, h⟩ := run_cons h
  obtain ⟨m₂, h₂, h⟩ := run_cons h
  obtain ⟨m₃, h₃, h⟩ := run_append h
  obtain ⟨m₄, h₄, -⟩ := run_cons h
  have g₁ := good_step g h₁
  have g₂ := good_step g₁ h₂
  have key := run_induct
    (P := fun _ s => Good s ∧ (t₁ + 70000 ≤ s.ladder.lastLogin ∨
      s.ladder.lastLogin = t₁ ∧ s.ladder.rung = .login ∧ 70000 ≤ s.ladder.loginGap ∧
        ∀ r, s.phase ≠ .busy r))
    (Q := fun c => c ≠ .hurry) ?_ mid [] m₂ m₃ noHurry ?_ h₃
  · obtain ⟨g₃, key⟩ := key
    obtain ⟨hp, rfl, -⟩ := step_started h₄
    have ready := (g₃.told _ hp).2.2
    simp only [Ready] at ready
    omega
  · intro pre c s s' hc ⟨g, p⟩ h
    refine ⟨good_step g h, ?_⟩
    rcases p with p | ⟨pl, pr, pg, pb⟩
    · exact .inl (Nat.le_trans p (lastLogin_grows g h))
    · cases c with
      | next now j =>
        obtain ⟨-, -, -, hb, hl, -⟩ := step_next h
        right
        rcases hl with hl | ⟨_, _, _, hl⟩ <;> simp only [hl] <;> exact ⟨pl, pr, pg, hb⟩
      | started r now =>
        obtain ⟨hp, rfl, rfl⟩ := step_started h
        obtain ⟨hr, -, ready⟩ := g.told _ hp
        rw [pr] at hr
        subst hr
        left
        simp only [Ladder.started, Ready] at *
        omega
      | failed => obtain ⟨⟨r, hr⟩, -⟩ := step_failed h; exact absurd hr (pb r)
      | succeeded => obtain ⟨⟨r, hr⟩, -⟩ := step_succeeded h; exact absurd hr (pb r)
      | refused => exact absurd (step_refused h).1 (pb _)
      | needsLogin => exact absurd (step_needsLogin h).1 (pb _)
      | networkBack =>
        cases h
        exact .inr ⟨pl, pr, pg, fun r hr => pb r (afterNudge_busy.1 hr)⟩
      | hurry => exact absurd rfl hc
  · refine ⟨g₂, .inr ?_⟩
    obtain ⟨hp, -, rfl⟩ := step_started h₁
    obtain ⟨-, rfl⟩ := step_failed h₂
    have hr := (g.told _ hp).1
    have low := g.gapLow
    simp only [Ladder.started, Ladder.failed, ← hr, loginGapMin, loginGapMax] at *
    refine ⟨trivial, trivial, ?_, by simp⟩
    simp only [ite_true]
    omega

/-! ## Rule c: resumes keep their gap -/

/-- **Rule c.** Two resumes with no nudge between them start at least 800 ms
apart: the first gap of 1 s less 20 % jitter. -/
theorem resumes_are_800_ms_apart {t t₁ t₂ : Nat} {s : Sys} {pre mid : List Call}
    (h : (init t).run (pre ++ .started .resume t₁ :: (mid ++ [.started .resume t₂])) = some s)
    (noNudge : ∀ c ∈ mid, isNudge c = false) : t₁ + 800 ≤ t₂ := by
  obtain ⟨m, -, g, h⟩ := split_run h
  obtain ⟨m₁, h₁, h⟩ := run_cons h
  obtain ⟨m₂, h₂, h⟩ := run_append h
  obtain ⟨m₃, h₃, -⟩ := run_cons h
  have g₁ := good_step g h₁
  have key := run_induct
    (P := fun _ s => Good s ∧ ∃ last, s.ladder.lastResume = some last ∧ t₁ ≤ last)
    (Q := fun c => isNudge c = false) ?_ mid [] m₁ m₂ noNudge ?_ h₂
  · obtain ⟨g₂, last, hl, hge⟩ := key
    obtain ⟨hp, rfl, -⟩ := step_started h₃
    have ready := (g₂.told _ hp).2.2 last hl
    have := resumeGap_bounds m₂.ladder.resumes
    simp only [quietReset] at ready
    omega
  · intro pre c s s' hc ⟨g, last, hl, hge⟩ h
    refine ⟨good_step g h, ?_⟩
    cases c with
    | next now j =>
      obtain ⟨-, -, -, -, he, -⟩ := step_next h
      rcases he with he | ⟨_, _, _, he⟩ <;> exact ⟨last, by simp [he, hl], hge⟩
    | started r now =>
      obtain ⟨-, rfl, rfl⟩ := step_started h
      have := g.resumePast last hl
      cases r
      · exact ⟨_, rfl, by omega⟩
      · exact ⟨last, hl, hge⟩
    | failed => obtain ⟨-, rfl⟩ := step_failed h; exact ⟨last, hl, hge⟩
    | succeeded => obtain ⟨-, rfl⟩ := step_succeeded h; exact ⟨last, hl, hge⟩
    | refused => obtain ⟨-, rfl⟩ := step_refused h; exact ⟨last, hl, hge⟩
    | needsLogin => obtain ⟨-, rfl⟩ := step_needsLogin h; exact ⟨last, hl, hge⟩
    | networkBack => cases hc
    | hurry => cases hc
  · obtain ⟨-, rfl, rfl⟩ := step_started h₁
    exact ⟨g₁, _, rfl, Nat.le_refl _⟩

/-! ## Rule d: limits on the number of attempts in any time window

These hold for every part `mid` of a run, so a window may open at any moment.
-/

/-- The system's clock never goes back. -/
theorem clock_grows {s s' : Sys} {c : Call} (h : s.step c = some s') : s.clock ≤ s'.clock := by
  cases c with
  | next now j => obtain ⟨hc, hc', -⟩ := step_next h; omega
  | started r now => obtain ⟨-, -, rfl⟩ := step_started h; exact Nat.le_refl _
  | failed => obtain ⟨-, rfl⟩ := step_failed h; exact Nat.le_refl _
  | succeeded => obtain ⟨-, rfl⟩ := step_succeeded h; exact Nat.le_refl _
  | refused => obtain ⟨-, rfl⟩ := step_refused h; exact Nat.le_refl _
  | needsLogin => obtain ⟨-, rfl⟩ := step_needsLogin h; exact Nat.le_refl _
  | networkBack => cases h; exact Nat.le_refl _
  | hurry => cases h; exact Nat.le_refl _

/-- In any window, at most one login starts, plus one for each 35 s of the
window. Nudges do not change this. -/
theorem login_rate {t : Nat} {m s : Sys} {pre mid : List Call}
    (h₁ : (init t).run pre = some m) (h₂ : m.run mid = some s) :
    35000 * mid.countP isLogin ≤ (s.clock - m.clock) + 35000 := by
  have g := good_run (good_init t) h₁
  have key := run_induct
    (P := fun pre s => Good s ∧ m.clock ≤ s.clock ∧
      (pre.countP isLogin = 0 ∨
        35000 * pre.countP isLogin + m.clock ≤ s.ladder.lastLogin + 35000))
    (Q := fun _ => True) ?_ mid [] m s (by simp) ⟨g, Nat.le_refl _, .inl (by simp)⟩ h₂
  · obtain ⟨g, hc, hn⟩ := key
    have := g.loginPast
    simp only [List.nil_append] at hn
    omega
  · intro pre c s s' _ ⟨g, hc, hn⟩ h
    have grow := lastLogin_grows g h
    refine ⟨good_step g h, Nat.le_trans hc (clock_grows h), ?_⟩
    simp only [List.countP_append, List.countP_singleton]
    by_cases hl : isLogin c = true
    · cases c <;> try (cases hl; done)
      rename_i r now
      cases r <;> try (cases hl; done)
      obtain ⟨hp, rfl, rfl⟩ := step_started h
      have ready := (g.told _ hp).2.2
      have low := g.gapLow
      simp only [Ladder.started, Ready, loginGapMin, hl, ite_true] at *
      omega
    · simp only [hl, Bool.false_eq_true, ite_false, Nat.add_zero] at *
      omega

/-- How far a series of resumes may run ahead of one resume per 24 s: the
first gaps are shorter than the last one of 30 s less 20 %. -/
def headStart : Nat → Nat
  | 0 => 0
  | 1 => 24000
  | 2 => 47200
  | 3 => 69600
  | 4 => 90400
  | 5 => 108000
  | _ => 119200

theorem headStart_step (n : Nat) (h : n ≠ 0) :
    headStart n + 24000 ≤ headStart (n + 1) + 4 * resumeGap n / 5 := by
  match n with
  | 0 => exact absurd rfl h
  | 1 | 2 | 3 | 4 | 5 => decide
  | n + 6 => simp [headStart, resumeGap]

theorem headStart_bounds (n : Nat) :
    headStart n ≤ headStart (n + 1) ∧ 24000 ≤ headStart (n + 1) ∧ headStart n ≤ 119200 := by
  match n with
  | 0 | 1 | 2 | 3 | 4 | 5 => decide
  | n + 6 => simp [headStart]

/-- In any window, the resumes stay under one for each 24 s of the window, plus
one for each nudge, plus a head start of 119.2 s (fewer than 5 resumes). -/
theorem resume_rate {t : Nat} {m s : Sys} {pre mid : List Call}
    (h₁ : (init t).run pre = some m) (h₂ : m.run mid = some s) :
    24000 * mid.countP isResume ≤
      (s.clock - m.clock) + 24000 * mid.countP isNudge + 119200 := by
  have g := good_run (good_init t) h₁
  have key := run_induct
    (P := fun pre s => Good s ∧ m.clock ≤ s.clock ∧
      (pre.countP isResume = 0 ∨
        match s.ladder.lastResume with
        | none => 24000 * pre.countP isResume + 24000 + m.clock ≤
            s.clock + 24000 * pre.countP isNudge + headStart s.ladder.resumes
        | some last =>
          (s.ladder.resumes ≠ 0 ∧ 24000 * pre.countP isResume + m.clock ≤
            last + 24000 * pre.countP isNudge + headStart s.ladder.resumes) ∨
          (last + 300000 ≤ s.clock ∧ s.ladder.resumes = 0 ∧
            24000 * pre.countP isResume + m.clock ≤
              last + 24000 * pre.countP isNudge + 119200)))
    (Q := fun _ => True) ?_ mid [] m s (by simp) ⟨g, Nat.le_refl _, .inl (by simp)⟩ h₂
  · obtain ⟨g, hc, hn⟩ := key
    have hb := (headStart_bounds s.ladder.resumes).2.2
    have hp := g.resumePast
    simp only [List.nil_append] at hn
    cases hl : s.ladder.lastResume with
    | none => simp only [hl] at hn; omega
    | some last => have := hp last hl; simp only [hl] at hn; omega
  · intro pre c s s' _ ⟨g, hc, hn⟩ h
    refine ⟨good_step g h, Nat.le_trans hc (clock_grows h), ?_⟩
    have hb := headStart_bounds s.ladder.resumes
    have nudge : ∀ l : Ladder, l.lastResume = none → l.resumes = s.ladder.resumes →
        (pre.countP isResume = 0 ∨
          24000 * pre.countP isResume + 24000 + m.clock ≤
            s.clock + 24000 * (pre.countP isNudge + 1) + headStart l.resumes) := by
      intro l _ hr
      rw [hr]
      cases hl : s.ladder.lastResume with
      | none => simp only [hl] at hn; omega
      | some last => have := g.resumePast last hl; simp only [hl] at hn; omega
    simp only [List.countP_append, List.countP_singleton]
    cases c with
    | next now j =>
      obtain ⟨hc₁, hc₂, -, -, hl, -⟩ := step_next h
      simp only [isResume, isNudge, Bool.false_eq_true, ite_false, Nat.add_zero]
      rcases hl with hl | ⟨last, hlast, hq, hl⟩
      · rw [hl, hc₂]
        cases hr : s.ladder.lastResume with
        | none => simp only [hr] at hn ⊢; omega
        | some last => simp only [hr] at hn ⊢; omega
      · simp only [quietReset] at hq
        simp only [hl, hc₂, hlast] at hn ⊢
        rcases hn with hn | hn
        · exact .inl hn
        · exact .inr (.inr ⟨hq, trivial, by omega⟩)
    | started r now =>
      obtain ⟨hp, rfl, rfl⟩ := step_started h
      cases r with
      | login => simpa [Ladder.started, isResume, isNudge] using hn
      | resume =>
        have ready := (g.told _ hp).2.2
        have hs := headStart_step s.ladder.resumes
        have past := g.resumePast
        simp only [Ladder.started, isResume, isNudge, Ready, quietReset] at *
        right
        simp
        cases hl : s.ladder.lastResume with
        | none => simp only [hl] at hn; omega
        | some last =>
          have := ready last hl
          have := past last hl
          simp only [hl] at hn
          by_cases h0 : s.ladder.resumes = 0
          · omega
          · have := hs h0
            omega
    | failed => obtain ⟨-, rfl⟩ := step_failed h; simpa [Ladder.failed, isResume, isNudge] using hn
    | succeeded =>
      obtain ⟨-, rfl⟩ := step_succeeded h; simpa [Ladder.succeeded, isResume, isNudge] using hn
    | refused =>
      obtain ⟨-, rfl⟩ := step_refused h; simpa [Ladder.refused, isResume, isNudge] using hn
    | needsLogin =>
      obtain ⟨-, rfl⟩ := step_needsLogin h; simpa [Ladder.needsLogin, isResume, isNudge] using hn
    | networkBack =>
      cases h
      simpa [Ladder.networkBack, isResume, isNudge] using nudge s.ladder.networkBack rfl rfl
    | hurry =>
      cases h
      simpa [Ladder.hurry, isResume, isNudge] using nudge s.ladder.hurry rfl rfl

/-! ## Recovery never gets stuck -/

/-- Every wait is longer than zero and at most 5 minutes. -/
theorem waits_are_bounded {t : Nat} {s : Sys} {cs : List Call}
    (h : (init t).run cs = some s) (now : Nat) (j : Int) (later : s.clock ≤ now) (ms : Nat)
    (hw : (s.ladder.next now j).2 = .wait ms) : 0 < ms ∧ ms ≤ 300000 := by
  have g := good_run (good_init t) h
  have hl := g.loginPast
  have hh := g.gapHigh
  simp only [loginGapMax] at hh
  unfold Ladder.next Ladder.stepAt at hw
  split at hw
  · cases hw
  · split at hw
    · simp only at hw
      split at hw
      · cases hw; omega
      · cases hw
    · split at hw
      · cases hw
      · rename_i last hr
        have := g.resumePast last hr
        have := (jittered_bounds (resumeGap s.ladder.resumes) j).2
        have := (resumeGap_bounds s.ladder.resumes).2
        split at hw
        · cases hw
        · simp only at hw
          split at hw
          · cases hw; omega
          · cases hw

/-- With fewer than 15 failures in a row, an attempt is always due within
5 minutes of the last call. -/
theorem an_attempt_is_due_within_5_minutes {t : Nat} {s : Sys} {cs : List Call}
    (h : (init t).run cs = some s) (goOn : failuresInARow cs < 15)
    (now : Nat) (j : Int) (later : s.clock + 300000 ≤ now) :
    (s.ladder.next now j).2 = .attempt s.ladder.rung := by
  have g := good_run (good_init t) h
  have hl := g.loginPast
  have hh := g.gapHigh
  have hf := failures_match h
  simp only [loginGapMax] at hh
  unfold Ladder.next Ladder.stepAt
  rw [ite_eq_right (by simp only [maxFailures]; omega)]
  split
  · rename_i hr
    simp only [hr]
    rw [ite_eq_right (by omega)]
  · rename_i hr
    split
    · simp [hr]
    · rename_i last hq
      have := g.resumePast last hq
      rw [ite_eq_left (by simp only [quietReset]; omega)]
      simp [hr]

/-! ## The limits are reached

Each example is a run that the caller can make, so no theorem above holds only
because there is nothing to check. -/

/-- 16 attempts without a success: a resume that needs a login, then 15 failed
logins. -/
example :
    let login (i : Nat) : List Call :=
      [.next (300000 * i) 0, .started .login (300000 * i), .failed]
    let calls := [.next 0 0, .started .resume 0, .needsLogin] ++
      ((List.range 15).map (fun i => login (i + 1))).flatten
    ((init 0).run calls).isSome ∧ calls.countP isAttempt = 16 := by decide

/-- Two logins exactly 35 s apart. -/
example : ((init 0).run
    [.next 0 0, .started .resume 0, .refused,
      .next 35000 0, .started .login 35000, .succeeded,
      .next 36000 0, .started .resume 36000, .refused,
      .next 70000 0, .started .login 70000]).isSome := by decide

/-- Two resumes exactly 800 ms apart. -/
example : ((init 0).run
    [.next 0 0, .started .resume 0, .failed,
      .next 800 (-1000), .started .resume 800]).isSome := by decide

/-! ## The proofs use only Lean's own logic

A proof with a hole would list `sorryAx` here. -/

/-- info: 'Recovery.stops_exactly_after_15_failures' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in #print axioms stops_exactly_after_15_failures

/-- info: 'Recovery.a_stop_is_final' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in #print axioms a_stop_is_final

/-- info: 'Recovery.at_most_16_attempts_without_success' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in #print axioms at_most_16_attempts_without_success

/-- info: 'Recovery.logins_are_35_s_apart' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in #print axioms logins_are_35_s_apart

/-- info: 'Recovery.first_login_waits_35_s' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in #print axioms first_login_waits_35_s

/-- info: 'Recovery.a_failed_login_doubles_the_gap' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in #print axioms a_failed_login_doubles_the_gap

/-- info: 'Recovery.resumes_are_800_ms_apart' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in #print axioms resumes_are_800_ms_apart

/-- info: 'Recovery.login_rate' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in #print axioms login_rate

/-- info: 'Recovery.resume_rate' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in #print axioms resume_rate

/-- info: 'Recovery.waits_are_bounded' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in #print axioms waits_are_bounded

/-- info: 'Recovery.an_attempt_is_due_within_5_minutes' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in #print axioms an_attempt_is_due_within_5_minutes

/-! ## Traces for the Rust conformance test -/

/-- A small random generator, so that every run prints the same traces. -/
structure Dice where
  seed : Nat

abbrev Roll := StateM Dice

/-- A number below `n`. -/
def below (n : Nat) : Roll Nat := do
  let d ← get
  let seed := (d.seed * 1103515245 + 12345) % 2147483648
  set { d with seed }
  return seed / 65536 % n

/-- An entry of a weighted list. -/
def pick {α : Type} (default : α) (table : List (Nat × α)) : Roll α := do
  let roll ← below (table.map (·.1)).sum
  let rec go (roll : Nat) : List (Nat × α) → α
    | [] => default
    | (weight, a) :: rest => if roll < weight then a else go (roll - weight) rest
  return go roll table

/-- The odds of each result, and of a nudge, in one trace, and the least number
of calls. -/
structure Mood where
  failed : Nat
  refused : Nat
  needsLogin : Nat
  succeeded : Nat
  nudge : Nat
  calls : Nat

def moods : List Mood := [
  ⟨30, 8, 4, 20, 10, 10⟩,  -- a bit of everything
  ⟨60, 1, 0, 0, 0, 60⟩,    -- a dead server, up to the stop
  ⟨30, 0, 0, 1, 0, 20⟩,    -- long series of resumes
  ⟨2, 0, 0, 30, 5, 10⟩,    -- a flapping path that resumes well
  ⟨30, 30, 10, 3, 5, 20⟩,  -- mostly logins
  ⟨30, 3, 3, 1, 40, 10⟩,   -- many nudges
  ⟨30, 0, 60, 0, 0, 60⟩]   -- a lost session and failed logins, up to the stop

/-- When to ask `next` again, with which jitter. After a wait it often asks at
the exact end of the wait or 1 ms before it, with the same jitter. -/
def question (s : Sys) (last : Option (Nat × Int)) : Roll Call := do
  let jitter : Int := (← below 2001) - 1000
  let jitter ← pick jitter [(16, jitter), (1, -1000), (1, 1000), (1, -1500), (1, 1500)]
  let small ← below 3000
  let large ← below 400000
  let quiet := match s.ladder.lastResume with
    | some at' => at' + quietReset - s.clock
    | none => 0
  match last with
  | some (ms, same) =>
    pick (.next (s.clock + ms) same) [
      (12, .next (s.clock + ms) same),
      (4, .next (s.clock + ms - 1) same),
      (3, .next (s.clock + ms) jitter),
      (2, .next (s.clock + small) jitter)]
  | none =>
    pick (.next s.clock jitter) [
      (8, .next s.clock jitter),
      (8, .next (s.clock + small) jitter),
      (1, .next (s.clock + large) jitter),
      (1, .next (s.clock + quiet) jitter),
      (1, .next (s.clock + (quiet - 1)) jitter)]

/-- The next call of a trace. -/
def choose (mood : Mood) (s : Sys) (last : Option (Nat × Int)) : Roll Call := do
  let nudge ← pick Call.networkBack [(1, .networkBack), (1, .hurry)]
  match s.phase with
  | .told rung => return .started rung s.clock
  | .busy rung =>
    let onlyResume (n : Nat) := if rung = .resume then n else 0
    pick .failed [
      (mood.failed, .failed), (onlyResume mood.refused, .refused),
      (onlyResume mood.needsLogin, .needsLogin), (mood.succeeded, .succeeded),
      (1, nudge)]
  | .idle => pick (← question s last) [(100 - mood.nudge, ← question s last), (mood.nudge, nudge)]

def Rung.json : Rung → String
  | .resume => "\"resume\""
  | .login => "\"login\""

def Step.json : Step → String
  | .attempt rung => rung.json
  | .wait ms => "{\"wait\":" ++ toString ms ++ "}"
  | .stop => "\"stop\""

/-- One call as JSON. `next` also carries the model's answer. -/
def Call.json (l : Ladder) : Call → String
  | .next now jitter =>
    s!"\{\"next\":[{now},{jitter},{(l.next now jitter).2.json}]}"
  | .started rung now => s!"\{\"started\":[{rung.json},{now}]}"
  | .failed => "\"failed\""
  | .refused => "\"refused\""
  | .needsLogin => "\"needs_login\""
  | .succeeded => "\"succeeded\""
  | .networkBack => "\"network_back\""
  | .hurry => "\"hurry\""

/-- Up to `length` more calls of a trace. It ends early at the third stop. -/
def trace (mood : Mood) (s : Sys) (last : Option (Nat × Int)) (stops : Nat) :
    (length : Nat) → Roll (List String)
  | 0 => return []
  | length + 1 => do
    if stops = 3 then return []
    let call ← choose mood s last
    let answer := match call with
      | .next now jitter => some ((s.ladder.next now jitter).2, jitter)
      | _ => none
    let last := match answer with
      | some (.wait ms, jitter) => some (ms, jitter)
      | _ => none
    let stops := match answer with
      | some (.stop, _) => stops + 1
      | _ => stops
    match s.step call with
    | none => return ["\"the generator made a call that the caller cannot make\""]
    | some s' => return call.json s.ladder :: (← trace mood s' last stops length)

def traces : Roll (List String) :=
  (List.range 245).mapM fun i => do
    let mood := moods[i % moods.length]?.getD ⟨1, 1, 1, 1, 1, 10⟩
    let more ← below 35
    let calls ← trace mood (init 0) none 0 (mood.calls + more)
    return "[" ++ ",".intercalate calls ++ "]"

end Recovery

def main : IO Unit := do
  for line in (Recovery.traces.run ⟨20260101⟩).1 do
    IO.println line
