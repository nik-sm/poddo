------------------------------- MODULE Batch -------------------------------
\* How do we know a snapshot contains the right values?
\* This module defines both applying a batch to a map and looking up the last change to each key.
\* FilesToMap and AtomicMap show that these independent ways of reconstructing a value agree.
EXTENDS Naturals
\* Keys and values are finite byte representatives. Use
\* the distinguished value 2 for deletion in these instances.
Apply(m, b) ==
    [k \in {x \in DOMAIN m \cup DOMAIN b : x \notin DOMAIN b \/ b[x] # 2} |->
        IF k \in DOMAIN b THEN b[k] ELSE m[k]]

Lookup(m,k) == IF k \in DOMAIN m THEN m[k] ELSE 2
Hits(h,k,n) == {i \in 1..n : k \in DOMAIN h[i].changes}
Latest(S) == CHOOSE j \in S : \A i \in S : i <= j
LastAt(h,m,k,n) ==
    LET hits == Hits(h,k,n)
    IN IF hits = {} THEN Lookup(m,k) ELSE h[Latest(hits)].changes[k]
============================================================================
