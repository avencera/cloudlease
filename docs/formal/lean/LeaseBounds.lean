import Std

namespace LeaseBounds

structure Policy where
  grace : Nat
  timeout : Nat
  duration : Nat
  valid : 0 < grace ∧ grace ≤ duration ∧ 0 < timeout ∧ timeout ≤ duration

structure Lease where
  id : Nat
  started : Nat
  lastBeat : Nat
  sequence : Nat
  due : Nat
  hard : Nat

def deadline (p : Policy) (now : Nat) (cap : Option Nat) : Nat :=
  let longest := now + p.duration
  min longest (cap.getD longest)

def start (p : Policy) (id now : Nat) (cap : Option Nat) : Option Lease :=
  let hard := deadline p now cap
  if hard ≤ now then none
  else some ⟨id, now, now, 0, min (now + p.grace) hard, hard⟩

inductive Expiry where
  | hardDeadline
  | heartbeatMissed

def expiry (l : Lease) (now : Nat) : Option Expiry :=
  if l.hard ≤ now then some .hardDeadline
  else if l.due ≤ now then some .heartbeatMissed else none

def ensureLive (l : Lease) (id now : Nat) : Bool :=
  id == l.id && l.lastBeat ≤ now && (expiry l now).isNone

def heartbeat (p : Policy) (l : Lease) (id now seq : Nat) : Option Lease :=
  if ensureLive l id now && l.sequence < seq then
    some { l with lastBeat := now, sequence := seq, due := min (now + p.timeout) l.hard }
  else none

def renew (p : Policy) (l : Lease) (id now : Nat) : Option Lease :=
  heartbeat p l id now (l.sequence + 1)

def Bounds (p : Policy) (cap : Option Nat) (l : Lease) : Prop :=
  l.started ≤ l.lastBeat ∧ l.due ≤ l.hard ∧ l.hard ≤ l.started + p.duration ∧
    ∀ c, cap = some c → l.hard ≤ c

def Advances (l next : Lease) : Prop :=
  next.id = l.id ∧ next.started = l.started ∧ next.hard = l.hard ∧
  l.lastBeat ≤ next.lastBeat ∧ l.sequence < next.sequence ∧ next.due ≤ next.hard

variable {p : Policy} {id now seq : Nat} {cap : Option Nat} {l next : Lease}

theorem start_bounds (h : start p id now cap = some l) : Bounds p cap l := by
  unfold start at h
  dsimp at h
  split at h
  · contradiction
  · cases h
    cases cap <;> simp [Bounds, deadline] <;> omega

theorem live_iff : ensureLive l id now = true ↔
    id = l.id ∧ l.lastBeat ≤ now ∧ now < l.due ∧ now < l.hard := by
  simp [ensureLive, expiry]
  split
  · simp
    omega
  · split <;> simp <;> omega

theorem heartbeat_advances (h : heartbeat p l id now seq = some next) :
    Advances l next := by
  unfold heartbeat at h
  split at h
  · rename_i accepted
    simp only [Bool.and_eq_true, live_iff, decide_eq_true_eq] at accepted
    cases h
    exact ⟨rfl, rfl, rfl, accepted.1.2.1, accepted.2, Nat.min_le_right ..⟩
  · contradiction

theorem renew_advances (h : renew p l id now = some next) : Advances l next :=
  heartbeat_advances h

theorem expiry_rejects (late : l.due ≤ now ∨ l.hard ≤ now) :
    heartbeat p l id now seq = none ∧ renew p l id now = none := by
  have dead : ensureLive l id now = false := by
    apply Bool.eq_false_iff.mpr
    intro h
    have := live_iff.mp h
    omega
  simp [renew, heartbeat, dead]

theorem preserve_bounds (b : Bounds p cap l) (a : Advances l next) :
    Bounds p cap next := by
  obtain ⟨_, hs, hh, ht, _, hd⟩ := a
  refine ⟨?_, hd, ?_, ?_⟩
  · rw [hs]
    exact Nat.le_trans b.1 ht
  · rw [hh, hs]
    exact b.2.2.1
  · rw [hh]
    exact b.2.2.2

inductive Trace (policy : Policy) (limit : Option Nat) : Lease → Prop where
  | initial {id now : Nat} {l : Lease} : start policy id now limit = some l → Trace policy limit l
  | beat {l next : Lease} {id now seq : Nat} :
      Trace policy limit l → heartbeat policy l id now seq = some next → Trace policy limit next
  | refresh {l next : Lease} {id now : Nat} :
      Trace policy limit l → renew policy l id now = some next → Trace policy limit next

theorem trace_bounds (run : Trace p cap l) : Bounds p cap l := by
  induction run with
  | initial h => exact start_bounds h
  | beat _ h ih => exact preserve_bounds ih (heartbeat_advances h)
  | refresh _ h ih => exact preserve_bounds ih (renew_advances h)

def ceilingMs (hard : Nat) := hard / 1000 * 1000

theorem ceiling_floor (hard : Nat) :
    ceilingMs hard ≤ hard ∧ hard < ceilingMs hard + 1000 := by
  unfold ceilingMs
  omega

end LeaseBounds
