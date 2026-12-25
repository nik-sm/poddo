----------------------------- MODULE Links -----------------------------
EXTENDS Naturals, Sequences, FiniteSets
CONSTANTS Requests, Fault
ASSUME 0 \notin Requests
\* Private pathname r and its sole writable descriptor both refer to
\* object r. Final slot i refers to object slot[i]. Zero is unbound.
VARIABLES slot, bytes, private, phase, wire, issued, base, reply, dead
vars == <<slot, bytes, private, phase, wire, issued, base, reply, dead>>
Slots == 1..Cardinality(Requests)
Used == {i \in Slots : slot[i] # 0}
Contents == [i \in 1..Cardinality(Used) |-> bytes[slot[i]]]
DB == INSTANCE Journal WITH history <- Contents
Target(r) == Len(base[r]) + 1
Live(r) == r \notin dead

Init ==
    /\ slot = [i \in Slots |-> 0] /\ bytes = [r \in Requests |-> 0]
    /\ private = {} /\ phase = [r \in Requests |-> "new"] /\ wire = {}
    /\ issued = {} /\ dead = {}
    /\ base = [r \in Requests |-> <<>>] /\ reply = [r \in Requests |-> 0]

Move(r, p) == phase' = [phase EXCEPT ![r] = p]
\* A scan can stop at any missing entry. No listing or cached tail is trusted.
Scan(r) ==
    /\ Live(r) /\ r \notin issued
    /\ issued' = issued \cup {r}
    /\ \E k \in 0..Cardinality(Used) :
         base' = [base EXCEPT ![r] = [i \in 1..k |-> bytes[slot[i]]]]
    /\ UNCHANGED <<slot, bytes, private, phase, wire, reply, dead>>

Create(r) ==
    /\ Live(r) /\ r \in issued /\ phase[r] = "new"
    /\ private' = private \cup {r} /\ Move(r, "open")
    /\ UNCHANGED <<slot, bytes, wire, issued, base, reply, dead>>

\* Any partial prefix has value zero. A pending last write is by object
\* reference and may still change the object after unlink or death.
Write(r) ==
    /\ Live(r) /\ phase[r] = "open" /\ Move(r, "writing")
    /\ UNCHANGED <<slot, bytes, private, wire, issued, base, reply, dead>>

ApplyWrite(r) ==
    /\ phase[r] = "writing" /\ bytes[r] = 0
    /\ bytes' = [bytes EXCEPT ![r] = r]
    /\ UNCHANGED <<slot, private, phase, wire, issued, base, reply, dead>>

\* All bytes confirmed, sync and close succeeded. Otherwise never publish
\* this inode. Death or permanent abandonment needs no further client step.
Seal(r) ==
    /\ Live(r) /\ phase[r] = "writing" /\ bytes[r] = r /\ Move(r, "sealed")
    /\ UNCHANGED <<slot, bytes, private, wire, issued, base, reply, dead>>

Send(r) ==
    /\ Live(r) /\ reply[r] = 0 /\ r \notin wire
    /\ phase[r] = "sealed" \/ (Fault = "early" /\ phase[r] = "writing")
    /\ wire' = wire \cup {r}
    /\ UNCHANGED <<slot, bytes, private, phase, issued, base, reply, dead>>

\* Server namespace effect of link(private/r, slots/target). No reply
\* required. Duplicate packets to this same name can only lose afterwards.
Link(r) ==
    /\ r \in wire /\ r \in private
    /\ Target(r) \notin Used \/ Fault = "replace"
    /\ slot' = [slot EXCEPT ![Target(r)] = r]
    /\ wire' = wire \ {r}
    /\ UNCHANGED <<bytes, private, phase, issued, base, reply, dead>>

Drop(r) ==
    /\ r \in wire /\ wire' = wire \ {r}
    /\ UNCHANGED <<slot, bytes, private, phase, issued, base, reply, dead>>

\* A positive read is sufficient even if our RPC is still pending.
Read(r) ==
    /\ Live(r) /\ r \in issued /\ reply[r] = 0
    /\ Target(r) \in Used \/ Fault = "guess"
    /\ reply' = [reply EXCEPT ![r] =
         IF Target(r) \in Used THEN bytes[slot[Target(r)]] ELSE r]
    /\ UNCHANGED <<slot, bytes, private, phase, wire, issued, base, dead>>

Crash(r) ==
    /\ Live(r) /\ dead' = dead \cup {r}
    /\ UNCHANGED <<slot, bytes, private, phase, wire, issued, base, reply>>

Unlink(r) ==
    /\ r \in private /\ (~Live(r) \/ reply[r] # 0)
    /\ private' = private \ {r}
    /\ UNCHANGED <<slot, bytes, phase, wire, issued, base, reply, dead>>

\* Mutation control. An alias with a writable descriptor is enough to
\* change published bytes even when no directory entry can be replaced.
Mutate(r) ==
    /\ Fault = "alias" /\ Target(r) \in Used /\ slot[Target(r)] = r
    /\ bytes' = [bytes EXCEPT ![r] = 0]
    /\ UNCHANGED <<slot, private, phase, wire, issued, base, reply, dead>>

Next == \E r \in Requests :
    Scan(r) \/ Create(r) \/ Write(r) \/ ApplyWrite(r) \/ Seal(r) \/ Send(r)
    \/ Link(r) \/ Drop(r) \/ Read(r) \/ Crash(r) \/ Unlink(r) \/ Mutate(r)
Spec == Init /\ [][Next]_vars
Refines == DB!Spec
RefinesStep == [][DB!Next]_DB!vars
Intact == Used = 1..Cardinality(Used) /\ DB!Sound
NoLateWin == [][\A r \in dead : r \in wire /\ slot[Target(r)] = 0 => slot'[Target(r)] # r]_vars
NoRetryWin == ~\E r \in Requests : reply[r] = r /\ r \in wire
NoConflict == ~\E r \in Requests : reply[r] # 0 /\ reply[r] # r

\* Repeated sends can keep losing packets under weak fairness alone.
ClientFair(r) ==
    /\ WF_vars(Create(r)) /\ WF_vars(Write(r)) /\ WF_vars(Live(r) /\ ApplyWrite(r))
    /\ WF_vars(Seal(r)) /\ WF_vars(Send(r)) /\ WF_vars(Read(r))
WeakSpec == Spec /\ \A r \in Requests : ClientFair(r) /\ WF_vars(Link(r))
FairSpec == WeakSpec /\ \A r \in Requests : SF_vars(Link(r))
FairRefines == DB!FairSpec
Resolution == DB!Resolution
========================================================================
