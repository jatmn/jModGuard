(set-logic QF_LIA)
; A case ID is its rank under SQLite's binary ordering of fixed-width hex IDs.
; A row is identified by (sort key, case ID), within one fixed enrollment.
(define-fun lt ((a Int) (i Int) (b Int) (j Int)) Bool
  (or (< a b) (and (= a b) (< i j))))
(declare-const a Int)
(declare-const i Int)
(declare-const b Int)
(declare-const j Int)
(declare-const c Int)
(declare-const k Int)
; Any two distinct case IDs with arbitrary integer sort keys have one ordering.
(push)
(assert (distinct i j))
(assert (= (lt a i b j) (lt b j a i)))
(check-sat)
(pop)
; Transitive strict ordering, hence a progressing cursor cannot revisit a row.
(push)
(assert (and (lt a i b j) (lt b j c k) (not (lt a i c k))))
(check-sat)
(pop)
; Before the fix a valid redacted subject generated an invalid continuation.
(push)
(assert (= a 0))
(assert (not (> a 0)))
(check-sat)
(get-value (a))
(pop)
; Every valid subject key passes the corrected cursor value validation.
(push)
(declare-const redacted Bool)
(assert (or (> a 0) (and redacted (= a 0))))
(assert (not (>= a 0)))
(check-sat)
(pop)

; Reduce either direction of a finite, uniquely ordered snapshot to its rank 0..n-1.
; The page after k rows consumes min(size,n-k). The LIMIT size+1 lookahead
; requests another page exactly when a row remains after the returned slice.
(declare-const n Int)
(declare-const seen Int)
(declare-const size Int)
(declare-const r Int)
(define-fun take () Int (ite (< (- n seen) size) (- n seen) size))
(define-fun stop () Int (+ seen take))
(push)
(assert (and (<= 0 seen n) (> size 0)))
; Test termination progress, exact continuation, and disjoint coverage of every rank.
(assert (or (> stop n) (< stop seen)
            (and (< seen n) (<= stop seen))
            (not (= (> (- n seen) size) (< stop n)))
            (and (<= 0 r) (< r n)
                 (not (= 1 (+ (ite (< r seen) 1 0)
                              (ite (and (<= seen r) (< r stop)) 1 0)
                              (ite (<= stop r) 1 0)))))))
(check-sat)
(pop)

; An ASCII prefix is zero characters without a tag or exactly 27 with one.
; Character-prefix truncation distributes over concatenation in this domain.
(declare-const prefix Int)
(declare-const human Int)
(push)
(assert (or (= prefix 0) (= prefix 27)))
(assert (>= human 0))
(assert (not (= (ite (< (+ prefix human) 512) (+ prefix human) 512)
                (+ prefix (ite (< human (- 512 prefix)) human (- 512 prefix))))))
(check-sat)
(pop)
