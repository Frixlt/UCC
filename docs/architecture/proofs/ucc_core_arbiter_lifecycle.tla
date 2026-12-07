---- MODULE ucc_core_arbiter_lifecycle ----
\* Executable TLA+ Formal Specification of UCC v1.2.0 HardwareArbiter Fencing,
\* Packed Atomic (Ownership, p0_latch, epoch), Multi-Domain in_flight Quiescence,
\* PhysicalConflictSet Mutual Exclusion, DomainPoisoned, lifecycle_handoff Reserve Slot,
\* P0 Safety Preemption over P1..P4, Stale-P0 Eviction, and Lifecycle Shutdown Ordering.
\*
\* Status in offline VM: UNEXECUTED (tlc / tla2tools.jar absent).
\* CI Execution Command (Agent 4):
\*   java -cp tla2tools.jar tlc2.TLC -config ucc_core_arbiter_lifecycle.cfg ucc_core_arbiter_lifecycle.tla
\*
\* Traceability to Production Code (WP-A1-1 / A1-RC-001: F-02, F-06, F-29):
\*   - crates/ucc-daemon-core/src/arbiter.rs (FenceState, engage_p0_fence, claim_ownership,
\*       mark_domain_poisoned, execute_sync_inner, worker_loop)
\*   - crates/ucc-daemon-core/src/arbiter_conflict.rs (pack_ownership_epoch, PhysicalConflictSet)
\*   - crates/ucc-daemon-core/src/arbiter_queue.rs (DomainQueue::pop_next, prune_stale_p0, lifecycle_handoff)
\*   - crates/ucc-daemon-core/src/lifecycle.rs (LifecycleCoordinator::shutdown)

EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    Domains,            \* e.g. {"Ec", "HidLighting", "SysfsCpu"}
    EcAcpiConflictSet,  \* e.g. {"Ec", "HidLighting"} (domains sharing PhysicalBus::EcAcpi)
    NonP0Priorities,    \* {"P1", "P2", "P3", "P4"}
    MaxEpoch,           \* e.g. 3
    MaxP0Cap,           \* e.g. 2 (production default: 64)
    MaxNonP0Cap,        \* e.g. 2 (bounded P1..P4 lane model)
    MaxEnqueues         \* e.g. 4 (finite arrival bound)

VARIABLES
    ownership,          \* "Claimed" | "Fenced" | "Stopped" (packed in AtomicU64)
    epoch,              \* Monotonic 61-bit fencing generation (1..MaxEpoch, packed in AtomicU64)
    p0_latch,           \* BOOLEAN: packed at bit 61 of ownership_epoch AtomicU64 (F-02)
    poisoned,           \* [Domains -> BOOLEAN] (DomainPoisoned)
    worker_waiting,     \* [Domains -> BOOLEAN]: worker sleeping on Condvar
    in_flight,          \* [Domains -> BOOLEAN]: set BEFORE epoch check & TASK_STARTED (F-02)
    running_pri,        \* [Domains -> {"None", "P0", "P1", "P2", "P3", "P4"}]
    running_epoch,      \* [Domains -> 0..MaxEpoch]
    handoff_slot,       \* [Domains -> 0..MaxEpoch]: 0 = empty, >0 = issued_epoch of lifecycle_handoff
    q_p0,               \* [Domains -> Seq(1..MaxEpoch)]
    q_non_p0,           \* [Domains -> Seq([pri: NonP0Priorities, ep: 1..MaxEpoch])]
    enqueued_total      \* 0..MaxEnqueues

vars == <<
    ownership, epoch, p0_latch, poisoned, worker_waiting, in_flight,
    running_pri, running_epoch, handoff_slot, q_p0, q_non_p0, enqueued_total
>>

Init ==
    /\ ownership = "Claimed"
    /\ epoch = 1
    /\ p0_latch = FALSE
    /\ poisoned = [d \in Domains |-> FALSE]
    /\ worker_waiting = [d \in Domains |-> TRUE]
    /\ in_flight = [d \in Domains |-> FALSE]
    /\ running_pri = [d \in Domains |-> "None"]
    /\ running_epoch = [d \in Domains |-> 0]
    /\ handoff_slot = [d \in Domains |-> 0]
    /\ q_p0 = [d \in Domains |-> << >>]
    /\ q_non_p0 = [d \in Domains |-> << >>]
    /\ enqueued_total = 0

\* Evict stale-epoch P0 entries when P0 queue is full (mirrors DomainQueue::prune_stale_p0)
PruneStaleP0(seq, cur_ep) ==
    SelectSeq(seq, LAMBDA e : e >= cur_ep)

DomainQueueEmpty(d) ==
    handoff_slot[d] = 0 /\ Len(q_p0[d]) = 0 /\ Len(q_non_p0[d]) = 0

\* PhysicalConflictSet mutual exclusion check: no other domain in EcAcpiConflictSet is executing.
BusFreeFor(d) ==
    IF d \in EcAcpiConflictSet THEN
        \A other \in EcAcpiConflictSet : other # d => running_pri[other] = "None"
    ELSE
        TRUE

\* Enqueue P0Safety synchronously under ownership_tx -> exec.queue (zero TOCTOU, F-02).
EnqueueP0(d) ==
    /\ ownership # "Stopped"
    /\ ~poisoned[d]
    /\ enqueued_total < MaxEnqueues
    /\ LET cleaned == IF Len(q_p0[d]) >= MaxP0Cap THEN PruneStaleP0(q_p0[d], epoch) ELSE q_p0[d]
       IN /\ Len(cleaned) < MaxP0Cap
          /\ q_p0' = [q_p0 EXCEPT ![d] = Append(cleaned, epoch)]
          /\ worker_waiting' = [worker_waiting EXCEPT ![d] = FALSE]
          /\ enqueued_total' = enqueued_total + 1
          /\ UNCHANGED <<
                ownership, epoch, p0_latch, poisoned, in_flight,
                running_pri, running_epoch, handoff_slot, q_non_p0
             >>

\* Enqueue mandatory lifecycle_handoff on reserve slot (never starved by full q_p0, A1-RC-001).
EnqueueLifecycleHandoff(d) ==
    /\ ownership # "Stopped"
    /\ ~poisoned[d]
    /\ enqueued_total < MaxEnqueues
    /\ handoff_slot' = [handoff_slot EXCEPT ![d] = epoch]
    /\ q_p0' = [q_p0 EXCEPT ![d] = PruneStaleP0(q_p0[d], epoch)]
    /\ worker_waiting' = [worker_waiting EXCEPT ![d] = FALSE]
    /\ enqueued_total' = enqueued_total + 1
    /\ UNCHANGED <<
          ownership, epoch, p0_latch, poisoned, in_flight,
          running_pri, running_epoch, q_non_p0
       >>

\* Enqueue P1..P4 synchronously under ownership_tx -> exec.queue (requires Claimed & ~p0_latch).
EnqueueNonP0(d, pri) ==
    /\ pri \in NonP0Priorities
    /\ ownership = "Claimed"
    /\ p0_latch = FALSE
    /\ ~poisoned[d]
    /\ Len(q_non_p0[d]) < MaxNonP0Cap
    /\ enqueued_total < MaxEnqueues
    /\ q_non_p0' = [q_non_p0 EXCEPT ![d] = Append(@, [pri |-> pri, ep |-> epoch])]
    /\ worker_waiting' = [worker_waiting EXCEPT ![d] = FALSE]
    /\ enqueued_total' = enqueued_total + 1
    /\ UNCHANGED <<
          ownership, epoch, p0_latch, poisoned, in_flight,
          running_pri, running_epoch, handoff_slot, q_p0
       >>

\* Single AtomicU64 store in Rust (arbiter.rs:engage_p0_fence, F-02): exact atomic isomorphism.
EngageP0Fence ==
    /\ ownership = "Claimed"
    /\ epoch < MaxEpoch
    /\ ownership' = "Fenced"
    /\ p0_latch' = TRUE
    /\ epoch' = epoch + 1
    /\ UNCHANGED <<
          poisoned, worker_waiting, in_flight, running_pri,
          running_epoch, handoff_slot, q_p0, q_non_p0, enqueued_total
       >>

\* ReclaimOwnership (arbiter.rs:claim_ownership, F-02):
\* Refuses if Ec is poisoned OR any domain in Domains has in_flight=TRUE or non-empty queues.
ReclaimOwnership ==
    /\ ownership = "Fenced"
    /\ ~poisoned["Ec"]
    /\ \A d \in Domains : ~in_flight[d] /\ DomainQueueEmpty(d)
    /\ epoch < MaxEpoch
    /\ ownership' = "Claimed"
    /\ p0_latch' = FALSE
    /\ epoch' = epoch + 1
    /\ UNCHANGED <<
          poisoned, worker_waiting, in_flight, running_pri,
          running_epoch, handoff_slot, q_p0, q_non_p0, enqueued_total
       >>

\* Mark domain poisoned (arbiter.rs:mark_domain_poisoned):
\* Drains domain queues; if Ec is poisoned, atomically fences ownership & increments epoch.
MarkDomainPoisoned(d) ==
    /\ ownership # "Stopped"
    /\ ~poisoned[d]
    /\ (d = "Ec" => epoch < MaxEpoch)
    /\ poisoned' = [poisoned EXCEPT ![d] = TRUE]
    /\ handoff_slot' = [handoff_slot EXCEPT ![d] = 0]
    /\ q_p0' = [q_p0 EXCEPT ![d] = << >>]
    /\ q_non_p0' = [q_non_p0 EXCEPT ![d] = << >>]
    /\ worker_waiting' = [worker_waiting EXCEPT ![d] = FALSE]
    /\ IF d = "Ec" THEN
          /\ ownership' = "Fenced"
          /\ p0_latch' = TRUE
          /\ epoch' = epoch + 1
       ELSE
          UNCHANGED <<ownership, p0_latch, epoch>>
    /\ UNCHANGED <<in_flight, running_pri, running_epoch, enqueued_total>>

\* Worker pops lifecycle_handoff ahead of q_p0 and q_non_p0 (sets in_flight BEFORE epoch check).
WorkerPopHandoff(d) ==
    /\ ~in_flight[d]
    /\ running_pri[d] = "None"
    /\ handoff_slot[d] > 0
    /\ BusFreeFor(d)
    /\ LET e == handoff_slot[d]
       IN /\ handoff_slot' = [handoff_slot EXCEPT ![d] = 0]
          /\ IF poisoned[d] \/ e # epoch THEN
                /\ in_flight' = [in_flight EXCEPT ![d] = FALSE]
                /\ running_pri' = [running_pri EXCEPT ![d] = "None"]
                /\ running_epoch' = [running_epoch EXCEPT ![d] = 0]
                /\ worker_waiting' = [worker_waiting EXCEPT ![d] = (Len(q_p0[d]) = 0 /\ Len(q_non_p0[d]) = 0)]
             ELSE
                /\ in_flight' = [in_flight EXCEPT ![d] = TRUE]
                /\ running_pri' = [running_pri EXCEPT ![d] = "P0"]
                /\ running_epoch' = [running_epoch EXCEPT ![d] = e]
                /\ worker_waiting' = [worker_waiting EXCEPT ![d] = FALSE]
          /\ UNCHANGED <<ownership, epoch, p0_latch, poisoned, q_p0, q_non_p0, enqueued_total>>

\* Worker pops ordinary P0 when handoff_slot is empty.
WorkerPopP0(d) ==
    /\ ~in_flight[d]
    /\ running_pri[d] = "None"
    /\ handoff_slot[d] = 0
    /\ Len(q_p0[d]) > 0
    /\ BusFreeFor(d)
    /\ LET e == Head(q_p0[d])
           rest == Tail(q_p0[d])
       IN /\ q_p0' = [q_p0 EXCEPT ![d] = rest]
          /\ IF poisoned[d] \/ e # epoch THEN
                /\ in_flight' = [in_flight EXCEPT ![d] = FALSE]
                /\ running_pri' = [running_pri EXCEPT ![d] = "None"]
                /\ running_epoch' = [running_epoch EXCEPT ![d] = 0]
                /\ worker_waiting' = [worker_waiting EXCEPT ![d] = (Len(rest) = 0 /\ Len(q_non_p0[d]) = 0)]
             ELSE
                /\ in_flight' = [in_flight EXCEPT ![d] = TRUE]
                /\ running_pri' = [running_pri EXCEPT ![d] = "P0"]
                /\ running_epoch' = [running_epoch EXCEPT ![d] = e]
                /\ worker_waiting' = [worker_waiting EXCEPT ![d] = FALSE]
          /\ UNCHANGED <<ownership, epoch, p0_latch, poisoned, handoff_slot, q_non_p0, enqueued_total>>

\* P1..P4 can ONLY be popped when both handoff_slot and q_p0 are empty (P0 Preemption invariant).
WorkerPopNonP0(d) ==
    /\ ~in_flight[d]
    /\ running_pri[d] = "None"
    /\ handoff_slot[d] = 0
    /\ Len(q_p0[d]) = 0
    /\ Len(q_non_p0[d]) > 0
    /\ BusFreeFor(d)
    /\ LET item == Head(q_non_p0[d])
           rest == Tail(q_non_p0[d])
       IN /\ q_non_p0' = [q_non_p0 EXCEPT ![d] = rest]
          /\ IF poisoned[d] \/ item.ep # epoch \/ p0_latch \/ ownership # "Claimed" THEN
                /\ in_flight' = [in_flight EXCEPT ![d] = FALSE]
                /\ running_pri' = [running_pri EXCEPT ![d] = "None"]
                /\ running_epoch' = [running_epoch EXCEPT ![d] = 0]
                /\ worker_waiting' = [worker_waiting EXCEPT ![d] = (Len(rest) = 0)]
             ELSE
                /\ in_flight' = [in_flight EXCEPT ![d] = TRUE]
                /\ running_pri' = [running_pri EXCEPT ![d] = item.pri]
                /\ running_epoch' = [running_epoch EXCEPT ![d] = item.ep]
                /\ worker_waiting' = [worker_waiting EXCEPT ![d] = FALSE]
          /\ UNCHANGED <<ownership, epoch, p0_latch, poisoned, handoff_slot, q_p0, enqueued_total>>

WorkerFinish(d) ==
    /\ in_flight[d]
    /\ running_pri[d] # "None"
    /\ in_flight' = [in_flight EXCEPT ![d] = FALSE]
    /\ running_pri' = [running_pri EXCEPT ![d] = "None"]
    /\ running_epoch' = [running_epoch EXCEPT ![d] = 0]
    /\ worker_waiting' = [worker_waiting EXCEPT ![d] = DomainQueueEmpty(d)]
    /\ UNCHANGED <<ownership, epoch, p0_latch, poisoned, handoff_slot, q_p0, q_non_p0, enqueued_total>>

ShutdownComplete ==
    /\ ownership # "Stopped"
    /\ \A d \in Domains : ~in_flight[d] /\ running_pri[d] = "None" /\ DomainQueueEmpty(d)
    /\ ownership' = "Stopped"
    /\ worker_waiting' = [d \in Domains |-> FALSE]
    /\ UNCHANGED <<epoch, p0_latch, poisoned, in_flight, running_pri, running_epoch, handoff_slot, q_p0, q_non_p0, enqueued_total>>

StoppedStutter ==
    /\ ownership = "Stopped"
    /\ UNCHANGED vars

Next ==
    \/ \E d \in Domains : EnqueueP0(d)
    \/ \E d \in Domains : EnqueueLifecycleHandoff(d)
    \/ \E d \in Domains, pri \in NonP0Priorities : EnqueueNonP0(d, pri)
    \/ EngageP0Fence
    \/ ReclaimOwnership
    \/ \E d \in Domains : MarkDomainPoisoned(d)
    \/ \E d \in Domains : WorkerPopHandoff(d)
    \/ \E d \in Domains : WorkerPopP0(d)
    \/ \E d \in Domains : WorkerPopNonP0(d)
    \/ \E d \in Domains : WorkerFinish(d)
    \/ ShutdownComplete
    \/ StoppedStutter

Spec == Init /\ [][Next]_vars

\* ==================== SAFETY INVARIANTS ====================

\* No Lost Wakeup: a waiting worker in a non-stopped arbiter never leaves queued work behind.
InvNoLostWakeup ==
    \A d \in Domains :
        (worker_waiting[d] /\ ownership # "Stopped") => DomainQueueEmpty(d)

\* P0 Latch Coupling: p0_latch is never TRUE while ownership is Claimed (atomic AtomicU64 packing).
InvLatchCoupling ==
    p0_latch => (ownership # "Claimed")

\* Bounded Queues: no domain queue ever exceeds its configured capacity.
InvBoundedQueues ==
    \A d \in Domains :
        Len(q_p0[d]) <= MaxP0Cap /\ Len(q_non_p0[d]) <= MaxNonP0Cap

\* PhysicalConflictSet Mutual Exclusion (F-06): at most one domain in EcAcpiConflictSet executes.
InvConflictMutualExclusion ==
    \A d1, d2 \in EcAcpiConflictSet :
        (d1 # d2) => ~(running_pri[d1] # "None" /\ running_pri[d2] # "None")

\* Poisoned EC Isolation: a poisoned Ec domain is never Claimed.
InvPoisonedEcNeverClaimed ==
    poisoned["Ec"] => (ownership # "Claimed")

\* In-Flight Consistency: running_pri # "None" iff in_flight is TRUE.
InvInFlightConsistency ==
    \A d \in Domains : (running_pri[d] # "None") <=> in_flight[d]

\* Epoch Monotonicity (ABA resistance) as an action property:
PropMonotonicEpoch == [][epoch' >= epoch]_vars

====
