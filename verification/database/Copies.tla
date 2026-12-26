----------------------------- MODULE Copies -------------------------------
\* What happens when a retry writes the same attempt into a different file?
\* TLC checks that both copies have the same outcome, even if the original arrives after its writer dies.
\* Another attempt with identical changes must still compete separately.
EXTENDS Sequences, TLC
CONSTANT Bug
\* One database and one base. Sources 1 and 3 carry identical sealed
\* bytes. Source 2 carries the same changes under a different identity.
Ids == {1,2}
Sources == {1,2,3}
Id(c) == IF c = 3 THEN 1 ELSE c
Empty == [k \in {} |-> 0]
BatchValue == (0 :> 1) @@ (1 :> 0)
Base == [db |-> 7, revision |-> 0]

VARIABLES issued, sent, delivered, slot, dead, failed, answers
vars == <<issued, sent, delivered, slot, dead, failed, answers>>
Submitted == {Id(c) : c \in sent}
Winner == [base |-> Base, id |-> Id(slot), changes |-> BatchValue]
Winners == IF slot = 0 THEN <<>> ELSE <<Winner>>
Images == IF slot = 0 THEN <<Empty>> ELSE <<Empty, BatchValue>>
M == INSTANCE Publication WITH Owner <- [c \in Sources |-> Id(c)],
    slots <- IF slot = 0 THEN <<>> ELSE <<slot>>,
    Requests <- Ids, Database <- 7, Initial <- Empty,
    Batches <- [r \in Ids |-> BatchValue], Bug <- "none",
    bases <- [r \in Ids |-> Base], submitted <- Submitted,
    winners <- Winners, images <- Images, view <- [version |-> Base, data |-> Empty]

Init ==
    /\ issued = {} /\ sent = {} /\ delivered = {} /\ slot = 0
    /\ dead = {} /\ failed = FALSE /\ answers = <<0,0>>
Prepare(r) ==
    /\ r \notin issued /\ issued' = issued \cup {r}
    /\ UNCHANGED <<sent, delivered, slot, dead, failed, answers>>
Send(c) ==
    /\ c \notin sent /\ Id(c) \in issued
    /\ (c = 3 => 1 \in sent)
    /\ sent' = sent \cup {c}
    /\ UNCHANGED <<issued, delivered, slot, dead, failed, answers>>
Deliver(c) ==
    /\ c \in sent \ delivered
    /\ delivered' = delivered \cup {c}
    /\ slot' = IF slot = 0 THEN c ELSE slot
    /\ UNCHANGED <<issued, sent, dead, failed, answers>>
\* The first link took effect, but both its reply and the immediate
\* read-back failed. Neither error supplies a decision.
Fail ==
    /\ slot = 1 /\ ~failed /\ dead = {} /\ answers[1] = 0
    /\ failed' = TRUE
    /\ answers' = IF Bug = "abort" THEN [answers EXCEPT ![1] = 2] ELSE answers
    /\ UNCHANGED <<issued, sent, delivered, slot, dead>>
Crash ==
    /\ 1 \in sent /\ dead = {} /\ dead' = {1}
    /\ UNCHANGED <<issued, sent, delivered, slot, failed, answers>>
\* Any surviving reader can resolve a saved proposal. Repeat a read
\* even after a decision to catch contradictory later reports.
Read(c) ==
    /\ c \in sent /\ slot # 0
    /\ LET same == IF Bug = "inode" THEN c = slot ELSE Id(c) = Id(slot)
       IN answers' = [answers EXCEPT ![Id(c)] = IF same THEN 1 ELSE 2]
    /\ UNCHANGED <<issued, sent, delivered, slot, dead, failed>>
Step == Fail \/ Crash \/ (\E r \in Ids : Prepare(r))
        \/ (\E c \in Sources : Send(c) \/ Deliver(c) \/ Read(c))
Spec == Init /\ [][Step]_vars
Mapped == M!Spec
Publishes == M!PublicationSpec
PublicationInv == M!Good /\ M!Inv
PermanentHistory == M!StableHistory
PublicationStep == [][M!Step]_M!allVars
Accurate == M!Accurate

\* Order only the witness searches. The original sends and dies before
\* either other copy is offered. Require all three server deliveries
\* before learning either answer. The original may still arrive last.
HistoryStep ==
    /\ Step
    /\ (sent' \subseteq {1} \/ dead = {1})
    /\ (answers' # answers => delivered = Sources)
History == Init /\ [][HistoryStep]_vars
NoFailedWin == ~(failed /\ answers = <<1,2>>)
NoRetryWin == ~(slot = 3 /\ answers = <<1,2>>)
NoLateLoss == ~(slot = 2 /\ answers = <<2,1>>)
============================================================================
