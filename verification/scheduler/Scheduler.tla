----------------------------- MODULE Scheduler -----------------------------
\* Check that interleaving legal decisions preserves ownership, resources
\* and outcomes. Deliberately broken guards must expose the corresponding
\* failure, so a passing search alone cannot hide an untested race.
EXTENDS Rules
VARIABLE d
Init == d = Seed
Decide(c) == Legal(d,c) /\ d' = Effect(d,c)
Next == \E c \in Commands : Decide(c)
Spec == Init /\ [][Next]_d

\* Separate checking history for evidence/actor and request predicates
\* that cannot be read back from a projected state alone.
VARIABLE bad
Justified(c) ==
    LET w == c.worker
        n == c.value
    IN CASE c.kind = "Register" -> n = d.last[Name(w)]
         [] c.kind \in {"Claim","Cancel"} -> n = d.sub[c.job]
         [] c.kind = "Authorize" -> w = d.claim[c.job] /\ w \in d.owners
         [] c.kind = "Retire" -> c.proof = Proof(w)
         [] c.kind = "Publish" -> n \in {1,2,6} /\ w = d.claim[c.job] /\ w \in d.owners
         [] OTHER -> TRUE
Explore == CASE Placement -> {c \in Commands : c.kind = "Claim"}
             [] Mode = "multi" -> {c \in Commands : c.kind \in {"Publish","Retire","Authorize"}}
             [] OTHER -> Commands
Step == \E c \in Explore : Decide(c) /\ bad' = (bad \/ ~Justified(c))
vars == <<d,bad>>
Check == Init /\ bad = FALSE /\ [][Step]_vars
Evidence == ~bad
Ownership ==
    /\ d.owners \cap d.retired = {}
    /\ \A w \in d.owners : d.last[Name(w)] = w
Unique == \A j \in Jobs :
    /\ d.wins[j] <= 1 /\ d.permit[j] <= d.wins[j]
    /\ d.result[j] \in {1,6} => d.permit[j] = 1
    /\ d.claim[j] # 0 /\ Open(d,j) => d.claim[j] \in d.owners
    /\ d.result[j] = 4 => d.claim[j] \in d.retired
    /\ j \in d.cancel /\ d.claim[j] = 0 => d.result[j] = 3
Resources == \A w \in Workers :
    LET h == Held(d,w) IN
    /\ \A r \in 1..3 : Cost(h,r) <= 3
    /\ Cardinality(h \cap Nested) <= 1
    /\ h \cap Exclusive # {} => Cardinality(h) = 1
    /\ \A j \in h :
        /\ Pinned(j,w) /\ Tagged(j,w) /\ Data(j,w) /\ Capable(j,w)
        /\ d.gpu[j] \subseteq Devices(w)
        /\ Cardinality(d.gpu[j]) = (IF j \in NeedsGPU THEN 1 ELSE 0)
        /\ \A k \in h \ {j} : d.gpu[j] \cap d.gpu[k] = {}
Order == [][
    /\ d.retired \subseteq d'.retired
    /\ d.stop \subseteq d'.stop
    /\ \A j \in Jobs :
        /\ d.sub[j] # 0 => d'.sub[j] = d.sub[j]
        /\ d.claim[j] # 0 => d'.claim[j] = d.claim[j] /\ d'.gpu[j] = d.gpu[j]
        /\ ~Open(d,j) => d'.result[j] = d.result[j]
        /\ d'.permit[j] > d.permit[j] => j \notin d.cancel /\ Free(d,d.claim[j]) /\ Open(d,j)
        /\ d'.wins[j] > d.wins[j] => Free(d,d'.claim[j]) /\ d.sub[j] # 0 /\ Open(d,j)
        /\ d.claim[j] \in d'.retired /\ Open(d,j) => d'.result[j] = 4
    ]_d
Safety == Evidence /\ Ownership /\ Unique /\ Resources
NoMixed == ~(1 \in d.retired /\ d.result[1] = 1 /\ d.result[2] = 4 /\ d.result[3] = 4)
NoPair == ~(d.claim[1] = 1 /\ d.claim[2] = 1 /\ d.gpu[1] = {2} /\ d.gpu[2] = {5})
NoReplacement == ~(1 \in d.retired /\ 3 \in d.owners /\ d.result[1] = 4)
NoLate == ~(1 \in d.cancel /\ d.result[1] = 1)
\* Finite service after all physical dependencies can be supplied.
Service == \E c \in Explore : c.kind \in {"Authorize","Publish","Retire"} /\ Decide(c)
Fair == Check /\ WF_d(Service)
Closed == <> (1 \in d.retired /\ (\A j \in Jobs : ~Open(d,j)))
============================================================================
