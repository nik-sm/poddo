------------------------------ MODULE Binding ------------------------------
\* Can a failed creation or a reused path send a caller to the wrong database?
\* TLC checks two competing creators, an unfinished directory and a caller returning with a saved database ID.
EXTENDS Naturals
CONSTANT Bug
\* Zero is absent. 3 is incompatible. Creator i proposes identity i.
\* A stalled initializer can leave its directory forever. Saved ID r
\* must match on reopen. A new caller can bind to either valid identity.
VARIABLES owner, marker, opened, resumed
vars == <<owner, marker, opened, resumed>>
Ids == {1,2}
Init ==
    /\ owner \in {0,3} /\ marker = owner /\ opened = 0 /\ resumed = {}
Reserve(i) ==
    /\ owner = 0 /\ owner' = i /\ UNCHANGED <<marker, opened, resumed>>
Publish(i) ==
    /\ owner = i /\ marker = 0 /\ marker' = i
    /\ UNCHANGED <<owner, opened, resumed>>
Open ==
    /\ marker \in Ids \/ Bug = "trustDirectory"
    /\ opened' = IF marker = 0 THEN owner ELSE marker
    /\ UNCHANGED <<owner, marker, resumed>>
Resume(i) ==
    /\ marker \in Ids /\ (i = marker \/ Bug = "foreign")
    /\ resumed' = resumed \cup {i}
    /\ UNCHANGED <<owner, marker, opened>>
Next == Open \/ \E i \in Ids : Reserve(i) \/ Publish(i) \/ Resume(i)
Spec == Init /\ [][Next]_vars
Bound ==
    /\ marker = 0 \/ marker = owner
    /\ opened = 0 \/ (opened \in Ids /\ opened = marker)
    /\ resumed \subseteq {marker}
============================================================================
