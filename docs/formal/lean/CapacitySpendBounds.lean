import Std

namespace CapacitySpendBounds

structure Key where
  owner : Nat
  generation : Nat
  deriving DecidableEq

abbrev Units := { n : Nat // 0 < n }

inductive Status where
  | active
  | suspect

structure Request where
  id : Nat
  key : Key
  units : Units
  expires : Nat

structure Permit extends Request where
  status : Status

def held : List Permit → Nat
  | [] => 0
  | p :: ps => p.units.val + held ps

inductive Decision where
  | existing (p : Permit)
  | grant
  | exhausted

def decideAcquire (limit : Nat) (ps : List Permit) (req : Request) : Decision :=
  match ps.find? (fun p => p.key == req.key) with
  | some p => .existing p
  | none => if held ps + req.units.val > limit then .exhausted else .grant

def acquire (limit : Nat) (ps : List Permit) (req : Request) : List Permit :=
  match decideAcquire limit ps req with
  | .grant => ⟨req, .active⟩ :: ps
  | .existing _ | .exhausted => ps

def expire (now : Nat) (ps : List Permit) : List Permit :=
  ps.map fun p => if p.expires ≤ now then { p with status := .suspect } else p

def release (id : Nat) (key : Key) (ps : List Permit) : List Permit :=
  ps.filter fun p => !(p.id == id && p.key == key)

inductive Op where
  | request (req : Request)
  | alarm (now : Nat)
  | provenAbsent (id : Nat) (key : Key)

def step (limit : Nat) (ps : List Permit) : Op → List Permit
  | .request req => acquire limit ps req
  | .alarm now => expire now ps
  | .provenAbsent id key => release id key ps

variable {ps : List Permit} {req : Request} {p : Permit} {limit : Nat}

theorem existing_unchanged (h : decideAcquire limit ps req = .existing p) :
    acquire limit ps req = ps ∧ held (acquire limit ps req) = held ps := by
  simp [acquire, h]

theorem retry_existing (mem : p ∈ ps) (same : p.key = req.key) (cap : Nat) :
    ∃ q ∈ ps, q.key = req.key ∧ decideAcquire cap ps req = .existing q := by
  unfold decideAcquire
  cases h : ps.find? (fun q => q.key == req.key) with
  | some q =>
    have matchesKey := List.find?_some h
    exact ⟨q, List.mem_of_find?_eq_some h, eq_of_beq matchesKey, rfl⟩
  | none =>
    have missing := List.find?_eq_none.mp h p mem
    simp [same] at missing

theorem acquire_bound (b : held ps ≤ limit) :
    held (acquire limit ps req) ≤ limit := by
  unfold acquire decideAcquire
  split
  · rename_i grant
    split at grant
    · contradiction
    · split at grant
      · contradiction
      · simp [held]
        omega
  · exact b
  · exact b

theorem suspect_counted (now : Nat) (rows : List Permit) :
    held (expire now rows) = held rows := by
  induction rows with
  | nil => rfl
  | cons row rows ih =>
    simp only [expire, List.map_cons, held] at ih ⊢
    rw [ih]
    split <;> rfl

theorem release_bound (id : Nat) (key : Key) (rows : List Permit) :
    held (release id key rows) ≤ held rows := by
  induction rows with
  | nil => exact Nat.le_refl _
  | cons row rows ih =>
    simp only [release, List.filter_cons, held] at ih ⊢
    split
    · simp only [held]
      omega
    · omega

theorem trace_bound (ops : List Op) (b : held ps ≤ limit) :
    held (ops.foldl (step limit) ps) ≤ limit := by
  induction ops generalizing ps with
  | nil => exact b
  | cons op rest ih =>
    apply ih
    cases op with
    | request _ => exact acquire_bound b
    | alarm now => simpa only [step, suspect_counted] using b
    | provenAbsent id key => exact Nat.le_trans (release_bound id key ps) b

theorem gate_bound (maxUnits : Nat) (ops : List Op) :
    held (ops.foldl (step maxUnits) []) ≤ maxUnits :=
  trace_bound ops (Nat.zero_le _)

-- charges are the output of billing at one fixed instant, in millionths of a dollar
inductive Entry where
  | pending
  | live (charge : Nat)
  | released (charge : Nat)
  | refused

def slots : List Entry → Nat
  | [] => 0
  | .pending :: es | .live _ :: es => 1 + slots es
  | _ :: es => slots es

def accrued : List Entry → Nat
  | [] => 0
  | .live cost :: es | .released cost :: es => cost + accrued es
  | _ :: es => accrued es

def reservations (minimum : Nat) : List Entry → Nat
  | [] => 0
  | .pending :: es => minimum + reservations minimum es
  | _ :: es => reservations minimum es

def committed (minimum : Nat) (es : List Entry) :=
  accrued es + reservations minimum es

structure Run where
  deadline : Nat
  ended : Bool
  maxMachines : Nat
  spendCap : Nat
  minimum : Nat

def canAdmit (r : Run) (es : List Entry) (now : Nat) : Bool :=
  !r.ended && now < r.deadline && slots es < r.maxMachines &&
    committed r.minimum es + r.minimum ≤ r.spendCap

theorem reservation_monotone (minimum : Nat) (es : List Entry) :
    accrued es ≤ committed minimum es ∧
    committed minimum es ≤ committed minimum (.pending :: es) ∧
    committed minimum (.pending :: es) = committed minimum es + minimum := by
  simp [committed, accrued, reservations]
  omega

theorem admission_bounds (r : Run) (es : List Entry) (now : Nat)
    (ok : canAdmit r es now = true) :
    slots es < r.maxMachines ∧ committed r.minimum es + r.minimum ≤ r.spendCap ∧
    slots (.pending :: es) ≤ r.maxMachines ∧ committed r.minimum (.pending :: es) ≤ r.spendCap := by
  simp [canAdmit] at ok
  rw [(reservation_monotone r.minimum es).2.2]
  simp only [slots]
  omega

end CapacitySpendBounds
