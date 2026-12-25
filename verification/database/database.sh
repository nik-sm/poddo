# Sourced by ../check.sh in the pinned workspace.
good='CONSTANT Bug = "none"'
run_tlc Transfer History 'INVARIANT NoRecovery' 12 "$good"
run_tlc Transfer Spec 'INVARIANT Safe Conserved PROPERTY Mapped' 0 "$good"
run_tlc Transfer Spec 'INVARIANT NoTransfer' 12 "$good"
run_tlc Transfer Spec 'INVARIANT Conserved' 12 'CONSTANT Bug = "split"'
run_tlc Transfer Spec 'INVARIANT Unique' 12 'CONSTANT Bug = "rebase"'
run_tlc Transfer Spec 'INVARIANT Accurate' 12 'CONSTANT Bug = "values"'
run_tlc Transfer FairSpec 'PROPERTY Resolution' 0 "$good"
run_tlc Binding Spec 'INVARIANT Bound' 0 "$good"
run_tlc Binding Spec 'INVARIANT Bound' 12 'CONSTANT Bug = "trustDirectory"'
run_tlc Binding Spec 'INVARIANT Bound' 12 'CONSTANT Bug = "foreign"'

files='CONSTANTS Requests = {1,2}'
valid="$files Fault = \"none\""
run_tlc FilesToMap Combined 'INVARIANT Intact IntactMap PublicationInv PROPERTY Spec Refines MapSpec Publishes PermanentHistory' 0 "$valid"
run_tlc FilesToMap Race 'PROPERTY NoRace' 13 "$valid"
run_tlc FilesToMap Combined 'PROPERTY NoStaleRead' 13 "$valid"
run_tlc FilesToMap Combined 'INVARIANT NoRetry' 12 "$valid"
for fault in early alias replace guess; do
    run_tlc FilesToMap Combined 'PROPERTY MapStep' 13 "$files Fault = \"$fault\""
    run_tlc FilesToMap Combined 'PROPERTY PublicationStep' 13 "$files Fault = \"$fault\""
done
run_tlc FilesToMap FairCombined 'PROPERTY FairMap Resolved Reconciled FairPublication DecisionOrIdle' 0 "$valid"
run_tlc FilesToMap FairCombined 'PROPERTY AlwaysDecided' 13 "$valid"
run_tlc FilesToMap FairCombined 'PROPERTY RawWireServed' 13 "$valid"
run_tlc FilesToMap FairClients 'PROPERTY Readers' 13 "$valid"
run_tlc FilesToMap WeakCombined 'PROPERTY Resolved' 13 "$valid"
run_tlc FilesToMap WeakCombined 'PROPERTY Served' 13 "$valid"

run_tlc Copies Spec 'INVARIANT Accurate PublicationInv PROPERTY Mapped Publishes PermanentHistory' 0 "$good"
for witness in NoFailedWin NoRetryWin NoLateLoss; do
    run_tlc Copies History "INVARIANT $witness" 12 "$good"
done
run_tlc Copies Spec 'INVARIANT Accurate' 12 'CONSTANT Bug = "inode"'
run_tlc Copies Spec 'INVARIANT Accurate' 12 'CONSTANT Bug = "abort"'
for bug in inode abort; do
    run_tlc Copies Spec 'PROPERTY PublicationStep' 13 "CONSTANT Bug = \"$bug\""
done

run_tlc Recovery Spec 'INVARIANT Recoverable Sealed PROPERTY Mapped' 0 'CONSTANT Fault = "none"'
run_tlc Recovery Takeover 'INVARIANT NoRecovery' 12 'CONSTANT Fault = "none"'
run_tlc Recovery Spec 'INVARIANT Recoverable' 12 'CONSTANT Fault = "early"'
run_tlc Recovery Spec 'INVARIANT Recoverable' 12 'CONSTANT Fault = "overwrite"'
run_tlc Recovery Spec 'INVARIANT Sealed' 12 'CONSTANT Fault = "readable"'
run_tlc Recovery Spec 'INVARIANT Recoverable' 12 'CONSTANT Fault = "readable"'
run_tlc Recovery LiveHelper 'INVARIANT NoLiveHelper' 12 'CONSTANT Fault = "none"'
run_tlc Recovery LateLink 'INVARIANT NoRecovery' 12 'CONSTANT Fault = "none"'

bookmark() {
    run_tlc Bookmark Spec "$2" "$3" "CONSTANT Fault = \"$1\""
}
bookmark none 'INVARIANT Correct Kept Checked Once' 0
for fault in unsynced tail guess torn foreign; do
    bookmark "$fault" 'INVARIANT Correct' 12
done
bookmark unsynced 'INVARIANT Checked' 12
bookmark hasty 'INVARIANT Kept' 12
bookmark delete 'INVARIANT Kept' 12
for witness in NoBackward NoLateLoser; do
    bookmark none "INVARIANT $witness" 12
done
bookmark none 'PROPERTY NoLostRecord' 13
