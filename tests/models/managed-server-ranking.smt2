; For any two retained rows in a fixed profile and locale, k is the rank of
; their (primary key, collated name, ID) tuple in the comparator's total preorder.
; The original position breaks complete ties in JavaScript's stable sort.
(set-logic QF_LIRA)
(define-fun before ((ka Int) (ia Int) (kb Int) (ib Int)) Bool
  (or (< ka kb) (and (= ka kb) (< ia ib))))
(declare-const ka Int)
(declare-const kb Int)
(declare-const ia Int)
(declare-const ib Int)
(declare-const fa Int)
(declare-const fb Int)
; Filtering can renumber the two positions, but preserves their relative order.
(push)
(assert (distinct ia ib))
(assert (distinct fa fb))
(assert (= (< ia ib) (< fa fb)))
(assert (distinct (before ka ia kb ib) (before ka fa kb fb)))
(check-sat) ; unsat: sorting then filtering preserves every retained pair.
(pop)

; Member counts are null or finite and nonnegative. Known counts sort largest
; first. Using -1 for a missing count places it after every known count.
(declare-const knownA Bool)
(declare-const knownB Bool)
(declare-const a Real)
(declare-const b Real)
(assert (and (>= a 0) (>= b 0)))
(define-fun countKey ((known Bool) (n Real)) Real (ite known (- n) 1))
(assert (distinct (< (countKey knownA a) (countKey knownB b))
                  (and knownA (or (not knownB) (> a b)))))
(check-sat) ; unsat
