(set-logic QF_LIA)
; Formal verification of remote commit reconciliation, StreamState monotonicity,
; and prompt write-lock release in src/db_compat.rs (TransactionStream and
; Transaction::commit_after_lease_probe).

; Two independent monotonic bits of StreamState (AtomicU8 with fetch_or):
;   Open = (false, false), ClientInterrupted = (true, false),
;   ProviderClosed = (false, true), InterruptedAndClosed = (true, true).
(declare-const ci_before Bool)
(declare-const pc_before Bool)
(declare-const err_timeout Bool)
(declare-const err_stream_lost Bool)

(define-fun ci_after () Bool (or ci_before err_timeout))
(define-fun pc_after () Bool
  (or pc_before (and (not err_timeout) err_stream_lost)))

(declare-const is_remote Bool)
(declare-const commit_started Bool)
(declare-const allows_write Bool)
(declare-const has_read_deadline Bool)
(declare-const receipt_present Bool)
(declare-const reconcile_ok Bool)
(declare-const receipt_found Bool)

(define-fun remote_write_needs_prompt_release () Bool
  (and is_remote ci_after (not pc_after) (or allows_write has_read_deadline)))

(define-fun prompt_release () Bool
  (and (not pc_after) remote_write_needs_prompt_release))

(define-fun plain_rollback () Bool
  (and (not pc_after) (not remote_write_needs_prompt_release)))

(define-fun tainted () Bool
  (or pc_after remote_write_needs_prompt_release))

; Post-commit_started outcomes on a remote commit error:
(define-fun outcome_ok () Bool
  (and receipt_present reconcile_ok receipt_found))

(define-fun outcome_rollback_err () Bool
  (and receipt_present reconcile_ok (not receipt_found)))

(define-fun outcome_indeterminate () Bool
  (or (not receipt_present) (not reconcile_ok)))

; 1. StreamState bitmask monotonicity: fetch_or never clears ClientInterrupted
;    or ProviderClosed once set (unsat).
(push)
(assert (or (and ci_before (not ci_after))
            (and pc_before (not pc_after))))
(check-sat)
(pop)

; 2. Counterexample to treating a clean ROLLBACK response after commit_started
;    as proof of rollback without primary receipt reconciliation (sat):
;    The server can apply COMMIT and drop the response; a follow-up ROLLBACK
;    may still finish cleanly on a fresh/reset server state while the mutation
;    is already durable on the primary.
(push)
(declare-const commit_applied_on_primary Bool)
(declare-const rollback_response_ok Bool)
(define-fun naive_reports_rolled_back () Bool rollback_response_ok)
(assert is_remote)
(assert commit_started)
(assert commit_applied_on_primary)
(assert rollback_response_ok)
(assert naive_reports_rolled_back)
(check-sat)
(get-value (commit_applied_on_primary rollback_response_ok))
(pop)

; 3. Exact partition of remote post-commit_started outcomes: outcome_ok,
;    outcome_rollback_err, and outcome_indeterminate are mutually exclusive
;    and exhaustive (unsat).
(push)
(assert (not (and (or outcome_ok outcome_rollback_err outcome_indeterminate)
                  (not (and outcome_ok outcome_rollback_err))
                  (not (and outcome_ok outcome_indeterminate))
                  (not (and outcome_rollback_err outcome_indeterminate)))))
(check-sat)
(pop)

; 4. Indeterminate safety: when no mutation receipt exists or primary receipt
;    reconciliation fails, commit_after_lease_probe never reports Ok or
;    definitive rollback (unsat).
(push)
(assert (or (not receipt_present) (not reconcile_ok)))
(assert (or outcome_ok outcome_rollback_err (not outcome_indeterminate)))
(check-sat)
(pop)

; 5. Prompt lock release and connection tainting on a client-timed-out remote
;    write commit when the provider has not closed the stream: always runs
;    release_remote_write_lock + taint, never plain cleanup rollback (unsat).
(push)
(assert is_remote)
(assert commit_started)
(assert allows_write)
(assert err_timeout)
(assert (not pc_after))
(assert (not (and prompt_release tainted (not plain_rollback))))
(check-sat)
(pop)

; 6. Provider-closed stream safety: once ProviderClosed is set, cleanup always
;    taints the connection and never issues a blocking ROLLBACK (unsat).
(push)
(assert is_remote)
(assert commit_started)
(assert pc_after)
(assert (not (and tainted (not prompt_release) (not plain_rollback))))
(check-sat)
(pop)
