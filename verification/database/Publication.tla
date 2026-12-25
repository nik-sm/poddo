--------------------------- MODULE Publication -----------------------------
\* How can a single filesystem operation implement an entire transaction?
\* This model starts with complete immutable files and makes the exclusive link the only step that can commit.
\* FilesToMap and Copies check that every permitted history obeys the reference database rules.
EXTENDS AtomicMap
\* A source denotes one immutable object. Arbitrarily many sources may
\* encode the same request. Owner never changes, even after a crash.
CONSTANTS Sources, Owner
VARIABLES sent, slots
allVars == <<vars, sent, slots>>

Start == Init /\ sent = {} /\ slots = [i \in {} |-> i]

\* The authority may receive an escaped offer any number of times.
\* Loss, an unreadable reply or an inconclusive lookup can stutter.
Send(c) ==
    /\ Owner[c] \in issued
    /\ sent' = sent \cup {c}
    /\ submitted' = submitted \cup {Owner[c]}
    /\ UNCHANGED <<slots, images, winners, issued, bases, answers, dead, view>>

\* Only exclusion at the requested position is tested. winners and
\* images are history variables recording the decode and whole-map fold.
Install(c) ==
    LET r == Owner[c]
        t == bases[r].revision + 1
    IN  /\ c \in sent /\ t \notin DOMAIN slots
        /\ slots' = [i \in DOMAIN slots \cup {t} |-> IF i = t THEN c ELSE slots[i]]
        /\ winners' = Append(winners, Handle(r))
        /\ images' = Append(images, Apply(images[Current+1], Batches[r]))
        /\ UNCHANGED <<sent, issued, bases, answers, dead, submitted, view>>

\* A positive lookup returns the sealed object at the fixed target.
\* Repeat reads of a previously resolved proposal are allowed.
Read(r) ==
    LET t == bases[r].revision + 1
    IN  /\ r \in issued /\ t \in DOMAIN slots
        /\ answers' = [answers EXCEPT ![r] =
                IF Handle(Owner[slots[t]]) = Handle(r) THEN Won ELSE Lost]
        /\ UNCHANGED <<sent, slots, images, winners, issued, bases, dead, submitted, view>>

Step ==
    \/ (\E c \in Sources : Send(c) \/ Install(c))
    \/ (\E r \in Requests : Read(r))
    \/ (Observe \/ \E r \in Requests : Prepare(r) \/ Crash(r)) /\ UNCHANGED <<sent, slots>>
PublicationSpec == Start /\ [][Step]_allVars

Good == DOMAIN Batches = Requests /\ Bug = "none" /\ Owner \in [Sources -> Requests]

Metadata ==
    /\ Len(images) \in Nat /\ Current \in Nat
    /\ DOMAIN images = 1..(Current+1) /\ DOMAIN winners = 1..Current
    /\ DOMAIN bases = Requests /\ answers \in [Requests -> {Unknown, Won, Lost}]
    /\ submitted \subseteq issued /\ issued \subseteq Requests
    /\ \A r \in issued :
        /\ bases[r].revision \in 0..Current
        /\ bases[r] = Version(bases[r].revision)
    /\ sent \subseteq Sources
    /\ \A c \in sent : Owner[c] \in submitted

Rows ==
    /\ DOMAIN slots = 1..Current
    /\ \A i \in 1..Current :
        /\ slots[i] \in sent
        /\ winners[i] = Handle(Owner[slots[i]])
        /\ winners[i].base = Version(i-1)

Inv == Metadata /\ Rows /\ Complete /\ Accurate

\* No later step can rewrite an issued handle, a definitive answer
\* or any portion of an established prefix.
Permanent ==
    /\ Current' >= Current
    /\ issued \subseteq issued' /\ sent \subseteq sent'
    /\ \A r \in issued : Handle(r)' = Handle(r)
    /\ \A r \in Requests : answers[r] # Unknown => answers'[r] = answers[r]
    /\ \A i \in 1..Current : slots'[i] = slots[i] /\ winners'[i] = winners[i]
    /\ \A i \in 0..Current : images'[i+1] = images[i+1]
StableHistory == [][Permanent]_allVars
============================================================================
