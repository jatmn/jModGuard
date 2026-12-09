(set-logic QF_LIA)
; Formal verification of member directory cleanup candidate selection
; (MEMBER_CLEANUP_CANDIDATE_SQL) and CleanupHistory::next_step in
; src/db/guild_data/member_directory.rs.

(declare-const is_current Bool)
(declare-const is_banned Bool)
(declare-const ever_banned Bool)
(declare-const has_pending_ban Bool)
(declare-const has_target_check Bool)
(declare-const has_cleanup_after Bool)
(declare-const cleanup_after_ms Int)
(declare-const now_ms Int)

(declare-const history_ready Bool)
(declare-const has_gap Bool)
(declare-const has_checked Bool)
(declare-const has_departed Bool)
(declare-const gap_at Int)
(declare-const checked_at Int)
(declare-const departed_at Int)

(assert (and (>= gap_at 0)
             (>= checked_at 0)
             (>= departed_at 0)))

(define-fun max_i ((a Int) (b Int)) Int (ite (>= a b) a b))

; SQL expressions from MEMBER_CLEANUP_CANDIDATE_SQL:
;   coalesce(d.cleanup_member_checked_at_ms, -1)
;     < max(coalesce(?5, 0), coalesce(d.departed_at_ms, 0))
(define-fun sql_checked () Int (ite has_checked checked_at (- 1)))
(define-fun sql_gap () Int (ite has_gap gap_at 0))
(define-fun sql_departed () Int (ite has_departed departed_at 0))
(define-fun sql_pending_needs_check () Bool
  (< sql_checked (max_i sql_gap sql_departed)))

(define-fun sql_cleanup_due () Bool
  (and has_cleanup_after (<= cleanup_after_ms now_ms)))

(define-fun sql_selected () Bool
  (and (not is_current)
       (not is_banned)
       (not ever_banned)
       sql_cleanup_due
       (or history_ready sql_pending_needs_check)
       (not has_pending_ban)
       (not has_target_check)))

; Rust CleanupHistory::next_step:
(define-fun rust_has_check_since () Bool (or (not history_ready) has_gap))
(define-fun rust_check_since () Int
  (ite history_ready gap_at (max_i sql_gap sql_departed)))
(define-fun rust_needs_check_member () Bool
  (and rust_has_check_since
       (or (not has_checked) (< checked_at rust_check_since))))

(define-fun step_check_member () Bool rust_needs_check_member)
(define-fun step_wait_for_history () Bool
  (and (not rust_needs_check_member) (not history_ready)))
(define-fun step_check_ban () Bool
  (and (not rust_needs_check_member) history_ready))

; 1. Protected-member exclusion: SQL never selects a current, banned,
;    ever-banned, pending-ban, target-check, missing-deadline, or not-yet-due
;    member (unsat).
(push)
(assert sql_selected)
(assert (or is_current
            is_banned
            ever_banned
            has_pending_ban
            has_target_check
            (not has_cleanup_after)
            (> cleanup_after_ms now_ms)))
(check-sat)
(pop)

; 2. Initial-history safety: while CleanupHistory is Pending, next_step can
;    never reach CheckBan (unsat).
(push)
(assert (not history_ready))
(assert step_check_ban)
(check-sat)
(pop)

; 3. Coverage-gap safety: when history is Ready and a coverage gap exists,
;    a member unchecked at or after gap_at never reaches CheckBan (unsat).
(push)
(assert history_ready)
(assert has_gap)
(assert (or (not has_checked) (< checked_at gap_at)))
(assert step_check_ban)
(check-sat)
(pop)

; 4. Exact SQL/Rust equivalence during Pending history: for all non-negative
;    timestamps, sql_pending_needs_check matches rust_needs_check_member, so
;    SQL never selects a WaitForHistory row and never hides a CheckMember row
;    (unsat).
(push)
(assert (not history_ready))
(assert (not (= sql_pending_needs_check rust_needs_check_member)))
(check-sat)
(pop)

; 5. Counterexample to using coalesce(checked_at, 0) instead of -1 in SQL (sat):
;    When Pending with no gap, no departed_at, and no prior check, Rust needs
;    CheckMember while `0 < max(0, 0)` evaluates to false and hides the row.
(push)
(define-fun buggy_sql_checked () Int (ite has_checked checked_at 0))
(define-fun buggy_sql_pending_needs_check () Bool
  (< buggy_sql_checked (max_i sql_gap sql_departed)))
(assert (not history_ready))
(assert rust_needs_check_member)
(assert (not buggy_sql_pending_needs_check))
(check-sat)
(get-value (has_gap has_departed has_checked))
(pop)

; 6. Candidate-selection defense-in-depth witness for omitting `ever_banned = 0`
;    in MEMBER_CLEANUP_CANDIDATE_SQL (sat):
;    Normal ban-history writes clear `cleanup_after_ms`, and settlement
;    independently checks `MemberRetention::Ordinary` before deleting. For an
;    inconsistent stored row where `ever_banned = 1` still carries a due
;    `cleanup_after_ms`, omitting `ever_banned = 0` in SQL would still select
;    the row and dispatch it to `CheckBan`.
(push)
(define-fun buggy_sql_selected () Bool
  (and (not is_current)
       (not is_banned)
       sql_cleanup_due
       (or history_ready sql_pending_needs_check)
       (not has_pending_ban)
       (not has_target_check)))
(assert ever_banned)
(assert has_cleanup_after)
(assert buggy_sql_selected)
(assert step_check_ban)
(check-sat)
(get-value (ever_banned has_cleanup_after history_ready has_gap cleanup_after_ms now_ms))
(pop)
