------------------------------ MODULE Cleanup ------------------------------
\* When may a person delete the inputs and outputs of a job?
\* One worker stages two inputs, writes two outputs and publishes.
\* Another client removes the files one by one, by hand, and may work
\* from an old view of the schedule or stop halfway.
\* Only a finished job is safe. A cancel request is not enough, because
\* a running job still saves its outputs after it was asked to stop.
EXTENDS Naturals, Sequences
CONSTANT Fault
Files == {1,2}
VARIABLES facts,           \* committed decisions about this job, in order
          view,            \* how many of them the person cleaning up sees
          worker,          \* what the job's only worker is doing
          got,             \* inputs staged so far
          input, output,   \* files in the mailbox
          cleaned, missed, late
vars == <<facts,view,worker,got,input,output,cleaned,missed,late>>
In(f,k) == \E i \in 1..k : facts[i] = f
Has(f) == In(f,Len(facts))
\* A queued job ends when it is canceled. A claimed job ends only with a
\* published result or once its worker is proven to be gone.
Finished(k) == In("publish",k) \/ In("retire",k) \/ (In("cancel",k) /\ ~In("claim",k))
Decide(f) == facts' = Append(facts,f)
Mailbox == <<input,output,cleaned>>

Init == /\ facts = <<>> /\ view = 0 /\ worker = "idle" /\ got = {}
        /\ input = Files /\ output = {} /\ cleaned = {} /\ missed = FALSE /\ late = FALSE
Look == /\ view' \in 0..Len(facts)
        /\ UNCHANGED <<facts,worker,got,Mailbox,missed,late>>
Cancel == /\ ~Has("cancel") /\ ~Finished(Len(facts)) /\ Decide("cancel")
          /\ UNCHANGED <<view,worker,got,Mailbox,missed,late>>
Claim == /\ worker = "idle" /\ ~Has("cancel") /\ Decide("claim") /\ worker' = "staging"
         /\ UNCHANGED <<view,got,Mailbox,missed,late>>
Stage(f) == /\ worker = "staging" /\ f \notin got
            /\ IF f \in input THEN got' = got \cup {f} /\ UNCHANGED missed
                              ELSE missed' = TRUE /\ UNCHANGED got
            /\ UNCHANGED <<facts,view,worker,Mailbox,late>>
Start == /\ worker = "staging" /\ got = Files /\ worker' = "running"
         /\ UNCHANGED <<facts,view,got,Mailbox,missed,late>>
\* Includes the partial outputs of a canceled or failed job.
SaveOutput(f) == /\ worker = "running" /\ f \notin output
                 /\ output' = output \cup {f}
                 /\ late' = (late \/ cleaned # {})
                 /\ UNCHANGED <<facts,view,worker,got,input,cleaned,missed>>
Publish == /\ worker \in {"staging","running"} /\ Decide("publish") /\ worker' = "done"
           /\ UNCHANGED <<view,got,Mailbox,missed,late>>
\* Recovery records the retirement only after proving the worker is gone.
Die == /\ worker \in {"staging","running"} /\ worker' = "dead"
       /\ UNCHANGED <<facts,view,got,Mailbox,missed,late>>
Retire == /\ worker = "dead" /\ ~Has("retire") /\ Decide("retire")
          /\ UNCHANGED <<view,worker,got,Mailbox,missed,late>>

May == \/ Finished(view)
       \/ Fault = "canceled" /\ In("cancel",view)
       \/ Fault = "silent" /\ In("claim",view)
Clean == /\ May
         /\ \/ \E f \in input : input' = input \ {f} /\ UNCHANGED output
            \/ \E f \in output : output' = output \ {f} /\ UNCHANGED input
         /\ cleaned' = cleaned \cup {facts[Len(facts)]}
         /\ UNCHANGED <<facts,view,worker,got,missed,late>>
Next == Look \/ Cancel \/ Claim \/ Start \/ Publish \/ Die \/ Retire \/ Clean
        \/ \E f \in Files : Stage(f) \/ SaveOutput(f)
Spec == Init /\ [][Next]_vars

\* A worker never finds an input deleted, and never writes an output
\* after cleanup began.
Safe == ~missed /\ ~late
\* A stale view can postpone cleanup, but never permits it too early.
OldViewsAgree == \A k \in 0..Len(facts) : Finished(k) => Finished(Len(facts))
\* Each kind of finished job can be cleaned, and stopping halfway is allowed.
NoAfterResult == "publish" \notin cleaned
NoAfterCrash == "retire" \notin cleaned
NoAfterCancel == "cancel" \notin cleaned
NoHalfway == ~(cleaned # {} /\ input = {1} /\ output = Files)
=============================================================================
