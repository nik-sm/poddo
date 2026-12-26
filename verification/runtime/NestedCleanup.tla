--------------------------- MODULE NestedCleanup ---------------------------
CONSTANT Policy
Kinds == {"container", "build", "volume"}
VARIABLES phase, old, objects, pending, identity
vars == <<phase, old, objects, pending, identity>>

\* A single slot holder. The next job can enter when phase = "free".
\* Store changes may happen before a check, never during local operations.
Init ==
    /\ phase = "preflight" /\ identity = "original"
    /\ old \in BOOLEAN /\ objects = IF old THEN {"prior"} ELSE {}
    /\ pending = FALSE

Start ==
    /\ phase = "preflight"
    /\ objects = {} \/ Policy = "skipPreflight"
    /\ phase' = "running" /\ pending' = TRUE
    /\ UNCHANGED <<old, objects, identity>>

\* An in-flight local launch can leave any subset, even after cancellation.
Settle ==
    /\ pending /\ pending' = FALSE
    /\ \E created \in SUBSET Kinds : objects' = objects \cup created
    /\ UNCHANGED <<phase, old, identity>>

Advance(before, after) ==
    /\ phase = before /\ phase' = after
    /\ UNCHANGED <<old, objects, pending, identity>>

\* A changed store may contain someone else's data or appear empty.
Replace ==
    /\ phase = "stopping" /\ ~pending /\ identity = "original"
    /\ identity' = "changed" /\ objects' = {"foreign"}
    /\ UNCHANGED <<phase, old, pending>>

Allowed == identity = "original" \/ Policy = "trustPath"
Inspect ==
    /\ ~pending \/ Policy = "early"
    /\ Allowed /\ Advance("stopping", "removing")

\* Even a successful command can leave a volume. Only the final
\* inventory can distinguish that case from successful cleanup.
Remove ==
    /\ phase = "removing" /\ phase' = "checking"
    /\ objects' \in SUBSET objects
    /\ UNCHANGED <<old, pending, identity>>

Verify ==
    /\ objects = {} \/ Policy = "trustCommand"
    /\ Advance("checking", "collecting")

Block ==
    /\ \/ phase = "preflight" /\ objects # {}
       \/ phase = "stopping" /\ ~Allowed
       \/ phase = "checking" /\ objects # {}
    /\ phase' = "blocked"
    /\ UNCHANGED <<old, objects, pending, identity>>

Progress ==
    \/ Start \/ Settle \/ Advance("running", "stopping")
    \/ Inspect \/ Remove \/ Verify \/ Block
    \/ Advance("collecting", "published") \/ Advance("published", "free")

Spec == Init /\ [][Progress \/ Replace]_vars
FairSpec == Spec /\ WF_vars(Progress)

PreservePrior == old => "prior" \in objects
PreserveForeign == identity = "changed" => "foreign" \in objects
SafeCollection == phase \in {"collecting", "published", "free"} =>
    ~pending /\ objects = {} /\ identity = "original"
Resolved == <> (phase \in {"blocked", "free"})
NoReuse == phase # "free"
NoRacingLaunch == ~(pending /\ phase = "stopping")
===========================================================================
