--------------------------- MODULE Directory ---------------------------
EXTENDS Naturals, FiniteSets
CONSTANT Writers
VARIABLES generation, directory, observed, pending, published, pinned
vars == <<generation, directory, observed, pending, published, pinned>>
Init == /\ generation = 0 /\ directory = {}
        /\ observed = [w \in Writers |-> 0]
        /\ pending = {} /\ published = {} /\ pinned = {}
Prepare(w) == /\ w \notin published /\ observed' = [observed EXCEPT ![w] = generation]
              /\ pending' = pending \cup {w}
              /\ UNCHANGED <<generation, directory, published, pinned>>
CAS(w) == /\ w \in pending /\ observed[w] = generation
          /\ directory' = directory \cup {w}
          /\ generation' = generation + 1
          /\ published' = published \cup {w} /\ pending' = pending \ {w}
          /\ UNCHANGED <<observed, pinned>>
Retry(w) == /\ w \in pending /\ observed[w] # generation
            /\ observed' = [observed EXCEPT ![w] = generation]
            /\ UNCHANGED <<generation, directory, pending, published, pinned>>
Pin == /\ pinned' = pinned \cup {directory}
       /\ UNCHANGED <<generation, directory, observed, pending, published>>
Next == (\E w \in Writers: Prepare(w) \/ CAS(w) \/ Retry(w)) \/ Pin
NoLostPublished == published = directory
GenerationCount == generation = Cardinality(directory)
SnapshotSubset == \A view \in pinned:view \subseteq directory
Spec == Init /\ [][Next]_vars
=============================================================================
