---- MODULE ucc_core_arbiter_lifecycle ----
\* Executable TLA+ Formal Specification of UCC v1.2.x HardwareArbiter Fencing,
\* Packed Atomic (OwnershipState in {Free, Claimed, Revoking, Fenced}, p0_latch, epoch),
\* Per-Domain p0_pending Accounting, Two-Step Dequeue -> Bus Lock / Fence Check,
\* Multi-Domain in_flight Quiescence, PhysicalConflictSet Mutual Exclusion,
\* DomainPoisoned, lifecycle_handoff Reserve Slot, P0 Safety Preemption over P1..P4,
\* Stale-P0 Eviction, and Lifecycle Shutdown Ordering (including non-empty queues).
\*
\* Status in offline VM: UNEXECUTED (tlc / tla2tools.jar absent).
\* CI Execution Command (Agent 4):
\*   java -cp tla2tools.jar tlc2.TLC -config ucc_core_arbiter_lifecycle.cfg ucc_core_arbiter_lifecycle.tla
\*
\* Traceability to Production Code (WP-A1-1 / A1-RC-001 / W1-06: F-02, F-06, F-29):
\*   - crates/ucc-daemon-core/src/arbiter.rs (FenceState, engage_p0_fence, claim_ownership,
\*       release_ownership, mark_domain_poisoned, execute_sync_inner, worker_loop)
\*   - crates/ucc-daemon-core/src/arbiter_conflict.rs (pack_ownership_epoch, PhysicalConflictSet)
\*   - crates/ucc-daemon-core/src/arbiter_queue.rs (DomainQueue::pop_next, prune_stale_p0, lifecycle_handoff)
\*   - crates/ucc-daemon-core/src/arbiter_shutdown.rs (HardwareArbiter::shutdown_workers)
\*   - crates/ucc-daemon-core/src/lifecycle.rs (LifecycleCoordinator::shutdown)

EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    Domains,            \* e.g. {"Ec", "HidLighting", "SysfsCpu"}
    EcAcpiConflictSet,  \* e.g. {"Ec", "HidLighting"} (domains sharing PhysicalBus::EcAcpi)
    NonP0Priorities,    \* {"P1", "P2", "P3", "P4"}
    MaxEpoch,           \* e.g. 3
    MaxP0Cap,           \* e.g. 2 (production default: 64)
    MaxNonP0Cap,        \* e.g. 2 (bounded P1..P4 lane model)
    MaxEnqueues         \* e.g. 3 (finite arrival bound)

VARIABLES
    ownership,          \* "Free" | "Claimed" | "Revoking" | "Fenced" (packed in AtomicU64)
    epoch,              \* Monotonic 61-bit fencing generation (1..MaxEpoch, packed in AtomicU64)
    p0_latch,           \* BOOLEAN: packed at bit 61 of ownership_epoch AtomicU64 (F-02)
    shutting_down,      \* BOOLEAN: FenceState::shutting_down AtomicBool
    poisoned,           \* [Domains -> BOOLEAN] (DomainPoisoned)
    worker_waiting,     \* [Domains -> BOOLEAN]: worker sleeping on Condvar
    in_flight,          \* [Domains -> BOOLEAN]: set BEFORE releasing queue lock & fence check (F-02)
    worker_stage,       \* [Domains -> {"Idle", "Dequeued", "Executing"}]
    dequeued_pri,       \* [Domains -> {"None", "P0", "P1", "P2", "P3", "P4"}]
    dequeued_epoch,     \* [Domains -> 0..MaxEpoch]
    dequeued_is_p0,     \* [Domains -> BOOLEAN]
    running_pri,        \* [Domains -> {"None", "P0", "P1", "P2", "P3", "P4"}]
    running_epoch,      \* [Domains -> 0..MaxEpoch]
    p0_pending,         \* [Domains -> Nat]: queued + in-flight P0 count (FenceState::p0_pending)
    handoff_slot,       \* [Domains -> 0..MaxEpoch]: 0 = empty, >0 = issued_epoch of lifecycle_handoff
    q_p0,               \* [Domains -> Seq(1..MaxEpoch)]
    q_non_p0,           \* [Domains -> Seq([pri: NonP0Priorities, ep: 1..MaxEpoch])]
    enqueued_total      \* 0..MaxEnqueues

vars == <<
    ownership, epoch, p0_latch, shutting_down, poisoned, worker_waiting,
    in_flight, worker_stage, dequeued_pri, dequeued_epoch, dequeued_is_p0,
    running_pri, running_epoch, p0_pending, handoff_slot, q_p0, q_non_p0,
    enqueued_total
>>

Init ==
    /\ ownership = "Free"
    /\ epoch = 1
    /\ p0_latch = FALSE
    /\ shutting_down = FALSE
    /\ poisoned = [d \in Domains |-> FALSE]
    /\ worker_waiting = [d \in Domains |-> TRUE]
    /\ in_flight = [d \in Domains |-> FALSE]
    /\ worker_stage = [d \in Domains |-> "Idle"]
    /\ dequeued_pri = [d \in Domains |-> "None"]
    /\ dequeued_epoch = [d \in Domains |-> 0]
    /\ dequeued_is_p0 = [d \in Domains |-> FALSE]
    /\ running_pri = [d \in Domains |-> "None"]
    /\ running_epoch = [d \in Domains |-> 0]
    /\ p0_pending = [d \in Domains |-> 0]
    /\ handoff_slot = [d \in Domains |-> 0]
    /\ q_p0 = [d \in Domains |-> << >>]
    /\ q_non_p0 = [d \in Domains |-> << >>]
    /\ enqueued_total = 0

\* Evict stale-epoch P0 entries when P0 queue is full (mirrors DomainQueue::prune_stale_p0)
PruneStaleP0(seq, cur_ep) ==
    SelectSeq(seq, LAMBDA e : e >= cur_ep)

DomainQueueEmpty(d) ==
    handoff_slot[d] = 0 /\ Len(q_p0[d]) = 0 /\ Len(q_non_p0[d]) = 0

QueuedP0Count(d) ==
    (IF handoff_slot[d] > 0 THEN 1 ELSE 0) + Len(q_p0[d])

\* PhysicalConflictSet mutual exclusion check: no other domain in EcAcpiConflictSet is executing.
BusFreeFor(d) ==
    IF d \in EcAcpiConflictSet THEN
        \A other \in EcAcpiConflictSet : other # d => running_pri[other] = "None"
    ELSE
        TRUE

\* Enqueue P0Safety synchronously under ownership_tx -> exec.queue (requires ownership # Free).
EnqueueP0(d) ==
    /\ ~shutting_down
    /\ ownership # "Free"
    /\ ~poisoned[d]
    /\ enqueued_total < MaxEnqueues
    /\ LET cleaned == IF Len(q_p0[d]) >= MaxP0Cap THEN PruneStaleP0(q_p0[d], epoch) ELSE q_p0[d]
           pruned == Len(q_p0[d]) - Len(cleaned)
       IN /\ Len(cleaned) < MaxP0Cap
          /\ q_p0' = [q_p0 EXCEPT ![d] = Append(cleaned, epoch)]
          /\ p0_pending' = [p0_pending EXCEPT ![d] = @ - pruned + 1]
          /\ worker_waiting' = [worker_waiting EXCEPT ![d] = FALSE]
          /\ enqueued_total' = enqueued_total + 1
          /\ UNCHANGED <<
                ownership, epoch, p0_latch, shutting_down, poisoned, in_flight,
                worker_stage, dequeued_pri, dequeued_epoch, dequeued_is_p0,
                running_pri, running_epoch, handoff_slot, q_non_p0
             >>

\* Enqueue mandatory lifecycle_handoff on reserve slot (never starved by full q_p0, A1-RC-001).
EnqueueLifecycleHandoff(d) ==
    /\ ~shutting_down
    /\ ownership # "Free"
    /\ ~poisoned[d]
    /\ enqueued_total < MaxEnqueues
    /\ LET cleaned == PruneStaleP0(q_p0[d], epoch)
           pruned == Len(q_p0[d]) - Len(cleaned)
           added == IF handoff_slot[d] = 0 THEN 1 ELSE 0
       IN /\ handoff_slot' = [handoff_slot EXCEPT ![d] = epoch]
          /\ q_p0' = [q_p0 EXCEPT ![d] = cleaned]
          /\ p0_pending' = [p0_pending EXCEPT ![d] = @ - pruned + added]
          /\ worker_waiting' = [worker_waiting EXCEPT ![d] = FALSE]
          /\ enqueued_total' = enqueued_total + 1
          /\ UNCHANGED <<
                ownership, epoch, p0_latch, shutting_down, poisoned, in_flight,
                worker_stage, dequeued_pri, dequeued_epoch, dequeued_is_p0,
                running_pri, running_epoch, q_non_p0
             >>

\* Enqueue P1..P4 synchronously under ownership_tx -> exec.queue (requires Claimed & ~p0_latch).
EnqueueNonP0(d, pri) ==
    /\ ~shutting_down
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
          ownership, epoch, p0_latch, shutting_down, poisoned, in_flight,
          worker_stage, dequeued_pri, dequeued_epoch, dequeued_is_p0,
          running_pri, running_epoch, p0_pending, handoff_slot, q_p0
       >>

\* Single AtomicU64 store in Rust (arbiter.rs:engage_p0_fence, F-02): supports Revoking & Fenced.
EngageP0Fence(target) ==
    /\ target \in {"Revoking", "Fenced"}
    /\ epoch < MaxEpoch
    /\ ownership' = IF poisoned["Ec"] THEN "Fenced" ELSE target
    /\ p0_latch' = TRUE
    /\ epoch' = epoch + 1
    /\ UNCHANGED <<
          shutting_down, poisoned, worker_waiting, in_flight, worker_stage,
          dequeued_pri, dequeued_epoch, dequeued_is_p0, running_pri,
          running_epoch, p0_pending, handoff_slot, q_p0, q_non_p0, enqueued_total
       >>

\* ClaimOwnership (arbiter.rs:claim_ownership, F-02):
\* Transitions Free | Fenced | Revoking | Claimed -> Claimed, refusing if Ec is poisoned,
\* shutting down, or any domain in Domains has in_flight=TRUE or non-empty queues.
ClaimOwnership ==
    /\ ~shutting_down
    /\ ownership \in {"Free", "Fenced", "Revoking", "Claimed"}
    /\ ~poisoned["Ec"]
    /\ \A d \in Domains : ~in_flight[d] /\ DomainQueueEmpty(d)
    /\ epoch < MaxEpoch
    /\ ownership' = "Claimed"
    /\ p0_latch' = FALSE
    /\ epoch' = epoch + 1
    /\ UNCHANGED <<
          shutting_down, poisoned, worker_waiting, in_flight, worker_stage,
          dequeued_pri, dequeued_epoch, dequeued_is_p0, running_pri,
          running_epoch, p0_pending, handoff_slot, q_p0, q_non_p0, enqueued_total
       >>

\* ReleaseOwnership (arbiter.rs:release_ownership, UCC-01): transitions ownership to Free or Fenced.
\* Forces Fenced + p0_latch' = TRUE if ANY domain is poisoned or shutting_down with an in-flight worker.
ReleaseOwnership(target) ==
    /\ target \in {"Free", "Fenced"}
    /\ ownership \in {"Free", "Claimed", "Revoking", "Fenced"}
    /\ IF (\E d \in Domains : poisoned[d])
          \/ (shutting_down /\ \E d \in Domains : in_flight[d]) THEN
          /\ ownership' = "Fenced"
          /\ p0_latch' = TRUE
       ELSE IF target = "Free" THEN
          /\ ownership' = "Free"
          /\ p0_latch' = p0_latch
       ELSE
          /\ ownership' = "Fenced"
          /\ p0_latch' = TRUE
    /\ UNCHANGED <<
          epoch, shutting_down, poisoned, worker_waiting, in_flight, worker_stage,
          dequeued_pri, dequeued_epoch, dequeued_is_p0, running_pri,
          running_epoch, p0_pending, handoff_slot, q_p0, q_non_p0, enqueued_total
       >>

\* Mark domain poisoned (arbiter.rs:mark_domain_poisoned):
\* Drains domain queues and adjusts p0_pending; if Ec is poisoned, atomically fences ownership.
MarkDomainPoisoned(d) ==
    /\ (d = "Ec" => epoch < MaxEpoch)
    /\ poisoned' = [poisoned EXCEPT ![d] = TRUE]
    /\ p0_pending' = [p0_pending EXCEPT ![d] = @ - QueuedP0Count(d)]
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
    /\ UNCHANGED <<
          shutting_down, in_flight, worker_stage, dequeued_pri, dequeued_epoch,
          dequeued_is_p0, running_pri, running_epoch, enqueued_total
       >>

\* Step 1a (Dequeue): Worker pops lifecycle_handoff under queue lock and sets in_flight=TRUE
\* BEFORE releasing the queue lock, acquiring the physical bus lock, or checking the fence.
WorkerDequeueHandoff(d) ==
    /\ worker_stage[d] = "Idle"
    /\ handoff_slot[d] > 0
    /\ handoff_slot' = [handoff_slot EXCEPT ![d] = 0]
    /\ in_flight' = [in_flight EXCEPT ![d] = TRUE]
    /\ worker_stage' = [worker_stage EXCEPT ![d] = "Dequeued"]
    /\ dequeued_pri' = [dequeued_pri EXCEPT ![d] = "P0"]
    /\ dequeued_epoch' = [dequeued_epoch EXCEPT ![d] = handoff_slot[d]]
    /\ dequeued_is_p0' = [dequeued_is_p0 EXCEPT ![d] = TRUE]
    /\ worker_waiting' = [worker_waiting EXCEPT ![d] = FALSE]
    /\ UNCHANGED <<
          ownership, epoch, p0_latch, shutting_down, poisoned, running_pri,
          running_epoch, p0_pending, q_p0, q_non_p0, enqueued_total
       >>

\* Step 1b (Dequeue): Worker pops ordinary P0 when handoff_slot is empty.
WorkerDequeueP0(d) ==
    /\ worker_stage[d] = "Idle"
    /\ handoff_slot[d] = 0
    /\ Len(q_p0[d]) > 0
    /\ q_p0' = [q_p0 EXCEPT ![d] = Tail(@)]
    /\ in_flight' = [in_flight EXCEPT ![d] = TRUE]
    /\ worker_stage' = [worker_stage EXCEPT ![d] = "Dequeued"]
    /\ dequeued_pri' = [dequeued_pri EXCEPT ![d] = "P0"]
    /\ dequeued_epoch' = [dequeued_epoch EXCEPT ![d] = Head(q_p0[d])]
    /\ dequeued_is_p0' = [dequeued_is_p0 EXCEPT ![d] = TRUE]
    /\ worker_waiting' = [worker_waiting EXCEPT ![d] = FALSE]
    /\ UNCHANGED <<
          ownership, epoch, p0_latch, shutting_down, poisoned, running_pri,
          running_epoch, p0_pending, handoff_slot, q_non_p0, enqueued_total
       >>

\* Step 1c (Dequeue): P1..P4 can ONLY be popped when both handoff_slot and q_p0 are empty.
WorkerDequeueNonP0(d) ==
    /\ worker_stage[d] = "Idle"
    /\ handoff_slot[d] = 0
    /\ Len(q_p0[d]) = 0
    /\ Len(q_non_p0[d]) > 0
    /\ LET item == Head(q_non_p0[d])
       IN /\ q_non_p0' = [q_non_p0 EXCEPT ![d] = Tail(@)]
          /\ in_flight' = [in_flight EXCEPT ![d] = TRUE]
          /\ worker_stage' = [worker_stage EXCEPT ![d] = "Dequeued"]
          /\ dequeued_pri' = [dequeued_pri EXCEPT ![d] = item.pri]
          /\ dequeued_epoch' = [dequeued_epoch EXCEPT ![d] = item.ep]
          /\ dequeued_is_p0' = [dequeued_is_p0 EXCEPT ![d] = FALSE]
          /\ worker_waiting' = [worker_waiting EXCEPT ![d] = FALSE]
          /\ UNCHANGED <<
                ownership, epoch, p0_latch, shutting_down, poisoned, running_pri,
                running_epoch, p0_pending, handoff_slot, q_p0, enqueued_total
             >>

\* Step 2 (Bus Lock + Fence Check): Mirrors execute_sync_inner closure (arbiter.rs:605-670).
\* Acquires PhysicalConflictSet bus lock, then validates poisoned, shutting_down, epoch,
\* ownership, p0_latch, and p0_pending[d] (for non-P0).
WorkerAcquireBusAndCheckFence(d) ==
    /\ worker_stage[d] = "Dequeued"
    /\ BusFreeFor(d)
    /\ LET cancelled ==
             IF dequeued_is_p0[d] THEN
                 poisoned[d] \/ shutting_down \/ dequeued_epoch[d] # epoch \/ ownership = "Free"
             ELSE
                 poisoned[d] \/ shutting_down \/ dequeued_epoch[d] # epoch
                     \/ ownership # "Claimed" \/ p0_latch \/ p0_pending[d] > 0
       IN IF cancelled THEN
             /\ in_flight' = [in_flight EXCEPT ![d] = FALSE]
             /\ worker_stage' = [worker_stage EXCEPT ![d] = "Idle"]
             /\ dequeued_pri' = [dequeued_pri EXCEPT ![d] = "None"]
             /\ dequeued_epoch' = [dequeued_epoch EXCEPT ![d] = 0]
             /\ dequeued_is_p0' = [dequeued_is_p0 EXCEPT ![d] = FALSE]
             /\ running_pri' = [running_pri EXCEPT ![d] = "None"]
             /\ running_epoch' = [running_epoch EXCEPT ![d] = 0]
             /\ p0_pending' = [p0_pending EXCEPT ![d] = IF dequeued_is_p0[d] THEN @ - 1 ELSE @]
             /\ worker_waiting' = [worker_waiting EXCEPT ![d] = (~shutting_down /\ DomainQueueEmpty(d))]
          ELSE
             /\ worker_stage' = [worker_stage EXCEPT ![d] = "Executing"]
             /\ running_pri' = [running_pri EXCEPT ![d] = dequeued_pri[d]]
             /\ running_epoch' = [running_epoch EXCEPT ![d] = dequeued_epoch[d]]
             /\ UNCHANGED <<
                   in_flight, dequeued_pri, dequeued_epoch, dequeued_is_p0,
                   p0_pending, worker_waiting
                >>
    /\ UNCHANGED <<
          ownership, epoch, p0_latch, shutting_down, poisoned,
          handoff_slot, q_p0, q_non_p0, enqueued_total
       >>

\* Step 3 (Finish): Worker completes hardware op, releases bus lock, clears in_flight,
\* and drops P0PendingGuard (decrementing p0_pending[d] iff dequeued_is_p0[d]).
WorkerFinish(d) ==
    /\ worker_stage[d] = "Executing"
    /\ in_flight' = [in_flight EXCEPT ![d] = FALSE]
    /\ worker_stage' = [worker_stage EXCEPT ![d] = "Idle"]
    /\ dequeued_pri' = [dequeued_pri EXCEPT ![d] = "None"]
    /\ dequeued_epoch' = [dequeued_epoch EXCEPT ![d] = 0]
    /\ dequeued_is_p0' = [dequeued_is_p0 EXCEPT ![d] = FALSE]
    /\ running_pri' = [running_pri EXCEPT ![d] = "None"]
    /\ running_epoch' = [running_epoch EXCEPT ![d] = 0]
    /\ p0_pending' = [p0_pending EXCEPT ![d] = IF dequeued_is_p0[d] THEN @ - 1 ELSE @]
    /\ worker_waiting' = [worker_waiting EXCEPT ![d] = (~shutting_down /\ DomainQueueEmpty(d))]
    /\ UNCHANGED <<
          ownership, epoch, p0_latch, shutting_down, poisoned,
          handoff_slot, q_p0, q_non_p0, enqueued_total
       >>

\* ShutdownWorkers (arbiter_shutdown.rs:shutdown_workers):
\* May trigger at ANY time, even with non-empty queues or in-flight tasks.
\* Sets shutting_down=TRUE, drains all domain queues, adjusts p0_pending, and wakes workers.
ShutdownWorkers ==
    /\ ~shutting_down
    /\ shutting_down' = TRUE
    /\ p0_pending' = [d \in Domains |-> p0_pending[d] - QueuedP0Count(d)]
    /\ handoff_slot' = [d \in Domains |-> 0]
    /\ q_p0' = [d \in Domains |-> << >>]
    /\ q_non_p0' = [d \in Domains |-> << >>]
    /\ worker_waiting' = [d \in Domains |-> FALSE]
    /\ UNCHANGED <<
          ownership, epoch, p0_latch, poisoned, in_flight, worker_stage,
          dequeued_pri, dequeued_epoch, dequeued_is_p0, running_pri,
          running_epoch, enqueued_total
       >>

StoppedStutter ==
    /\ shutting_down
    /\ \A d \in Domains : ~in_flight[d]
    /\ UNCHANGED vars

Next ==
    \/ \E d \in Domains : EnqueueP0(d)
    \/ \E d \in Domains : EnqueueLifecycleHandoff(d)
    \/ \E d \in Domains, pri \in NonP0Priorities : EnqueueNonP0(d, pri)
    \/ \E target \in {"Revoking", "Fenced"} : EngageP0Fence(target)
    \/ ClaimOwnership
    \/ \E target \in {"Free", "Fenced"} : ReleaseOwnership(target)
    \/ \E d \in Domains : MarkDomainPoisoned(d)
    \/ \E d \in Domains : WorkerDequeueHandoff(d)
    \/ \E d \in Domains : WorkerDequeueP0(d)
    \/ \E d \in Domains : WorkerDequeueNonP0(d)
    \/ \E d \in Domains : WorkerAcquireBusAndCheckFence(d)
    \/ \E d \in Domains : WorkerFinish(d)
    \/ ShutdownWorkers
    \/ StoppedStutter

Spec == Init /\ [][Next]_vars

\* ==================== SAFETY INVARIANTS ====================

\* No Lost Wakeup: a waiting worker in a non-stopped arbiter never leaves queued work behind.
InvNoLostWakeup ==
    \A d \in Domains :
        (worker_waiting[d] /\ ~shutting_down) => DomainQueueEmpty(d)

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

\* In-Flight Consistency: in_flight holds across both Dequeued (pre-bus-lock) and Executing stages;
\* running_pri # "None" holds iff worker is in Executing stage.
InvInFlightConsistency ==
    \A d \in Domains :
        /\ (in_flight[d] <=> (worker_stage[d] \in {"Dequeued", "Executing"}))
        /\ ((running_pri[d] # "None") <=> (worker_stage[d] = "Executing"))

\* Exact p0_pending Accounting: FenceState::p0_pending[d] always equals queued + in-flight P0 items.
InvP0PendingAccounting ==
    \A d \in Domains :
        p0_pending[d] =
            QueuedP0Count(d) + (IF in_flight[d] /\ dequeued_is_p0[d] THEN 1 ELSE 0)

\* Epoch Monotonicity (ABA resistance) as an action property:
PropMonotonicEpoch == [][epoch' >= epoch]_vars

\* Fail-Closed Release (UCC-01): no transition may release ownership to Free while any domain
\* is poisoned or while shutting_down with an in-flight/unretired worker.
PropReleaseFailClosed ==
    [][
        (ownership' = "Free" /\ ownership # "Free") =>
            ~((\E d \in Domains : poisoned[d])
              \/ (shutting_down /\ \E d \in Domains : in_flight[d]))
    ]_vars

====
