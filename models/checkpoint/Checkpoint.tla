-------------------------- MODULE Checkpoint --------------------------
EXTENDS Naturals, FiniteSets
CONSTANT MaxSeq
VARIABLES durable, acknowledged, checkpoint, wal, cut, phase, dataSynced
vars == <<durable, acknowledged, checkpoint, wal, cut, phase, dataSynced>>
Init == /\ durable = 0 /\ acknowledged = 0 /\ checkpoint = 0
        /\ wal = {} /\ cut = 0 /\ phase = "idle" /\ dataSynced = FALSE
Commit == /\ durable < MaxSeq /\ durable' = durable + 1
          /\ acknowledged' = durable + 1 /\ wal' = wal \cup {durable+1}
          /\ UNCHANGED <<checkpoint, cut, phase, dataSynced>>
Start == /\ phase = "idle" /\ cut' = durable /\ phase' = "writing"
         /\ dataSynced' = FALSE
         /\ UNCHANGED <<durable, acknowledged, checkpoint, wal>>
SyncData == /\ phase = "writing" /\ dataSynced' = TRUE /\ phase' = "data"
            /\ UNCHANGED <<durable, acknowledged, checkpoint, wal, cut>>
PublishRoot == /\ phase = "data" /\ dataSynced /\ checkpoint' = cut
               /\ phase' = "root"
               /\ UNCHANGED <<durable, acknowledged, wal, cut, dataSynced>>
Truncate == /\ phase = "root" /\ wal' = {s \in wal:s > checkpoint}
            /\ phase' = "idle"
            /\ UNCHANGED <<durable, acknowledged, checkpoint, cut, dataSynced>>
Crash == /\ phase' = "idle" /\ dataSynced' = FALSE /\ cut' = checkpoint
         /\ UNCHANGED <<durable, acknowledged, checkpoint, wal>>
Next == Commit \/ Start \/ SyncData \/ PublishRoot \/ Truncate \/ Crash
Recoverable == \A s \in 1..acknowledged:s <= checkpoint \/ s \in wal
RootNeverAhead == checkpoint <= durable
Spec == Init /\ [][Next]_vars
=============================================================================
