------------------------ MODULE RuntimeTrace ------------------------
\* Drive actual Runtime steps to the four terminal observations also
\* exercised from the CLI. Compare process starts separately from results.
EXTENDS Runtime, TLC
VARIABLE scenario
cases == {"queued","running","success","failure"}
Progress(r) ==
    /\ Storage(r)
    /\ CASE r \in issued /\ Target(r) \in Used -> Read(r)
         [] r \in wire -> Publish(r)
         [] OTHER -> TRUE
Script ==
    CASE scenario = "queued" -> Other /\ S!Cancel(1,db')
      [] reply[1] = 0 -> Progress(1)
      [] reply[2] = 0 -> Progress(2)
      [] env.sent[1] = 0 -> Process /\ Handoff
      [] env.starts[1] = 0 -> Process /\ S!Spawn(1)
      [] scenario = "running" /\ db.cancel = {} -> Other /\ S!Cancel(1,db')
      [] scenario = "running" /\ env.observed = {} -> Process /\ S!Observe(1)
      [] S!Busy # {} -> Process /\ S!Drain(1)
      [] env.frozen[1] = "open" -> Freeze /\ (env'.frozen[1] = "ok") = (scenario = "success")
      [] extra.side -> Other /\ Retry
      [] OTHER -> Progress(3)
Replay ==
    /\ Begin /\ scenario \in cases
    /\ [][S!Open(1) /\ Script /\ UNCHANGED scenario]_<<v,scenario>>
Bit(b) == IF b THEN 1 ELSE 0
Status == IF db.result[1] = "ok" THEN "succeeded" ELSE db.result[1]
Record ==
    IF S!Open(1) THEN TRUE ELSE
        PrintT(<<scenario, db.wins[1], db.permits[1], Bit(1 \in db.cancel),
                 env.starts[1], Bit(extra.sealed), Status>>)
====================================================================
