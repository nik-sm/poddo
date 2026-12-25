--------------------------- MODULE Versions ---------------------------
EXTENDS Naturals, Sequences
Prefix(h, k) == SubSeq(h, 1, k)
Current(version, expected) == version = expected
Install(h, p, row, after) == Current(Len(h), Len(p)) /\ h = p /\ after = Append(h, row)
Winner(h, p) == h[Len(p) + 1]
=======================================================================
