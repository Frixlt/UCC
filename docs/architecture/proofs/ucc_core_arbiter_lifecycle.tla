---- MODULE ucc_core_arbiter_lifecycle ----
\* Executable TLA+ Formal Specification of UCC v1.2.0 HardwareArbiter Fencing,
\* P0 Safety Preemption, Stale-P0 Eviction, and Lifecycle Shutdown Ordering.
\*
\* Status in Agent 1 offline VM: UNEXECUTED (tlc / tla2tools.jar absent).
\* CI Execution Command (Agent 4):
\*   java -cp tla2tools.jar tlc2.TLC -config ucc_core_arbiter_lifecycle.cfg ucc_core_arbiter_lifecycle.tla
\*
\* Traceability to Production Code (commit 9570810+):
\*   - crates/ucc-daemon-core/src/arbiter.rs (FenceState, engage_p0_fence, claim_ownership, execute_sync_cow)
\*   - crates/ucc-daemon-core/src/arbiter_queue.rs (DomainQueue::pop_next, prune_stale_p0)
\*   - crates/ucc-daemon-core/src/lifecycle.rs (LifecycleCoordinator::shutdown)

EXTENDS Naturals, Sequences

CONSTANTS
    MaxEpoch,       \* e.g. 3
    MaxP0Cap,       \* e.g. 2 (production default: 64)
    MaxP1Cap,       \* e.g. 2 (production default: 8)
    MaxEnqueues     \* e.g. 4 (finite arrival bound)

VARIABLES
    ownership,      \* "Claimed" | "Fenced" | "Stopped"
    epoch,          \* Monotonic fencing generation (1..MaxEpoch)
    p0_latch,       \* BOOLEAN: blocks non-P0 admission while fenced
    worker_waiting, \* BOOLEAN: worker sleeping on Condvar
    running_pri,    \* "None" | "P0" | "P1"
    running_epoch,  \* 0..MaxEpoch
    q_p0,           \* Seq of issued_epoch for queued P0 tasks
    q_p1,           \* Seq of issued_epoch for queued P1 tasks
    enqueued_total  \* 0..MaxEnqueues

vars == <<ownership, epoch, p0_latch, worker_waiting, running_pri, running_epoch, q_p0, q_p1, enqueued_total>>

Init ==
    /\ ownership = "Claimed"
    /\ epoch = 1
    /\ p0_latch = FALSE
    /\ worker_waiting = TRUE
    /\ running_pri = "None"
    /\ running_epoch = 0
    /\ q_p0 = << >>
    /\ q_p1 = << >>
    /\ enqueued_total = 0

\* Evict stale-epoch P0 entries when P0 queue is full (mirrors DomainQueue::prune_stale_p0)
PruneStaleP0(seq, cur_ep) ==
    SelectSeq(seq, LAMBDA e : e >= cur_ep)

EnqueueP0 ==
    /\ ownership # "Stopped"
    /\ enqueued_total < MaxEnqueues
    /\ LET cleaned == IF Len(q_p0) >= MaxP0Cap THEN PruneStaleP0(q_p0, epoch) ELSE q_p0
       IN /\ Len(cleaned) < MaxP0Cap
          /\ q_p0' = Append(cleaned, epoch)
          /\ worker_waiting' = FALSE
          /\ enqueued_total' = enqueued_total + 1
          /\ UNCHANGED <<ownership, epoch, p0_latch, running_pri, running_epoch, q_p1>>

EnqueueP1 ==
    /\ ownership = "Claimed"
    /\ p0_latch = FALSE
    /\ Len(q_p1) < MaxP1Cap
    /\ enqueued_total < MaxEnqueues
    /\ q_p1' = Append(q_p1, epoch)
    /\ worker_waiting' = FALSE
    /\ enqueued_total' = enqueued_total + 1
    /\ UNCHANGED <<ownership, epoch, p0_latch, running_pri, running_epoch, q_p0>>

\* Coarse-grained abstraction: in Rust (`arbiter.rs:415-428`), `p0_latch` is stored
\* before `ownership_epoch` in two separate atomics, creating a fail-closed transient
\* `(Claimed, p0_latch = TRUE)` window intercepted by `arbiter.rs:549`.
EngageP0Fence ==
    /\ ownership = "Claimed"
    /\ epoch < MaxEpoch
    /\ ownership' = "Fenced"
    /\ p0_latch' = TRUE
    /\ epoch' = epoch + 1
    /\ UNCHANGED <<worker_waiting, running_pri, running_epoch, q_p0, q_p1, enqueued_total>>

ReclaimOwnership ==
    /\ ownership = "Fenced"
    /\ epoch < MaxEpoch
    /\ ownership' = "Claimed"
    /\ p0_latch' = FALSE
    /\ epoch' = epoch + 1
    /\ UNCHANGED <<worker_waiting, running_pri, running_epoch, q_p0, q_p1, enqueued_total>>

WorkerPopP0 ==
    /\ running_pri = "None"
    /\ Len(q_p0) > 0
    /\ LET e == Head(q_p0)
           rest == Tail(q_p0)
       IN /\ q_p0' = rest
          /\ IF e # epoch THEN
                /\ running_pri' = "None"
                /\ running_epoch' = 0
                /\ worker_waiting' = (Len(rest) = 0 /\ Len(q_p1) = 0)
             ELSE
                /\ running_pri' = "P0"
                /\ running_epoch' = e
                /\ worker_waiting' = FALSE
          /\ UNCHANGED <<ownership, epoch, p0_latch, q_p1, enqueued_total>>

\* P1 can ONLY be popped when q_p0 is empty (P0 Preemption invariant)
WorkerPopP1 ==
    /\ running_pri = "None"
    /\ Len(q_p0) = 0
    /\ Len(q_p1) > 0
    /\ LET e == Head(q_p1)
           rest == Tail(q_p1)
       IN /\ q_p1' = rest
          /\ IF e # epoch \/ p0_latch THEN
                /\ running_pri' = "None"
                /\ running_epoch' = 0
                /\ worker_waiting' = (Len(rest) = 0)
             ELSE
                /\ running_pri' = "P1"
                /\ running_epoch' = e
                /\ worker_waiting' = FALSE
          /\ UNCHANGED <<ownership, epoch, p0_latch, q_p0, enqueued_total>>

WorkerFinish ==
    /\ running_pri # "None"
    /\ running_pri' = "None"
    /\ running_epoch' = 0
    /\ worker_waiting' = (Len(q_p0) = 0 /\ Len(q_p1) = 0)
    /\ UNCHANGED <<ownership, epoch, p0_latch, q_p0, q_p1, enqueued_total>>

ShutdownComplete ==
    /\ ownership # "Stopped"
    /\ running_pri = "None"
    /\ Len(q_p0) = 0
    /\ Len(q_p1) = 0
    /\ ownership' = "Stopped"
    /\ worker_waiting' = FALSE
    /\ UNCHANGED <<epoch, p0_latch, running_pri, running_epoch, q_p0, q_p1, enqueued_total>>

StoppedStutter ==
    /\ ownership = "Stopped"
    /\ UNCHANGED vars

Next ==
    \/ EnqueueP0
    \/ EnqueueP1
    \/ EngageP0Fence
    \/ ReclaimOwnership
    \/ WorkerPopP0
    \/ WorkerPopP1
    \/ WorkerFinish
    \/ ShutdownComplete
    \/ StoppedStutter

Spec == Init /\ [][Next]_vars

\* ==================== SAFETY INVARIANTS ====================

\* No Lost Wakeup: a waiting worker in a non-stopped arbiter never leaves queued work behind.
InvNoLostWakeup ==
    (worker_waiting /\ ownership # "Stopped") => (Len(q_p0) = 0 /\ Len(q_p1) = 0)

\* P0 Latch Coupling: p0_latch is never TRUE while ownership is Claimed.
InvLatchCoupling ==
    p0_latch => (ownership # "Claimed")

\* Bounded Queues: neither queue ever exceeds its configured capacity.
InvBoundedQueues ==
    Len(q_p0) <= MaxP0Cap /\ Len(q_p1) <= MaxP1Cap

\* Epoch Monotonicity (ABA resistance) as an action property:
PropMonotonicEpoch == [][epoch' >= epoch]_vars

====
