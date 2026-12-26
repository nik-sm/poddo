---------------------------- MODULE Recovery ------------------------------
\* Can a helper submit a recovery file while the original writer is still
\* saving it? Readable bytes can precede sync, close and verification.
\* Only an exclusive link after all three makes the named copy usable.
EXTENDS Sequences
CONSTANT Fault
Ids == {1,2}
VARIABLES images, winners, issued, bases, answers, dead, submitted, view,
          phase, saved, retried
M == INSTANCE AtomicMap WITH Requests <- Ids, Database <- 7,
    Initial <- [k \in {0} |-> 0], Batches <- [r \in Ids |-> [k \in {0} |-> 1]],
    Bug <- "none"
mapVars == <<images, winners, issued, bases, answers, dead, submitted, view>>
files == <<phase, saved, retried>>
vars == <<mapVars, files>>
Init == M!Init /\ phase = [r \in Ids |-> "new"] /\ saved = 0 /\ retried = FALSE

\* Each writer has a different private file. An interrupted or failed
\* verification cannot issue a link. A sent link may outlive its issuer.
Write(r) ==
    /\ r \in issued \ dead
    /\ \E next \in CASE phase[r] = "new" -> {"partial"}
                     [] phase[r] = "partial" -> {"dirty"}
                     [] phase[r] = "dirty" -> {"failed","verified"}
                     [] phase[r] = "verified" -> {"sent"}
                     [] OTHER -> {} :
           phase' = [phase EXCEPT ![r] = next]
    /\ UNCHANGED <<mapVars,saved,retried>>
Link(r) ==
    /\ phase[r] = "sent" \/ (Fault = "readable" /\ phase[r] = "dirty")
    /\ saved = 0 \/ Fault = "overwrite"
    /\ saved' = r /\ UNCHANGED <<mapVars,phase,retried>>
Submit(r) ==
    /\ r \notin dead
    /\ saved = r \/ (Fault = "early" /\ phase[r] = "verified")
    /\ M!Submit(r) /\ UNCHANGED files
\* A helper can read a genuine final name before the original save returns.
\* A stale miss or error stutters, as does an exact retransmission at the map.
Retry(r) ==
    /\ saved = r /\ retried' = TRUE
    /\ M!Submit(r) \/ (r \in submitted /\ UNCHANGED mapVars)
    /\ UNCHANGED <<phase,saved>>
Step == \E r \in Ids :
    \/ Write(r) \/ Link(r) \/ Submit(r) \/ Retry(r)
    \/ /\ M!Prepare(r) \/ M!Crash(r) \/ M!Commit(r) \/ (saved = r /\ M!Learn(r))
       /\ UNCHANGED files
Spec == Init /\ [][Step]_vars
Mapped == M!Spec
Sealed == saved # 0 => phase[saved] = "sent"
Recoverable == \A r \in submitted : saved = r /\ phase[r] = "sent"
\* Require the helper to make the first submission after death.
Takeover == Init /\ [][Step /\ (submitted' # submitted => retried' /\ saved \in dead)]_vars
NoRecovery == ~(retried /\ \E r \in dead : answers[r] = M!Won)
LiveHelper == Init /\ [][Step /\ (submitted' # submitted => retried' /\ saved \notin dead)]_vars
NoLiveHelper == ~(retried /\ saved \notin dead /\ M!Current = 1)
LateLink == Init /\ [][Step /\ (saved' # saved => saved' \in dead)]_vars
============================================================================
