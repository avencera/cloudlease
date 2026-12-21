import Std

namespace HoldingLifecycle

def budget := 90000
def settle := 120000

structure Kind where
  name : Nat
  rank : Nat
  deriving DecidableEq

-- a requested slot becomes a tagged target, a recorded slot a known ID
inductive Target where
  | tagged (kind : Kind) (deadline : Nat)
  | known (kind : Kind) (id : Nat)
  deriving DecidableEq

def Target.kind : Target → Kind
  | .tagged k _ | .known k _ => k

def createsUntil : List Target → Nat
  | [] => 0
  | .tagged _ deadline :: rest => max deadline (createsUntil rest)
  | .known _ _ :: rest => createsUntil rest

inductive Holding where
  | leased (slots : List Target)
  | releasing (since horizon : Nat) (pending : List Target) (attempt : Nat)
  | released

inductive Op where
  | requestCreate (kind : Kind) (now : Nat)
  | recordCreated (kind : Kind) (id : Nat)
  | heartbeat
  | renew
  | release (now : Nat)
  | revoke (now : Nat)
  | expire (now : Nat)
  | confirmGone (kind : Kind) (id : Nat)
  | confirmUnseen (kind : Kind) (id sent : Nat)
  | resolveTagged (kind : Kind) (deadline sent : Nat) (found : List Nat)
  | retryLater

def progress (since horizon : Nat) : List Target → Holding
  | [] => .released
  | t :: ts => .releasing since horizon (t :: ts) 0

-- rejection and a premature negative leave the stored holding untouched
def replace (since horizon : Nat) (ts : List Target) (attempt : Nat)
    (target : Target) (found : List Target) : Holding :=
  if target ∈ ts ∧ (∀ x ∈ ts, target.kind.rank ≤ x.kind.rank) then
    progress since horizon (found ++ ts.erase target)
  else .releasing since horizon ts attempt

def step (h : Holding) (op : Op) : Holding :=
  match h, op with
  | .leased slots, .requestCreate k now =>
    if slots.any (fun x => x.kind == k) then h
    else .leased (.tagged k (now + budget) :: slots)
  | .leased slots, .recordCreated k id =>
    .leased (slots.map fun x => match x with
      | .tagged kind _ => if kind = k then .known k id else x
      | .known .. => x)
  | .leased slots, .release now | .leased slots, .revoke now | .leased slots, .expire now =>
    progress now (createsUntil slots) slots
  | .releasing s u ts n, .confirmGone k id =>
    replace s u ts n (.known k id) []
  | .releasing s u ts n, .confirmUnseen k id sent =>
    if sent < s + settle then h else replace s u ts n (.known k id) []
  | .releasing s u ts n, .resolveTagged k deadline sent found =>
    if found = [] ∧ sent < max s u + settle then h
    else replace s u ts n (.tagged k deadline) (found.map (.known k))
  | .releasing s u ts n, .retryLater => .releasing s u ts (n + 1)
  | _, .heartbeat | _, .renew | _, _ => h

theorem released_step (op : Op) : step .released op = .released := by
  cases op <;> rfl

theorem released_trace (ops : List Op) :
    ops.foldl step .released = .released := by
  induction ops with
  | nil => rfl
  | cons op rest ih => simp [released_step, ih]

variable {s u n sent deadline id : Nat} {ts : List Target} {k : Kind} {lower : Target}

theorem rank_blocks (t : Target) (found : List Target)
    (pending : lower ∈ ts) (earlier : lower.kind.rank < t.kind.rank) :
    replace s u ts n t found = .releasing s u ts n := by
  unfold replace
  apply ite_eq_right
  intro h
  exact Nat.not_le_of_lt earlier (h.2 lower pending)

theorem rank_order (pending : lower ∈ ts) (earlier : lower.kind.rank < k.rank)
    (found : List Nat) :
    let h := Holding.releasing s u ts n
    step h (.confirmGone k id) = h ∧ step h (.confirmUnseen k id sent) = h ∧
      step h (.resolveTagged k deadline sent found) = h := by
  have known := rank_blocks (s := s) (u := u) (n := n) (.known k id) [] pending earlier
  have tagged := rank_blocks (s := s) (u := u) (n := n) (.tagged k deadline)
    (found.map (.known k)) pending earlier
  simp [step, known, tagged]

theorem early_empty (early : sent < max s u + settle) :
    let h := Holding.releasing s u ts n
    step h (.resolveTagged k deadline sent []) = h := by
  simp [step, early]

theorem early_unseen (early : sent < s + settle) :
    let h := Holding.releasing s u ts n
    step h (.confirmUnseen k id sent) = h := by
  simp [step, early]

theorem deadline_bound (pending : Target.tagged k deadline ∈ ts) :
    deadline ≤ createsUntil ts := by
  induction ts with
  | nil => contradiction
  | cons t ts ih =>
    cases t <;> simp [createsUntil] at pending ⊢
    · rcases pending with ⟨_, rfl⟩ | mem
      · omega
      · have := ih mem
        omega
    · exact ih pending

end HoldingLifecycle
