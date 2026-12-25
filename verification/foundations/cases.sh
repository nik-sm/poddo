# Sourced by ../check.sh inside the pinned, disposable TLC workspace.
run_tlc Journal Spec 'INVARIANT Sound' 0 'CONSTANT Requests = {1,2,3}'
run_tlc Journal FairSpec 'PROPERTY Resolution' 0 'CONSTANT Requests = {1,2,3}'

run_tlc Links Spec 'INVARIANT Intact PROPERTY Refines' 0 'CONSTANTS Requests = {1,2,3} Fault = "none"'
links='CONSTANTS Requests = {1,2} Fault = "none"'
run_tlc Links FairSpec 'PROPERTY FairRefines Resolution' 0 "$links"
run_tlc Links WeakSpec 'PROPERTY Resolution' 13 "$links"
for fault in early replace alias guess; do
    run_tlc Links Spec 'PROPERTY RefinesStep' 13 "CONSTANTS Requests = {1,2} Fault = \"$fault\""
done
run_tlc Links Spec 'PROPERTY NoLateWin' 13 "$links"
run_tlc Links Spec 'INVARIANT NoRetryWin' 12 "$links"
run_tlc Links Spec 'INVARIANT NoConflict' 12 "$links"


safety='INVARIANT Ownership Capacity Evidence OneClaim Attempts NoReplay PROPERTY Stable Ordered'
race='CONSTANTS Workers = {1,3} Jobs = {1} Scenario = "race"'
placement='CONSTANTS Workers = {1,2} Jobs = {1,2,3,4} Scenario = "placement"'
full='CONSTANTS Workers = {1,2,3} Jobs = {1} Scenario = "full"'
good='Fault = "none"'
run_tlc Schedule Spec "$safety" 0 "$full $good"
run_tlc Schedule Spec "$safety" 0 "$placement $good"
run_tlc Schedule FairSpec 'PROPERTY Completion' 0 "$placement $good"
run_tlc Schedule FairSpec 'PROPERTY Resolution Retirement Shutdown Replaced Rejoin' 0 "$race $good"
run_tlc Schedule Spec 'INVARIANT Ownership' 12 "$full Fault = \"duplicate\""
run_tlc Schedule Spec 'PROPERTY Stable' 13 "$full Fault = \"reuse\""
run_tlc Schedule Spec 'INVARIANT Evidence' 12 "$race Fault = \"exit\""
for fault in pin budget slot exclusive; do
    run_tlc Schedule Spec 'INVARIANT Capacity' 12 "$placement Fault = \"$fault\""
done
run_tlc Schedule Spec 'INVARIANT OneClaim' 12 "$placement Fault = \"reclaim\""
run_tlc Schedule Spec 'INVARIANT Attempts' 12 "$race Fault = \"permit\""
run_tlc Schedule Spec 'INVARIANT NoReplay' 12 "$race Fault = \"replay\""
run_tlc Schedule Spec 'PROPERTY Stable' 13 "$race Fault = \"ignoreCancel\""
run_tlc Schedule FairSpec 'PROPERTY Resolution' 13 "$race Fault = \"hold\""
run_tlc Schedule Spec 'INVARIANT NoShared' 12 "$placement $good"
run_tlc Schedule Spec 'PROPERTY NoLateStart' 13 "$race $good"
for witness in NoRecovery NoRejoin NoLateCancel; do
    run_tlc Schedule Spec "INVARIANT $witness" 12 "$race $good"
done

joined='CONSTANTS Requests = {1,2,3}'
run_tlc Joined Combined 'INVARIANT OnlyConfirmed PROPERTY Spec Refines Scheduler' 0 "$joined $good"
run_tlc Joined Combined 'INVARIANT OnlyConfirmed' 12 "$joined Fault = \"trust\""
for witness in NoStart NoCrashResult NoFencedPermit; do
    run_tlc Joined Combined "INVARIANT $witness" 12 "$joined $good"
done
