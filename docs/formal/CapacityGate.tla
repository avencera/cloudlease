------------------------- MODULE CapacityGate -------------------------
EXTENDS Naturals
CONSTANT Fault

\* Two candidate IDs for the same key exercise retry and stale release
Ids == {1, 2, 3, 4}
Owner(p) == IF p = 4 THEN 2 ELSE 1
Gen(p) == IF p = 3 THEN 2 ELSE 1
Same(p,q) == Owner(p) = Owner(q) /\ Gen(p) = Gen(q)
Units(p) == IF p <= 2 THEN 1 ELSE 2
Weight(s) == (IF 1 \in s THEN Units(1) ELSE 0) +
             (IF 2 \in s THEN Units(2) ELSE 0) +
             (IF 3 \in s THEN Units(3) ELSE 0) +
             (IF 4 \in s THEN Units(4) ELSE 0)

VARIABLES held, suspect, busy, present, limit, allowance, stale, unproven
Counted == IF Fault = 3 THEN held \ suspect ELSE held
Existing(p) == \E q \in held : Same(p,q)

Init == /\ held = {} /\ suspect = {} /\ busy = {} /\ present = {}
        /\ limit = 3 /\ allowance = 3 /\ stale = FALSE /\ unproven = FALSE

\* Requests may arrive in any order. Lookup, sum and insert are synchronous
Acquire(p) ==
    /\ IF Existing(p) /\ Fault # 2
       THEN UNCHANGED <<held, busy, allowance>>
       ELSE /\ Weight(Counted) + Units(p) <= limit + (IF Fault = 1 THEN 1 ELSE 0)
            /\ allowance' = limit
            /\ held' = held \cup {p} /\ busy' = busy \cup {p}
    /\ UNCHANGED <<suspect, present, limit, stale, unproven>>

Override(n) ==
    /\ limit' = n
    /\ allowance' = IF Weight(held) > n THEN Weight(held) ELSE n
    /\ UNCHANGED <<held, suspect, busy, present, stale, unproven>>

Expire(p) ==
    /\ p \in held /\ suspect' = suspect \cup {p}
    /\ UNCHANGED <<held, busy, present, limit, allowance, stale, unproven>>

Create(p) ==
    /\ p \in busy /\ present' = present \cup {p}
    /\ UNCHANGED <<held, suspect, busy, limit, allowance, stale, unproven>>

\* A missing owner may leave an orphan. A released owner leaves none
End(p) ==
    /\ p \in busy /\ busy' = busy \ {p}
    /\ UNCHANGED <<held, suspect, present, limit, allowance, stale, unproven>>

Confirm(p) ==
    /\ p \in present /\ present' = present \ {p}
    /\ UNCHANGED <<held, suspect, busy, limit, allowance, stale, unproven>>

\* Index the supplied owner and generation independently of the permit ID
Release(p,id,key,bySweep,complete) ==
    LET exact == p = id /\ Same(p,key)
        proof == p \notin busy /\ p \notin present /\ (~bySweep \/ complete)
    IN /\ p \in held
       /\ ~bySweep \/ p \in suspect
       /\ exact \/ (Fault = 4 /\ (p = id \/ Same(p,key)))
       /\ proof \/ ~exact \/ (bySweep /\ Fault = 5)
       /\ held' = held \ {p} /\ suspect' = suspect \ {p}
       /\ stale' = ~exact /\ unproven' = ~proof
       /\ UNCHANGED <<busy, present, limit, allowance>>

Next == \/ \E p \in Ids : Acquire(p) \/ Expire(p) \/ Create(p) \/ End(p) \/ Confirm(p)
        \/ \E n \in {1,3} : Override(n)
        \/ \E p \in held :
              \/ Release(p,p,p,FALSE,TRUE)
              \/ \E complete \in BOOLEAN : Release(p,p,p,TRUE,complete)
              \/ \E q \in Ids : Release(p,q,p,FALSE,TRUE) \/ Release(p,p,q,FALSE,TRUE)

WithinLimit == Weight(held) <= allowance
UniqueOwnerGen == \A p,q \in held : Same(p,q) => p = q
SuspectCounted == suspect \subseteq Counted
NoStaleRelease == ~stale
PermitSound == ~unproven /\ (busy \cup present) \subseteq held
=======================================================================
