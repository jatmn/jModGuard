(set-logic QF_LIA)
; Formal verification of CapacityReservation rebasing and reclaim monotonicity
; in src/db_compat.rs (reserve_growth_limit and commit_after_lease_probe).

(declare-const growth_stop Int)
(declare-const reclaim_stop Int)
(declare-const start_bytes Int)
(declare-const initial_bytes Int)
(declare-const reserved_bytes Int)
(declare-const add_bytes Int)
(declare-const actual_bytes Int)
(declare-const final_bytes Int)

(assert (and (> growth_stop 0)
             (> reclaim_stop growth_stop)
             (>= start_bytes 0)
             (>= initial_bytes 0)
             (>= reserved_bytes 0)
             (>= add_bytes 0)
             (>= actual_bytes 0)
             (>= final_bytes 0)))

; 1. Normal growth transaction: after a valid rebase (`actual_bytes <= initial + reserved`
;    and `actual_bytes + add_bytes <= growth_stop`) and pre-commit bound verification
;    (`final_bytes <= actual_bytes + add_bytes`), final allocation never exceeds `growth_stop` (unsat).
(push)
(assert (<= actual_bytes (+ initial_bytes reserved_bytes)))
(assert (<= (+ actual_bytes add_bytes) growth_stop))
(assert (<= final_bytes (+ actual_bytes add_bytes)))
(assert (> final_bytes growth_stop))
(check-sat)
(pop)

; 2. Counterexample to rebasing without first checking the prior bound (sat):
;    if a write already exceeded `initial + reserved`, rebasing blindly to `actual_bytes`
;    could hide an understated write bound while still fitting under `growth_stop`.
(push)
(assert (> actual_bytes (+ initial_bytes reserved_bytes)))
(assert (<= (+ actual_bytes add_bytes) growth_stop))
(check-sat)
(get-value (initial_bytes reserved_bytes actual_bytes add_bytes growth_stop))
(pop)

; 3. Reclaim transaction monotonicity: commit_after_lease_probe requires BOTH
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

; 4. Prove that when a database starts at or below `growth_stop`, a committed
;    reclaim transaction can never push allocation above `growth_stop` (unsat).
(push)
(assert (<= start_bytes growth_stop))
(assert (<= final_bytes reclaim_stop))
(assert (<= final_bytes (max_i start_bytes growth_stop)))
(assert (> final_bytes growth_stop))
(check-sat)
(pop)
