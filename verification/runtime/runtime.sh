# Sourced by ../check.sh in its disposable work directory.
runtime() {
    run_tlc Runtime "$2" "$3" "$4" "CONSTANTS Requests = {1,2,3} Fault = \"$1\""
}
runtime none Check 'INVARIANT Safety
PROPERTY Gate Ordering Stability Monotonic Correspondence Spec Refines' 0
for fault in silence pending child engine; do
    runtime "$fault" Race 'INVARIANT Quiescent' 12
done
for fault in cleanup unsealed missing alias; do
    runtime "$fault" Race 'INVARIANT Sealed' 12
done
for fault in recovered deadline halt observed; do
    runtime "$fault" Race 'PROPERTY Gate' 13
done
runtime replay Race 'INVARIANT AtMostOnce' 12
runtime replay Race 'INVARIANT ScriptsOnce' 12
runtime trust Race 'INVARIANT OnlyConfirmed' 12
runtime rebase Race 'PROPERTY Monotonic' 13
for witness in NoLateWrite NoRejoin NoLostPublication NoFencedPublication NoPendingEngine; do
    runtime none Race "INVARIANT $witness" 12
done
for witness in NoAbandonedPermit NoLatePermit NoLateStart NoPosthumousPublication; do
    runtime none Race "PROPERTY $witness" 13
done
run_tlc RuntimeTrace Replay 'INVARIANT Record Safety
PROPERTY Gate Ordering Stability Correspondence Spec Refines' 0 'CONSTANTS Requests = {1,2,3} Fault = "none"'
sed -n 's/^<<\(".*\)>>$/[\1]/p' log | LC_ALL=C sort > observed.jsonl
diff -u runtime.jsonl observed.jsonl

selection() {
    run_tlc Selection Spec "$2" "$3" "CONSTANT Fault = \"$1\""
}
selection none 'INVARIANT Intact' 0
for fault in unchecked open reuse stream; do
    selection "$fault" 'INVARIANT Intact' 12
done
selection none 'PROPERTY NoDelayedWrite' 13
selection none 'PROPERTY NoAfterCleanup' 13

replace() {
    run_tlc Replace Spec "$2" "$3" "CONSTANT Fault = \"$1\""
}
replace none 'INVARIANT OnlyDead OneHolder StartsOnce' 0
for fault in silence foreign elsewhere restart; do
    replace "$fault" 'INVARIANT OnlyDead' 12
done
# Even a wrong verdict never starts a job twice, unless it is retried.
replace silence 'INVARIANT StartsOnce' 0
for fault in retry both; do
    replace "$fault" 'INVARIANT StartsOnce' 12
done
for witness in NoSuccessor NoReboot NoOtherMachine NoLate; do
    replace none "INVARIANT $witness" 12
done

# A script's exit and a lost report are both insufficient evidence.
run_tlc Descendants Spec 'INVARIANT EmptyBeforeCollection' 12 'CONSTANTS ScriptOnly = TRUE TrustLoss = FALSE ObserveEOF = TRUE'
run_tlc Descendants Spec 'INVARIANT RequiresReport' 12 'CONSTANTS ScriptOnly = FALSE TrustLoss = TRUE ObserveEOF = TRUE'
tree='CONSTANTS ScriptOnly = FALSE TrustLoss = FALSE ObserveEOF = TRUE'
run_tlc Descendants Spec 'INVARIANT EmptyBeforeCollection RequiresReport' 0 "$tree"
run_tlc Descendants Spec 'INVARIANT NoLateFork' 12 "$tree"
run_tlc Descendants Spec 'INVARIANT NoNaturalCompletion' 12 "$tree"
run_tlc Descendants FairSpec 'PROPERTY Completion AfterWorkerDeath' 0 "$tree"
run_tlc Descendants FairSpec 'PROPERTY AfterWorkerDeath' 13 'CONSTANTS ScriptOnly = FALSE TrustLoss = FALSE ObserveEOF = FALSE'

# Local launches must settle before the dedicated store can be inspected.
nested() {
    run_tlc NestedCleanup "$2" "$3" "$4" "CONSTANT Policy = \"$1\""
}
nested skipPreflight Spec 'INVARIANT PreservePrior' 12
nested trustPath Spec 'INVARIANT PreserveForeign' 12
nested early Spec 'INVARIANT SafeCollection' 12
nested trustCommand Spec 'INVARIANT SafeCollection' 12
nested verified Spec 'INVARIANT PreservePrior PreserveForeign SafeCollection' 0
nested verified Spec 'INVARIANT NoReuse' 12
nested verified Spec 'INVARIANT NoRacingLaunch' 12
nested verified FairSpec 'PROPERTY Resolved' 0

cleanup() {
    run_tlc Cleanup Spec "$2" "$3" "CONSTANT Fault = \"$1\""
}
cleanup none 'INVARIANT Safe OldViewsAgree' 0
for fault in canceled silent; do
    cleanup "$fault" 'INVARIANT Safe' 12
done
for witness in NoAfterResult NoAfterCrash NoAfterCancel NoHalfway; do
    cleanup none "INVARIANT $witness" 12
done
