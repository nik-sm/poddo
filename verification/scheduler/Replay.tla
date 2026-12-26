------------------------------ MODULE Replay ------------------------------
\* Export the schedule after each request, including rejected requests.
\* The Rust tests compare these observations with both implementations
\* so a shared mistake in their decision code can be caught independently.
EXTENDS Rules, Sequences, TLC
VARIABLES d, i, accepted, verdict
ops == <<Op("Register",1,1,0), Op("Claim",1,1,1), Op("Submit",1,1,1), Op("Submit",1,1,2),
         Op("Claim",1,1,2), Op("Cancel",1,1,2), Op("Claim",1,1,1),
         Op("Claim",1,1,1), Op("Authorize",1,1,1), Op("Cancel",1,1,1),
         Op("Publish",1,1,1), Op("Submit",1,2,1), Op("Claim",1,2,1),
         Op("Cancel",1,2,1), Op("Authorize",1,2,1), Op("Publish",1,2,6),
         Op("Submit",1,3,1),
         Op("Claim",1,3,1), Op("Stop",1,1,1), Op("Authorize",1,3,1),
         Op("Retire",1,1,Proof(1)), Op("Register",3,1,0), Op("Register",3,1,1),
         Op("Retire",1,1,Proof(1)), Op("Publish",1,3,2), Op("Submit",3,4,1),
         Op("Claim",3,4,1), Op("Authorize",3,4,1), Op("Publish",3,4,6)>>
\* In this script each accepted command can win only once. The sole
\* temporary refusal is a claim before submission. Every other rejected
\* command has a permanent obstacle or an exact earlier winner.
Answer(c) ==
    IF Legal(d,c) THEN "Ready"
    ELSE IF c \in accepted THEN "Recorded"
    ELSE IF c.kind = "Claim" /\ d.sub[c.job] = 0 THEN "Wait"
    ELSE "Excluded"
Device(j) == IF d.gpu[j] = {} THEN 0 ELSE CHOOSE g \in d.gpu[j] : TRUE
Bit(b) == IF b THEN 1 ELSE 0
Task(j) == <<d.sub[j],d.claim[j],d.permit[j],Bit(j \in d.cancel),d.result[j],Device(j)>>
Owner == IF d.owners = {} THEN 0 ELSE CHOOSE w \in d.owners : TRUE
Record == IF i = 0 THEN TRUE ELSE
    LET c == ops[i]
        device == IF c.kind = "Claim" /\ verdict = "Ready" THEN Device(c.job) ELSE 0
    IN PrintT(<<c.kind,c.worker,c.job,c.value,verdict,device,Owner,Bit(1 \in d.stop),Bit(1 \in d.retired)>>
                              \o Task(1) \o Task(2) \o Task(3) \o Task(4))
Next == /\ i < Len(ops) /\ i' = i+1
        /\ LET c == ops[i+1] IN
           /\ verdict' = Answer(c)
           /\ accepted' = IF Legal(d,c) THEN accepted \cup {c} ELSE accepted
           /\ d' = IF Legal(d,c) THEN Effect(d,c) ELSE d
Spec == d = Seed /\ i = 0 /\ accepted = {} /\ verdict = "" /\ [][Next]_<<d,i,accepted,verdict>>
============================================================================
