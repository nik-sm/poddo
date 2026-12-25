------------------------------ MODULE Replace ------------------------------
\* When may a new worker take over a name, without records on the host?
\* The container runs for as long as its worker lives and never restarts.
\* The worker registers itself. Its registration names the machine, the
\* boot and the container it belongs to. That is all the evidence kept.
\* Another start on the SAME machine can look: a worker from an earlier
\* boot is dead, and so is one whose container no longer runs.
\* Nobody else can tell, except a person who knows the machine is gone.
EXTENDS Naturals, FiniteSets
CONSTANT Fault
Workers == 1..3
Machines == {1,2}
VARIABLES where,    \* machine and boot of each worker, 0 before its start
          proc,     \* none, up or dead
          prev,     \* the worker it wants to succeed, 0 for none
          sent,     \* registrations that can still arrive, even after death
          last,     \* the worker holding the name, 0 for none
          retired,
          boot, gone,
          claim, crashed,   \* one job
          granted, ran      \* workers told to start it, and those that did
vars == <<where,proc,prev,sent,last,retired,boot,gone,claim,crashed,granted,ran>>
hosts == <<where,proc,boot,gone>>
job == <<claim,crashed,granted,ran>>
Free == last = 0 \/ last \in retired
Init == /\ where = [w \in Workers |-> [machine |-> 0, boot |-> 0]]
        /\ proc = [w \in Workers |-> "none"] /\ prev = [w \in Workers |-> 0]
        /\ sent = {} /\ last = 0 /\ retired = {}
        /\ boot = [m \in Machines |-> 1] /\ gone = {}
        /\ claim = 0 /\ crashed = FALSE /\ granted = {} /\ ran = {}

\* Podman allows one container of this name on a machine.
Running(m) == {w \in Workers : proc[w] = "up" /\ where[w].machine = m}
Start(w,m) ==
    /\ proc[w] = "none" /\ m \notin gone /\ Running(m) = {}
    /\ \A u \in Workers : u < w => proc[u] # "none"
    /\ Free
    /\ where' = [where EXCEPT ![w] = [machine |-> m, boot |-> boot[m]]]
    /\ proc' = [proc EXCEPT ![w] = "up"]
    /\ prev' = [prev EXCEPT ![w] = last]
    /\ UNCHANGED <<sent,last,retired,boot,gone,job>>
Send(w) == /\ proc[w] = "up" /\ w \notin sent /\ sent' = sent \cup {w}
           /\ UNCHANGED <<hosts,prev,last,retired,job>>
\* A delayed registration wins only if its predecessor still is the last
\* one. A worker that finds itself excluded exits.
Register(w) == /\ w \in sent /\ last = prev[w] /\ Free /\ w \notin retired
               /\ last' = w /\ UNCHANGED <<hosts,prev,sent,retired,job>>
Die(w) == /\ proc[w] = "up" /\ proc' = [proc EXCEPT ![w] = "dead"]
          /\ UNCHANGED <<where,prev,sent,last,retired,boot,gone,job>>
Reboot(m) == /\ m \notin gone /\ boot[m] = 1 /\ boot' = [boot EXCEPT ![m] = 2]
             /\ proc' = [w \in Workers |->
                    IF w \in Running(m) /\ Fault # "restart" THEN "dead" ELSE proc[w]]
             /\ UNCHANGED <<where,prev,sent,last,retired,gone,job>>
\* Destroyed or switched off for good. Nothing on it runs again.
Lose(m) == /\ gone = {} /\ gone' = {m}
           /\ proc' = [w \in Workers |-> IF w \in Running(m) THEN "dead" ELSE proc[w]]
           /\ UNCHANGED <<where,prev,sent,last,retired,boot,job>>

\* What the evidence says about the worker holding the name.
Known(m) ==
    LET old == where[last]
    IN \/ /\ old.machine = m /\ m \notin gone
          /\ (old.boot # boot[m] \/ last \notin Running(m))
       \/ (Fault = "foreign" /\ old.boot # boot[m])
       \/ (Fault = "elsewhere" /\ last \notin Running(m))
Attested == where[last].machine \in gone
Retire == /\ ~Free
          /\ (\E m \in Machines : Known(m)) \/ Attested \/ Fault \in {"silence","both"}
          /\ retired' = retired \cup {last}
          /\ crashed' = (crashed \/ claim = last)
          /\ UNCHANGED <<hosts,prev,sent,last,claim,granted,ran>>

\* One job. It is never submitted again by itself.
Claim(w) == /\ proc[w] = "up" /\ last = w /\ w \notin retired /\ claim = 0
            /\ claim' = w /\ UNCHANGED <<hosts,prev,sent,last,retired,crashed,granted,ran>>
Permit == /\ claim # 0 /\ proc[claim] = "up" /\ claim \notin granted \cup retired /\ ~crashed
          /\ granted' = granted \cup {claim}
          /\ UNCHANGED <<hosts,prev,sent,last,retired,claim,crashed,ran>>
\* A worker starts the script once per permit it received. By now it may
\* have been retired without knowing it.
Run(w) == /\ w \in granted \ ran /\ proc[w] = "up" /\ ran' = ran \cup {w}
          /\ UNCHANGED <<hosts,prev,sent,last,retired,claim,crashed,granted>>
\* Fault. Give a crashed job to the next worker.
Retry == /\ Fault \in {"retry","both"} /\ crashed /\ claim' = 0 /\ crashed' = FALSE
         /\ UNCHANGED <<hosts,prev,sent,last,retired,granted,ran>>
Next == \/ \E w \in Workers : (\E m \in Machines : Start(w,m)) \/ Send(w) \/ Register(w) \/ Die(w) \/ Claim(w) \/ Run(w)
        \/ \E m \in Machines : Reboot(m) \/ Lose(m)
        \/ Retire \/ Permit \/ Retry
Spec == Init /\ [][Next]_vars

\* Only dead workers are replaced. So a live one never loses its name or
\* its running jobs, and two never share the machine's resources.
OnlyDead == \A w \in retired : proc[w] = "dead"
OneHolder == Cardinality({w \in Workers : proc[w] = "up" /\ last = w}) <= 1
\* Holds even if a live worker is wrongly retired, because nobody ever
\* gives its job to another worker.
StartsOnce == Cardinality(ran) <= 1

NoHarm == ~(\E w \in retired : proc[w] = "up" /\ w \in ran)

\* The useful cases do occur.
NoSuccessor == ~(last = 2 /\ 1 \in retired /\ claim = 2)
NoReboot == ~(last = 2 /\ 1 \in retired /\ where[1].machine = 1 /\ boot[1] = 2 /\ where[2].machine = 1)
NoOtherMachine == ~(last = 2 /\ where[1].machine # where[2].machine /\ gone # {})
\* A registration from a dead worker lands late, displaces the next one
\* and is then replaced as well.
NoLate == ~(last = 3 /\ 1 \in retired /\ prev[2] = 0 /\ prev[3] = 1)
=============================================================================
