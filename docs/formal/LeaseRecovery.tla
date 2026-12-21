----------------------- MODULE LeaseRecovery -----------------------
EXTENDS Naturals
CONSTANT Fault, Stale

\* Milliseconds from a whole second. The saved request precedes every send
Deadline == 90000
Settle == 120000
Hard == 240500
Ceiling == Hard - (Hard % 1000)
EndTime == Hard + Settle
Times == {0, 89999, Deadline, 120000, 209999, 210000, 239999, Ceiling, Hard, EndTime}

\* Two distinct observations of the same owner with a shared kind or bare ID
Current == 1
Orphan == 2
Resources == {Current,Orphan}
Generation(r) == IF r = Current THEN 2 ELSE Stale
Kind(r) == IF r = Current \/ Stale = 3 THEN "server" ELSE "disk"
Id(r) == IF r = Orphan /\ Stale = 3 THEN 43 ELSE 42
Idle == {0}
Past == 3

VARIABLES t, due, phase, since, slot, sent, present, hidden, permits,
          down, retry, runs, premature, isolated, released, stage
Live == phase = "leased" /\ t < due /\ t < Hard
Known == slot = "created"
TagAt == (IF since > Deadline THEN since ELSE Deadline) + Settle
ReadAt == since + Settle
Visible == IF hidden THEN present \ {Current} ELSE present
Claims(r) == Live /\ Generation(r) = 2 /\ Kind(r) = "server"
             /\ (~Known \/ Id(r) = 42)
Reached == t >= Ceiling - (IF Fault = 1 THEN 1 ELSE 0)

Init ==
    /\ t = 0 /\ due = 120000 /\ phase = "leased" /\ since = 0 /\ slot = "requested"
    /\ sent = FALSE /\ present = {Orphan} /\ hidden = FALSE /\ permits = Resources
    /\ down = FALSE /\ retry = FALSE /\ runs = <<Idle,Idle>>
    /\ premature = FALSE /\ isolated = TRUE /\ released = FALSE /\ stage = 0

Beat ==
    /\ Live /\ t > 0 /\ due' = Hard
    /\ UNCHANGED <<t,phase,since,slot,sent,present,hidden,permits,down,retry,runs,
                   premature,isolated,released,stage>>

Tick ==
    /\ t' \in Times /\ t' > t /\ (t' > Hard => phase # "leased")
    /\ hidden' = (hidden /\ t' < (IF Known /\ phase # "leased"
                                  THEN ReadAt ELSE Deadline + Settle))
    /\ UNCHANGED <<due,phase,since,slot,sent,present,permits,down,retry,runs,
                   premature,isolated,released,stage>>

\* A call may still send after release. No send also covers a failed create
Send ==
    /\ ~sent /\ ~down /\ t < Deadline
    /\ sent' = TRUE /\ present' = present \cup {Current} /\ hidden' \in BOOLEAN
    /\ UNCHANGED <<due,t,phase,since,slot,permits,down,retry,runs,
                   premature,isolated,released,stage>>

\* Losing the reply leaves Requested in storage
Record ==
    /\ Live /\ sent /\ t < Deadline /\ slot' = "created"
    /\ UNCHANGED <<due,t,phase,since,sent,present,hidden,permits,down,retry,runs,
                   premature,isolated,released,stage>>

EndLease ==
    /\ phase = "leased" /\ phase' = "releasing" /\ since' = t
    /\ UNCHANGED <<due,t,slot,sent,present,hidden,permits,down,retry,runs,
                   premature,isolated,released,stage>>

Weather ==
    /\ down' = ~down
    /\ UNCHANGED <<due,t,phase,since,slot,sent,present,hidden,permits,retry,runs,
                   premature,isolated,released,stage>>

\* One alarm pass. A visible tag hit can proceed through delete and confirm
\* in this pass. An error or a premature negative schedules another alarm
Alarm(ok) ==
    LET hit == Current \in Visible
        settled == t >= (IF Known THEN ReadAt ELSE TagAt)
        early == (Fault = 3 /\ ~Known /\ t >= ReadAt) \/ (Fault = 7 /\ Known)
        accept == ok /\ ~down /\ (hit \/ settled \/ early)
    IN /\ phase = "releasing"
       /\ phase' = IF accept THEN "released" ELSE phase
       /\ retry' = ~accept
       /\ released' = accept
       /\ premature' = (accept /\ ~hit /\ ~settled)
       /\ present' = IF accept /\ hit THEN present \ {Current} ELSE present
       /\ permits' \in (IF accept THEN {permits, permits \ {Current}} ELSE {permits})
       /\ UNCHANGED <<due,t,since,slot,sent,hidden,down,runs,isolated>>

\* A failed list makes no progress. Freeze both the listing and ceiling decision
ListRun(i) ==
    /\ ~down /\ runs[i] = Idle
    /\ runs' = [runs EXCEPT ![i] = IF Reached THEN Visible \cup {Past} ELSE Visible]
    /\ UNCHANGED <<due,t,phase,since,slot,sent,present,hidden,permits,down,retry,
                   premature,isolated,released>>

Listed(i) == runs[i] \cap Resources
Exact(i) == {r \in Listed(i) : Claims(r)}
Kept(i) == IF Fault = 2
           THEN {r \in Listed(i) : \E q \in Exact(i) : Id(q) = Id(r)}
           ELSE Exact(i)
Doom(i,answer) ==
    IF Past \in runs[i] THEN Listed(i)
    ELSE IF answer THEN Listed(i) \ Kept(i) ELSE {}

\* Gone is the subset with successful delete AND presence confirmation.
\* Other outcomes leave a survivor even if another run already deleted it
Finish(i,answer,removed,gone) ==
    LET matched == IF Fault = 4
                   THEN {r \in Listed(i) : \E q \in gone : Id(q) = Id(r)}
                   ELSE gone
        survivors == Listed(i) \ matched
        busy == IF phase = "released" THEN {} ELSE {Current}
    IN /\ runs[i] # Idle
       /\ removed \subseteq Doom(i,answer) /\ (down => removed = {})
       /\ gone \subseteq removed
       /\ runs' = [runs EXCEPT ![i] = Idle]
       /\ present' = present \ removed
       /\ permits' = IF answer THEN permits \cap (busy \cup survivors) ELSE permits
       /\ isolated' = (Past \notin runs[i] /\ answer =>
                         Kept(i) = (IF Live THEN Listed(i) \cap {Current} ELSE {}))
       /\ UNCHANGED <<due,t,phase,since,slot,sent,hidden,down,retry,
                      premature,released>>

Reopen ==
    /\ Fault = 5 /\ released /\ phase' = "leased"
    /\ UNCHANGED <<due,t,since,slot,sent,present,hidden,permits,down,retry,runs,
                   premature,isolated,released,stage>>

Race ==
    \/ Tick \/ Beat \/ Send \/ Record \/ EndLease \/ Weather \/ Reopen
    \/ \E ok \in BOOLEAN : Alarm(ok)
    \/ \E i \in {1,2} :
        \/ ListRun(i)
        \/ \E answer \in BOOLEAN, removed \in SUBSET Resources :
              \E gone \in SUBSET removed : Finish(i,answer,removed,gone)

\* At quiescence discard interrupted calls and run two fresh, successful
\* sweeps around a due alarm. The first owner call still fails
Recover ==
    /\ stage = 0 /\ t = EndTime /\ stage' = 1
    /\ down' = FALSE /\ runs' = <<Idle,Idle>>
    /\ UNCHANGED <<due,t,phase,since,slot,sent,present,hidden,permits,retry,
                   premature,isolated,released>>

Next ==
    \/ stage = 0 /\ Race /\ UNCHANGED stage
    \/ Recover
    \/ stage \in {1,4} /\ ListRun(1) /\ stage' = stage + 1
    \/ /\ stage \in {2,5}
       /\ LET done == IF Fault = 6 THEN {} ELSE Listed(1)
          IN Finish(1,stage = 5,done,done)
       /\ stage' = stage + 1
    \/ stage = 3 /\ Alarm(TRUE) /\ stage' = 4
    \/ stage = 3 /\ released /\ stage' = 4
                 /\ UNCHANGED <<due,t,phase,since,slot,sent,present,hidden,permits,
                                down,retry,runs,premature,isolated,released>>
    \/ stage = 6 /\ UNCHANGED <<due,t,phase,since,slot,sent,present,hidden,permits,
                                 down,retry,runs,premature,isolated,released,stage>>

Protected == Live /\ t < Ceiling /\ sent => Current \in present
StaleGenIsolated == isolated
NoPrematureAbsent == ~premature
PermitSound == present \subseteq permits /\ (phase # "released" => Current \in permits)
ReleasedAbsorbing == released => phase = "released"
Cleanup == /\ stage = 3 => present = {}
           /\ stage = 6 => released /\ present = {} /\ permits = {} /\ ~retry
=====================================================================
