--------------------------- MODULE Selection ---------------------------
\* One logical payload and two fresh candidates for the same relative
\* filename. The manifest names one of the candidates and is itself a
\* sealed object. A provisional stream is never a candidate.
EXTENDS Naturals
CONSTANT Fault
VARIABLES bytes, wire, verified, abandoned, manifest, sealed, selected, cleaned
vars == <<bytes,wire,verified,abandoned,manifest,sealed,selected,cleaned>>
Copies == {1,2}
Live == 3
Init ==
    /\ bytes = [c \in 1..3 |-> 0] /\ wire = Copies \cup {Live}
    /\ verified = {} /\ abandoned = {} /\ manifest = 0
    /\ sealed = FALSE /\ selected = 0 /\ cleaned = FALSE
\* A write sent at the start may arrive after a timeout or publication.
\* Under an alias fault, an outstanding write for another candidate or
\* the provisional log can affect the same selected object.
Apply(c) ==
    /\ c \in wire /\ wire' = wire \ {c}
    /\ LET alias == (Fault = "reuse" /\ c \in abandoned) \/ (Fault = "stream" /\ c = Live)
           target == IF selected # 0 /\ alias THEN selected ELSE c
       IN bytes' = [bytes EXCEPT ![target] = c]
    /\ UNCHANGED <<verified,abandoned,manifest,sealed,selected,cleaned>>
Verify(c) ==
    /\ c \notin abandoned /\ bytes[c] = c
    /\ verified' = verified \cup {c}
    /\ UNCHANGED <<bytes,wire,abandoned,manifest,sealed,selected,cleaned>>
Abandon(c) ==
    /\ c \notin verified /\ abandoned' = abandoned \cup {c}
    /\ UNCHANGED <<bytes,wire,verified,manifest,sealed,selected,cleaned>>
Choose(c) ==
    /\ manifest = 0 /\ (c \in verified \/ Fault = "unchecked")
    /\ manifest' = c
    /\ UNCHANGED <<bytes,wire,verified,abandoned,sealed,selected,cleaned>>
Seal ==
    /\ manifest # 0 /\ sealed' = TRUE
    /\ UNCHANGED <<bytes,wire,verified,abandoned,manifest,selected,cleaned>>
Install ==
    /\ selected = 0 /\ (sealed \/ Fault = "open")
    /\ selected' = manifest
    /\ UNCHANGED <<bytes,wire,verified,abandoned,manifest,sealed,cleaned>>
Cleanup ==
    /\ selected # 0 /\ ~cleaned
    /\ cleaned' = TRUE /\ bytes' = [bytes EXCEPT ![selected] = 0]
    /\ UNCHANGED <<wire,verified,abandoned,manifest,sealed,selected>>
Next ==
    \/ (\E c \in wire : Apply(c))
    \/ (\E c \in Copies : Verify(c) \/ Abandon(c) \/ Choose(c))
    \/ Seal \/ Install \/ Cleanup
Spec == Init /\ [][Next]_vars
Intact ==
    selected # 0 => sealed /\ selected = manifest /\ selected \in verified
        /\ bytes[selected] = (IF cleaned THEN 0 ELSE selected)
NoDelayedWrite ==
    [][selected # 0 /\ 1 \in abandoned /\ 1 \in wire => 1 \in wire']_vars
NoAfterCleanup == [][cleaned /\ Live \in wire => Live \in wire']_vars
==========================================================================
