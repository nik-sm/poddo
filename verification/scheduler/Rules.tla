------------------------------- MODULE Rules -------------------------------
\* What may change in a single scheduling decision?
\* These guards and effects define the reference behavior for the finite
\* models. They make no assumption about files, reads or timing.
EXTENDS Naturals, FiniteSets
CONSTANTS Mode, Fault
Placement == Mode = "place"
Workers == IF Placement \/ Mode = "full" THEN {1,2,3} ELSE {1,3}
Jobs == CASE Placement -> 1..7 [] Mode = "multi" -> 1..3 [] Mode = "trace" -> 1..4 [] OTHER -> {1}
Name(w) == IF w = 2 THEN 2 ELSE 1
\* 1 and 3 compete for oak. Elm lacks data, tag and nested capability.
Devices(w) == IF w = 2 THEN {7} ELSE {2,5}
NeedsGPU == IF Mode = "trace" THEN Jobs ELSE IF Placement THEN {1,2,3} ELSE {}
Nested == IF Placement THEN {1,4} ELSE {}
Exclusive == IF Placement THEN {5} ELSE {}
Pinned(j,w) == ~Placement \/ j # 2 \/ Name(w) = 1
Tagged(j,w) == ~Placement \/ j # 3 \/ w # 2
Data(j,w) == ~Placement \/ j # 6 \/ w # 2
Capable(j,w) == j \notin Nested \/ w # 2
\* Each job uses one of each resource, plus these extra units.
Cost(H,r) == Cardinality(H) + Cardinality(H \cap
    CASE r = 1 -> {6} [] r = 2 -> {7} [] OTHER -> {4})
Fits(H,r) == Cost(H,r) <= 3
Free(d,w) == w \in d.owners \ d.stop
Open(d,j) == d.result[j] = 0
Held(d,w) == {j \in Jobs : Open(d,j) /\ d.claim[j] = w}
Choices(d,j,w) ==
    IF j \notin NeedsGPU THEN {} ELSE
        LET avail == IF Fault = "gpu" THEN Devices(w) ELSE Devices(w) \ UNION {d.gpu[t] : t \in Held(d,w)}
        IN IF avail = {} THEN {} ELSE {CHOOSE x \in avail : \A y \in avail : x <= y}

Admit(d,j,w) ==
    LET h == Held(d,w) IN
    /\ Pinned(j,w) \/ Fault = "pin"
    /\ Tagged(j,w) \/ Fault = "tag"
    /\ Data(j,w) \/ Fault = "data"
    /\ Capable(j,w) \/ Fault = "capability"
    /\ j \notin Nested \/ h \cap Nested = {} \/ Fault = "nested"
    /\ h \cap Exclusive = {} \/ Fault = "share"
    /\ j \notin Exclusive \/ h = {} \/ Fault = "alone"
    /\ \A r \in 1..3 : Fits(h \cup {j},r) \/ Fault = CASE r = 1 -> "cpu" [] r = 2 -> "ram" [] OTHER -> "disk"
    /\ j \notin NeedsGPU \/ Choices(d,j,w) # {}

\* Input n selects a predecessor, submission, continuation or evidence.
\* Claims here have one possible nonce per worker and task.
Proof(w) == [bound |-> w, exit |-> TRUE, drained |-> TRUE, settled |-> TRUE]
Op(k,w,j,n) == [kind |-> k, worker |-> w, job |-> j, value |-> IF k = "Retire" THEN 0 ELSE n, proof |-> IF k = "Retire" THEN n ELSE Proof(w)]
Legal(d,c) ==
    LET w == c.worker
        j == c.job
        n == c.value
        owns == d.claim[j] = w /\ w \in d.owners
    IN CASE
    c.kind = "Register" ->
        /\ w \notin d.retired \/ Fault = "resurrect"
        /\ w \notin d.owners
        /\ (\A v \in d.owners : Name(v) # Name(w)) \/ Fault = "duplicate"
        /\ n = d.last[Name(w)] \/ Fault = "epoch"
    [] c.kind = "Submit" -> d.sub[j] = 0 \/ Fault = "reuse"
    [] c.kind = "Stop" -> Free(d,w)
    [] c.kind = "Cancel" -> (d.sub[j] = n \/ (Fault = "cancelToken" /\ d.sub[j] # 0)) /\ Open(d,j) /\ j \notin d.cancel
    [] c.kind = "Claim" ->
        /\ (d.sub[j] = n \/ (Fault = "claimToken" /\ d.sub[j] # 0)) /\ Open(d,j)
        /\ d.claim[j] = 0 \/ Fault = "reclaim"
        /\ Free(d,w) \/ (Fault = "stopClaim" /\ w \in d.owners)
        /\ Admit(d,j,w)
    [] c.kind = "Authorize" ->
        /\ (owns \/ (Fault = "foreignPermit" /\ d.claim[j] # 0)) /\ Open(d,j)
        /\ Free(d,w) \/ Fault = "stopPermit"
        /\ j \notin d.cancel \/ Fault = "cancel"
        /\ d.permit[j] = 0 \/ Fault = "repeat"
    [] c.kind = "Publish" ->
        /\ owns \/ Fault = "foreign"
        /\ Open(d,j) \/ Fault = "rewrite"
        /\ n = 2 \/ d.permit[j] = 1 \/ Fault = "start" \/ (n = 6 /\ Fault = "startedFailure")
        /\ n \in {1,2,6} \/ Fault = "cleanup"
    [] c.kind = "Retire" ->
        /\ w \in d.owners
        /\ c.proof.bound = w \/ Fault = "namesake"
        /\ c.proof.exit \/ Fault = "silence"
        /\ c.proof.drained \/ Fault = "child"
        /\ c.proof.settled \/ Fault = "pending"

\* Terminal values 1 success, 2 failed before launch, 3 canceled, 4 crashed.
\* 5 lacks cleanup evidence. 6 represents any non-success after a start.
Effect(d,c) ==
    LET w == c.worker
        j == c.job
        n == c.value
    IN CASE
    c.kind = "Register" -> [d EXCEPT !.owners = @ \cup {w}, !.last[Name(w)] = w]
    [] c.kind = "Submit" -> [d EXCEPT !.sub[j] = n]
    [] c.kind = "Stop" -> [d EXCEPT !.stop = @ \cup {w}]
    [] c.kind = "Cancel" -> [d EXCEPT !.cancel = @ \cup {j},
                                     !.result[j] = IF d.claim[j] = 0 THEN 3 ELSE @]
    [] c.kind = "Claim" -> [d EXCEPT !.claim[j] = w, !.wins[j] = @+1,
        !.gpu[j] = Choices(d,j,w)]
    [] c.kind = "Authorize" -> [d EXCEPT !.permit[j] = @+1]
    [] c.kind = "Publish" -> [d EXCEPT !.result[j] = n]
    [] c.kind = "Retire" -> [d EXCEPT !.owners = @ \ {w}, !.retired = @ \cup {w},
        !.result = [t \in Jobs |-> IF t \in Held(d,w) /\ (Fault # "partial" \/ t = 1)
                                    THEN 4 ELSE d.result[t]]]

Proofs ==
    [bound : Workers, exit : BOOLEAN, drained : BOOLEAN, settled : BOOLEAN]
Commands ==
    UNION {
      {Op("Register",w,1,n) : w \in Workers, n \in {0,1,3}},
      {Op("Submit",1,j,n) : j \in Jobs, n \in {1,2}},
      {Op("Stop",w,1,1) : w \in Workers},
      {Op("Cancel",1,j,n) : j \in Jobs, n \in {1,2}},
      {Op("Claim",w,j,n) : w \in Workers, j \in Jobs, n \in {1,2}},
      {Op("Authorize",w,j,1) : w \in Workers, j \in Jobs},
      {Op("Publish",w,j,n) : w \in Workers, j \in Jobs, n \in {1,2,5,6}},
      {Op("Retire",w,1,p) : w \in Workers, p \in Proofs}}
Zeros == [j \in Jobs |-> 0]
Seed ==
    LET empty == Mode \in {"full","trace"}
        owners == IF empty THEN {} ELSE IF Placement THEN {1,2} ELSE {1}
        held == Mode \in {"authorize","failed","publish","multi"}
    IN [owners |-> owners, retired |-> {}, stop |-> {}, cancel |-> {},
        last |-> [w \in {1,2} |-> IF w \in owners THEN w ELSE 0],
        sub |-> [j \in Jobs |-> IF empty THEN 0 ELSE 1],
        claim |-> [j \in Jobs |-> IF held THEN 1 ELSE 0],
        wins |-> [j \in Jobs |-> IF held THEN 1 ELSE 0],
        gpu |-> [j \in Jobs |-> {}],
        permit |-> [j \in Jobs |-> IF Mode = "publish" THEN 1 ELSE 0],
        result |-> Zeros]
============================================================================
