------------------------------ MODULE Client ------------------------------
\* Check a scheduler client against both AtomicMap and the abstract rules.
\* Even with stale reads, lost replies and crashes, the winning batch must
\* implement the requested command, not just some legal state change.
\* The initial map contains only the suffix after a validated checkpoint.
EXTENDS Rules, Sequences
VARIABLES images, winners, issued, bases, answers, dead, submitted, view,
          duplicate, late, missed, stale
Attempts == 1..4
First == CASE Mode = "publish" -> Op("Publish",1,1,1)
           [] Mode \in {"authorize","failed"} -> Op("Authorize",1,1,1)
           [] OTHER -> Op("Claim",1,1,1)
Rival == CASE Mode \in {"authorize","failed"} -> Op("Cancel",1,1,1)
           [] Mode = "stop" -> Op("Stop",1,1,1)
           [] OTHER -> Op("Retire",1,1,Proof(1))
Later == CASE Mode = "failed" -> Op("Publish",1,1,6)
           [] Mode = "authorize" -> Op("Publish",1,1,1)
           [] Mode = "stop" -> Op("Publish",1,1,2)
           [] OTHER -> Op("Register",3,1,1)
Request == <<First,Rival,Rival,Later>>
\* Attempts 2 and 3 carry the SAME logical request at successive bases.
\* The client may give up on 2, whether or not it was sent and answered,
\* look again and send 3. Attempt 2 can still arrive later.
\* Use numeric representatives for encoded values (2 means delete).
Base == <<IF Fault = "mix" THEN 1 ELSE 0,0,1,2>>
Code == <<IF Fault = "wrong" THEN 12 ELSE 11,12,12,13>>
Decode == [i \in 11..13 |-> CASE i = 11 -> First [] i = 12 -> Rival [] OTHER -> Later]
BatchFor == [r \in Attempts |-> [k \in {Base[r]+1} |-> Code[r]]]
M == INSTANCE AtomicMap WITH Requests <- Attempts, Database <- 9,
    Initial <- [k \in {} |-> 0], Batches <- BatchFor, Bug <- Fault
RECURSIVE Fold(_,_)
Fold(m,n) == IF n = 0 THEN Seed ELSE Effect(Fold(m,n-1), Decode[m[n]])
State == Fold(images[M!Current+1], M!Current)
S == INSTANCE Scheduler WITH d <- State, bad <- FALSE
mapVars == <<images,winners,issued,bases,answers,dead,submitted,view>>
audit == <<duplicate,late,missed,stale>>
all == <<mapVars,audit>>
Init == M!Init /\ duplicate = FALSE /\ late = FALSE /\ missed = FALSE /\ stale = FALSE
Save(r) ==
    /\ M!Prepare(r)
    /\ Base[r] = bases'[r].revision
    /\ view.version = bases'[r] \/ Fault = "mix"
    /\ Legal(Fold(view.data,view.version.revision),Request[r]) \/ (Fault = "blind" /\ r = 3)
    /\ Request[r].kind = "Retire" => 1 \in dead
    /\ r = 3 => 2 \in issued
    /\ stale' = (stale \/ Base[r] < M!Current)
    /\ UNCHANGED <<duplicate,late,missed>>
Deliver(r) ==
    /\ M!Commit(r)
    /\ late' = (late \/ (r = 1 /\ r \in dead))
    /\ UNCHANGED <<duplicate,missed,stale>>
Step ==
    \/ /\ M!Observe \/ M!Crash(1) \/ M!Crash(2)
       /\ UNCHANGED audit
    \/ \E r \in Attempts :
        \/ Save(r)
        \/ Deliver(r)
        \/ (M!Submit(r) \/ M!Learn(r)) /\ UNCHANGED audit
        \/ /\ r = 1 /\ r \in submitted /\ r \in dead
           /\ duplicate' = TRUE /\ UNCHANGED <<mapVars,late,missed,stale>>
        \/ /\ r = 1 /\ r \notin dead /\ answers[r] = M!Unknown
           /\ M!Current > 0 /\ winners[1].id = r
           /\ missed' = TRUE /\ UNCHANGED <<mapVars,duplicate,late,stale>>
Spec == Init /\ [][Step]_all
Mapped == M!Spec
Refines == S!Spec
CheckStep == [][S!Next]_State
Exact == \A r \in issued :
    LET b == M!Handle(r).changes
        k == bases[r].revision
    IN DOMAIN b = {k+1} /\ Decode[b[k+1]] = Request[r]
Correspondence == \A i \in 1..M!Current :
    LET c == Request[winners[i].id]
        before == Fold(images[i],i-1)
    IN Legal(before,c) /\ Fold(images[i+1],i) = Effect(before,c)
Integrity == Exact /\ Correspondence /\ M!Complete /\ M!Unique /\ M!Accurate /\ S!Ownership /\ S!Unique
\* Stale application answers are distinct from exact database receipts.
\* Check the requests of these races. Missing or mutable facts wait.
Reply(s,c) ==
    LET w == c.worker
        j == c.job
        closed == w \in s.stop \cup s.retired
        other == s.claim[j] # 0 /\ s.claim[j] # w
        decided == ~Open(s,j)
        answer(yes,no) == IF yes THEN "recorded"
                         ELSE IF no \/ Fault = "absence" THEN "excluded" ELSE "wait"
    IN CASE
        c.kind = "Claim" -> answer(s.claim[j] = w, other \/ decided \/ closed)
     [] c.kind = "Cancel" -> answer(j \in s.cancel, decided)
     [] c.kind = "Authorize" -> answer(s.claim[j] = w /\ s.permit[j] = 1,
                                      other \/ decided \/ closed \/ j \in s.cancel)
     [] c.kind = "Publish" ->
          LET cannotClaim == closed /\ s.claim[j] = 0
              cannotStart == c.value \in {1,6} /\ s.permit[j] = 0 /\ (j \in s.cancel \/ closed)
          IN answer(s.claim[j] = w /\ s.result[j] = c.value,
                    other \/ decided \/ cannotClaim \/ cannotStart)
     [] c.kind = "Stop" -> answer(w \in s.stop,w \in s.retired)
     [] c.kind = "Retire" -> answer(w \in s.retired \/ Fault = "falseRetirement",FALSE)
     [] c.kind = "Register" -> answer(w \in s.owners \cup s.retired,FALSE)
\* A cancellation before the permit permanently rules out a started result.
\* A stopped worker can still report prelaunch failure for an existing claim.
PublicationAnswers ==
    /\ (Mode \in {"authorize","failed"} /\ 1 \in State.cancel /\ State.permit[1] = 0)
       => Reply(State,Later) = "excluded"
    /\ (Mode = "stop" /\ 1 \in State.stop /\ State.claim[1] = 0)
       => Reply(State,Later) = "excluded"
Historical ==
    LET seen == Fold(view.data,view.version.revision)
    IN \A r \in Attempts : LET a == Reply(seen,Request[r])
                           IN a = "wait" \/ a = Reply(State,Request[r])
\* None of these four requests is recorded in its initial checkpoint.
\* Check every possible prefix against the actual winning commands,
\* independently of the client's interpretation of scheduler state.
WonBy(c,k) == \E i \in 1..k : Request[winners[i].id] = c
AnswersMatchHistory ==
    \A k \in 0..M!Current, r \in Attempts :
        LET c == Request[r]
            a == Reply(Fold(images[k+1],k),c)
        IN /\ (a = "recorded") = WonBy(c,k)
           /\ a = "excluded" => ~WonBy(c,M!Current) /\ ~Legal(State,c)
\* However often it is sent, a request takes effect at most once.
Once == \A i,j \in 1..M!Current : Request[winners[i].id] = Request[winners[j].id] => i = j
NoImpatience == ~(3 \in submitted /\ answers[2] = M!Unknown)
\* Force both packets into flight, with the worker's already sent at death.
Race == Init /\ [][Step /\ (1 \in dead' => 1 \in submitted)
                    /\ (M!Current' > 0 => {1,2} \subseteq submitted)]_all
NoPosthumous == ~(late /\ 3 \in State.owners /\ State.result[1] = 4)
Recovery == Init /\ [][Step /\ (answers'[1] # M!Unknown => duplicate) /\
                    (duplicate' => missed /\ 3 \in State.owners) /\ (1 \in dead' => missed)]_all
NoRecovered == ~(missed /\ duplicate /\ 3 \in State.owners /\ answers[1] = M!Won /\ view.version.revision = 0)
NoConflict == ~(answers[2] = M!Lost /\ answers[3] = M!Won /\ State.result[1] = 1)
NoStale == ~(stale /\ answers[1] = M!Lost)
NoExcluded == ~(1 \in submitted /\ answers[1] = M!Lost /\ 1 \in State.retired)
\* Abstract service of a retried handle, even after issuer loss.
Learn(r) == M!Learn(r) /\ UNCHANGED audit
Fair == Spec /\ \A r \in Attempts : WF_all(Deliver(r)) /\ WF_all(Learn(r))
NoReader == Spec /\ \A r \in Attempts : WF_all(Deliver(r))
Resolved == \A r \in Attempts : r \in submitted ~> answers[r] # M!Unknown
============================================================================
