----------------------------- MODULE Progress ------------------------------
\* Which conditions let a caller eventually learn whether a transaction committed?
\* This module distinguishes filling a free position from reading the winner of an occupied position.
\* These assumptions are separate so we can see what a replacement process needs to do.
EXTENDS Publication
\* A lower layer provides observations of still-linkable server
\* requests and positive visibility at a resolver. Publication forgets
\* individual packet drops and negative lookups.
VARIABLES pending, visible

Occupied(r) == r \in issued /\ bases[r].revision + 1 \in DOMAIN slots
Known(r) == answers[r] # Unknown
Waiting(r) == r \in submitted /\ ~(r \in dead) /\ ~Occupied(r)
Ready(r) == r \in pending /\ r \in submitted /\ ~Occupied(r)
Accept(r) == Ready(r) /\ \E c \in Sources : Owner[c] = r /\ Install(c)

\* Keep offering until death or occupancy. Service must cover recurring
\* opportunities, even if every interval of readiness is finite.
Retry(r) == []<>(~Waiting(r) \/ r \in pending)
Service(r) == []<>Ready(r) => []<><<Accept(r)>>_allVars
\* An independent reader can keep trying even for a dead issuer.
Visibility(r) == <>[]Occupied(r) => <>[](r \in visible)
FairReader(r) ==
    <>[](Occupied(r) /\ r \in visible /\ ~Known(r)) => []<><<Read(r)>>_allVars

Recovery(r) == Occupied(r) ~> Known(r)
\* After submission, the only alternative to learning the answer is
\* that the position stays empty and linkable offers eventually stop.
\* This also covers another process resubmitting the saved attempt.
DecisionOrIdle(r) ==
    (r \in submitted) ~> (Known(r) \/ [](~Occupied(r) /\ ~(r \in pending)))

Decision(r) == (r \in submitted) ~> (r \in dead \/ Known(r))
============================================================================
