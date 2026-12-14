(set-logic QF_LIA)
; Formal verification of CapacityReservation rebasing and reclaim monotonicity
; in src/db_compat.rs (reserve_growth_limit, check_epoch_and_capacity, and the
; batched capacity guard in commit_check_batch, which bounds the page count by
; the same minimum).

(declare-const growth_stop Int)
(declare-const reclaim_stop Int)
(declare-const start_bytes Int)
(declare-const initial_bytes Int)
(declare-const reserved_bytes Int)
(declare-const add_bytes Int)
(declare-const next_add_bytes Int)
(declare-const actual_bytes Int)
(declare-const final_bytes Int)

(assert (and (> growth_stop 0)
             (> reclaim_stop growth_stop)
             (>= start_bytes 0)
             (>= initial_bytes 0)
             (>= reserved_bytes 0)
             (>= add_bytes 0)
             (>= next_add_bytes 0)
             (>= actual_bytes 0)
             (>= final_bytes 0)))

; 1. Normal growth transaction: on the rebase branch (cumulative admission failed:
;    `initial + reserved + add > growth_stop`), after verifying the prior bound
;    (`actual <= initial + reserved`), admitting `actual + add <= growth_stop`,
;    and checking pre-commit `final <= actual + add`, final allocation never
;    exceeds `growth_stop` (unsat).
(push)
(assert (> (+ initial_bytes reserved_bytes add_bytes) growth_stop))
(assert (<= actual_bytes (+ initial_bytes reserved_bytes)))
(assert (<= (+ actual_bytes add_bytes) growth_stop))
(assert (<= final_bytes (+ actual_bytes add_bytes)))
(assert (> final_bytes growth_stop))
(check-sat)
(pop)

; 2. Counterexample to omitting the prior-bound poison/pause guard on rebase (sat):
;    When cumulative admission fails (`initial + reserved + add > growth_stop`)
;    and a prior write already exceeded its bound (`actual > initial + reserved`),
;    the rejected call leaves the old baseline `(initial, reserved)` in place.
;    Without poisoning the transaction and pausing GrowthGuard, a subsequent
;    smaller write (`next_add`) can take the cumulative path
;    (`initial + reserved + next_add <= growth_stop`) and satisfy Rust's
;    pre-commit bound (`actual <= final <= initial + reserved + next_add`),
;    committing even though an understated write bound was already observed.
(push)
(assert (> (+ initial_bytes reserved_bytes add_bytes) growth_stop))
(assert (> actual_bytes (+ initial_bytes reserved_bytes)))
(assert (<= (+ initial_bytes reserved_bytes next_add_bytes) growth_stop))
(assert (>= final_bytes actual_bytes))
(assert (<= final_bytes (+ initial_bytes reserved_bytes next_add_bytes)))
(assert (<= final_bytes growth_stop))
(check-sat)
(get-value (initial_bytes reserved_bytes add_bytes actual_bytes next_add_bytes final_bytes growth_stop))
(pop)

; 3. Proof that the poison/pause guard blocks any follow-up commit once
;    `actual > initial + reserved` is observed on the rebase branch (unsat).
;    Explicitly models the runtime state transition `poisoned_after` and the
;    commit admission predicate `followup_commits` (which checks both the
;    poison/pause guard and the cumulative + pre-commit bounds).
(push)
(declare-const poisoned_before Bool)
(define-fun rebase_understated () Bool
  (and (> (+ initial_bytes reserved_bytes add_bytes) growth_stop)
       (> actual_bytes (+ initial_bytes reserved_bytes))))
(define-fun poisoned_after () Bool (or poisoned_before rebase_understated))
(define-fun followup_commits () Bool
  (and (not poisoned_after)
       (<= (+ initial_bytes reserved_bytes next_add_bytes) growth_stop)
       (>= final_bytes actual_bytes)
       (<= final_bytes (+ initial_bytes reserved_bytes next_add_bytes))
       (<= final_bytes growth_stop)))
(assert rebase_understated)
(assert followup_commits)
(check-sat)
(pop)

; 4. Reclaim transaction monotonicity: the pre-commit check requires BOTH
;    `final_bytes <= reclaim_stop` AND `final_bytes <= max(start_bytes, growth_stop)`.
;    Prove that when a database starts above `growth_stop`, a committed reclaim
;    transaction can never increase allocation above `start_bytes` (unsat).
(define-fun max_i ((x Int) (y Int)) Int (ite (>= x y) x y))
(push)
(assert (> start_bytes growth_stop))
(assert (<= final_bytes reclaim_stop))
(assert (<= final_bytes (max_i start_bytes growth_stop)))
(assert (> final_bytes start_bytes))
(check-sat)
(pop)

; 5. Prove that when a database starts at or below `growth_stop`, a committed
;    reclaim transaction can never push allocation above `growth_stop` (unsat).
(push)
(assert (<= start_bytes growth_stop))
(assert (<= final_bytes reclaim_stop))
(assert (<= final_bytes (max_i start_bytes growth_stop)))
(assert (> final_bytes growth_stop))
(check-sat)
(pop)
