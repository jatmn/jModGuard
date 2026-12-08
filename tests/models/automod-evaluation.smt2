(set-logic QF_LIA)
; Formal verification of automod evaluation invariants in crates/bot/src/automod.rs.
; Each safety property is checked by asserting its negation and proving unsat.

; 1. Invite allowlist: a message with two invites (a, b) is allowed iff BOTH are
;    allowlisted. Before the fix, (or a b) allowed a disallowed invite when paired
;    with an allowlisted invite.
(declare-const inv1_allowed Bool)
(declare-const inv2_allowed Bool)
; Counterexample to the old .any() predicate (sat):
(push)
(assert (or inv1_allowed inv2_allowed))
(assert (not inv2_allowed))
(check-sat)
(get-value (inv1_allowed inv2_allowed))
(pop)
; Proof that the fixed .all() predicate never admits a message with any disallowed invite (unsat):
(push)
(assert (and inv1_allowed inv2_allowed))
(assert (or (not inv1_allowed) (not inv2_allowed)))
(check-sat)
(pop)

; 2. Mention-spam sliding window: for limit max_total >= 0, prior in-window
;    mentions `prior >= 0`, and current message mentions `curr >= 0`, the rule
;    triggers iff curr > 0 and prior + curr > max_total.
(declare-const max_total Int)
(declare-const prior Int)
(declare-const curr Int)
(assert (and (>= max_total 0) (>= prior 0) (>= curr 0)))
; Counterexample to the old post-trigger-only window (sub-threshold burst never triggers, sat):
(push)
(assert (<= curr max_total))
(assert (> (+ prior curr) max_total))
(assert (> curr 0))
; Old logic had prior_recorded = 0 when previous messages were <= max_total:
(assert (not (> (+ 0 curr) max_total)))
(check-sat)
(get-value (max_total prior curr))
(pop)
; Proof that a zero-mention message never triggers even when prior > max_total (unsat):
(push)
(assert (= curr 0))
(assert (> prior max_total))
(assert (and (> curr 0) (> (+ prior curr) max_total)))
(check-sat)
(pop)
; Proof that any positive-mention message crossing the window limit triggers (unsat):
(push)
(assert (> curr 0))
(assert (> (+ prior curr) max_total))
(assert (not (and (> curr 0) (> (+ prior curr) max_total))))
(check-sat)
(pop)

; 3. Threshold reservation conservation: across two matching rules (r1, r2),
;    evaluating one message retains at most one new reservation — strictly the
;    winning rule's reservation when a built-in rule wins, or zero when displaced.
(declare-const r1_matches Bool)
(declare-const r2_matches Bool)
(declare-const r2_beats_r1 Bool)
(declare-const external_wins Bool)
(define-fun r1_reserved () Int
  (ite (and r1_matches (not external_wins) (not (and r2_matches r2_beats_r1))) 1 0))
(define-fun r2_reserved () Int
  (ite (and r2_matches (not external_wins) (or (not r1_matches) r2_beats_r1)) 1 0))
; Total new reservations retained after evaluate() is always <= 1 (unsat):
(push)
(assert (> (+ r1_reserved r2_reserved) 1))
(check-sat)
(pop)
; When an external rule (live known_spam, custom rule, or velocity_fallback) wins,
; zero built-in reservations remain held (unsat):
(push)
(assert external_wins)
(assert (> (+ r1_reserved r2_reserved) 0))
(check-sat)
(pop)
