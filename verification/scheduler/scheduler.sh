# Independent scheduler checks. No fairness on any safety run.
schedule() {
    run_tlc Scheduler "$3" "$4" "$5" "CONSTANTS Mode = \"$1\" Fault = \"$2\""
}
for mode in full multi place; do
    schedule "$mode" none Check 'INVARIANT Safety
PROPERTY Order' 0
done
schedule multi none Fair 'PROPERTY Closed' 0
schedule full none Check 'INVARIANT NoReplacement' 12
schedule full none Check 'INVARIANT NoLate' 12
schedule multi none Check 'INVARIANT NoMixed' 12
schedule place none Check 'INVARIANT NoPair' 12
for fault in pin tag data capability cpu ram disk gpu nested alone share; do
    schedule place "$fault" Check 'INVARIANT Resources' 12
done
for fault in duplicate resurrect; do
    schedule full "$fault" Check 'INVARIANT Ownership' 12
done
for fault in epoch claimToken cancelToken foreignPermit foreign namesake silence child pending cleanup; do
    schedule full "$fault" Check 'INVARIANT Evidence' 12
done
for fault in reclaim repeat start startedFailure; do
    schedule full "$fault" Check 'INVARIANT Unique' 12
done
schedule multi partial Check 'INVARIANT Unique' 12
for fault in cancel stopPermit stopClaim rewrite reuse; do
    schedule full "$fault" Check 'PROPERTY Order' 13
done

client() {
    run_tlc Client "$3" "$4" "$5" "CONSTANTS Mode = \"$1\" Fault = \"$2\"" "${6:-}"
}
for mode in claim publish authorize failed stop; do
    client "$mode" none Spec 'INVARIANT Integrity Once Historical PublicationAnswers AnswersMatchHistory
PROPERTY Mapped Refines' 0
done
client claim none Fair 'PROPERTY Resolved' 0
client claim none NoReader 'PROPERTY Resolved' 13
client claim absence Spec 'INVARIANT Historical' 12
client claim falseRetirement Spec 'INVARIANT AnswersMatchHistory' 12 initial
client claim absence Spec 'INVARIANT AnswersMatchHistory' 12 initial
client stop wrong Spec 'INVARIANT Exact' 12
client authorize mix Spec 'PROPERTY CheckStep' 13
client claim blind Spec 'INVARIANT Once' 12
client claim none Spec 'INVARIANT NoImpatience' 12
client claim none Race 'INVARIANT NoPosthumous' 12
client claim none Race 'INVARIANT NoExcluded' 12
client stop none Spec 'INVARIANT NoStale' 12
client publish none Race 'INVARIANT NoConflict' 12
client claim none Recovery 'INVARIANT NoRecovered' 12

run_tlc Replay Spec 'INVARIANT Record' 0 'CONSTANTS Mode = "trace" Fault = "none"'
# TLC wraps longer tuples. Join only the rows emitted by Replay.
awk '
    /^<< *"/ { row = "["; sub(/^<< */, "") }
    row {
        sub(/^ +/, "")
        if (sub(/ *>>$/, "]")) { print row $0; row = "" }
        else row = row $0 " "
    }
    END { if (row) exit 1 }
' log >actual.jsonl
diff -u trace.jsonl actual.jsonl
