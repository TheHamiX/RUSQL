----------------------------- MODULE Commit -----------------------------
EXTENDS Naturals, FiniteSets, Sequences
CONSTANT MaxTx
VARIABLES stable, volatile, visible, acknowledged, active, phase
vars == <<stable, volatile, visible, acknowledged, active, phase>>
Tx == 1..MaxTx
Rows(t) == {<<t,1>>, <<t,2>>}
Init == /\ stable = {} /\ volatile = {} /\ visible = {}
        /\ acknowledged = {} /\ active = 0 /\ phase = "idle"
Begin(t) == /\ phase = "idle" /\ t \in Tx \ stable
            /\ active' = t /\ phase' = "private"
            /\ UNCHANGED <<stable, volatile, visible, acknowledged>>
WriteLog == /\ phase = "private" /\ volatile' = volatile \cup {active}
          /\ phase' = "logged"
          /\ UNCHANGED <<stable, visible, acknowledged, active>>
Sync == /\ phase = "logged" /\ stable' = stable \cup volatile
        /\ phase' = "durable"
        /\ UNCHANGED <<volatile, visible, acknowledged, active>>
Publish == /\ phase = "durable" /\ visible' = visible \cup Rows(active)
           /\ phase' = "published"
           /\ UNCHANGED <<stable, volatile, acknowledged, active>>
Ack == /\ phase = "published" /\ acknowledged' = acknowledged \cup {active}
       /\ phase' = "idle" /\ active' = 0
       /\ UNCHANGED <<stable, volatile, visible>>
Crash == /\ volatile' = stable /\ visible' = UNION {Rows(t):t \in stable}
         /\ phase' = "idle" /\ active' = 0
         /\ UNCHANGED <<stable, acknowledged>>
Next == (\E t \in Tx:Begin(t)) \/ WriteLog \/ Sync \/ Publish \/ Ack \/ Crash
TypeOK == /\ stable \subseteq Tx /\ volatile \subseteq Tx
          /\ acknowledged \subseteq Tx /\ active \in Tx \cup {0}
NoPartialCommit == \A t \in Tx:(visible \cap Rows(t) = {}) \/ (Rows(t) \subseteq visible)
AcknowledgedSurvivesRecovery == acknowledged \subseteq stable
NoDirtyRead == visible \subseteq UNION {Rows(t):t \in stable}
Spec == Init /\ [][Next]_vars
=============================================================================
