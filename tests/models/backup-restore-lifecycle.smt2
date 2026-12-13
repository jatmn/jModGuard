(set-logic QF_LIA)
; Formal verification of the destructive restore lifecycle in
; src/backup/engine.rs (apply_restore_to_deployment, apply_archive_contents,
; recover_interrupted_restore_before_open / _on_startup) and the durable
; `meta.restore_fence` barrier armed by the bot job
; (crates/bot/src/backup_control.rs) and the direct API path
; (crates/api/src/web/backups.rs).
;
; Each step is an instant on one timeline. Success path order:
;   arm fence -> confirm fence -> verify pre-restore backup -> write journal
;   -> first destructive write .. last replay write -> bootstrap clears fence
;   -> all post-restore steps done -> clear journal.
; "Clear journal" is the point after which a crash no longer replays: the
; engine marks the journal `finished` (startup only clears the fence and
; removes a finished journal), then clears the fence, then removes it.
; Live content: 0 = original, 1 = partial, 2 = restored archive.

(declare-const arm_ok Bool)
(declare-const t_arm Int)
(declare-const t_check Int)
(declare-const t_verify Int)
(declare-const t_journal Int)
(declare-const t_first Int)
(declare-const t_last Int)
(declare-const t_clear_fence Int)
(declare-const t_done Int)
(declare-const t_clear_journal Int)

(assert (and (< t_arm t_check)
             (< t_check t_verify)
             (< t_verify t_journal)
             (< t_journal t_first)
             (<= t_first t_last)
             (< t_last t_clear_fence)
             (< t_clear_fence t_done)))

; restore_fence is '1' from a successful arm until bootstrap deletes it.
; Scope: the fence is modelled as owned by this restore. Nothing else clears
; it before bootstrap. Restore/export exclusion is per process (`active_job`
; in the API, `active_restore` in the bot); an export in another process that
; resumes mid-restore can still clear it, since the fence carries no owner.
; Items 1-2 hold under that single-owner assumption only.
(define-fun fenced ((t Int)) Bool
  (and arm_ok (<= t_arm t) (< t t_clear_fence)))

; The engine confirms the fence (is_restore_fenced) before any live mutation.
(define-fun engine_confirms () Bool (fenced t_check))

; A receipt-gated writer in another process (mutation receipts and the lease
; CAS both read `restore_fence`) lands its write only while unfenced.
(declare-const t_write Int)
(define-fun lands ((t Int)) Bool (not (fenced t)))
(define-fun mid_replay ((t Int)) Bool (and (<= t_first t) (<= t t_last)))

; 1. With the engine's fence check, no outside write lands between the first
;    and last replay write (unsat).
(push)
(assert engine_confirms)
(assert (mid_replay t_write))
(assert (lands t_write))
(check-sat)
(pop)

; 2. Counterexample when the arm fails and the failure is ignored (sat): the
;    callers discard set_restore_fence errors, so without the engine check a
;    replay can run with an outside writer mixing rows into it.
(push)
(assert (not arm_ok))
(assert (mid_replay t_write))
(assert (lands t_write))
(check-sat)
(get-value (arm_ok t_first t_write t_last))
(pop)

; Crash consistency. A crash at `t_crash` stops the process. On the next start
; a present journal makes recovery replay the verified pre-restore backup
; (original content) or fail startup closed; it never serves live content.
; Without a journal the process serves whatever is live.
(declare-const t_crash Int)
(define-fun content_at ((t Int)) Int
  (ite (< t t_first) 0 (ite (< t t_done) 1 2)))
(define-fun journal_at ((t Int) (cleared Int)) Bool
  (and (<= t_journal t) (< t cleared)))
(define-fun serves_partial ((cleared Int)) Bool
  (and (not (journal_at t_crash cleared))
       (= (content_at t_crash) 1)))

; 3. Clearing the journal only after every post-restore step means a restart
;    never serves partial content (unsat).
(push)
(assert (> t_clear_journal t_done))
(assert (serves_partial t_clear_journal))
(check-sat)
(pop)

; 4. Counterexample to clearing the journal before the post-restore steps
;    finish (sat): a crash in between restarts on partial content.
(push)
(assert (and (> t_clear_journal t_last) (< t_clear_journal t_done)))
(assert (serves_partial t_clear_journal))
(check-sat)
(get-value (t_first t_last t_clear_journal t_crash t_done))
(pop)

; 5. Rollback (unsat). A failure at `t_fail` after the first destructive write
;    replays the pre-restore backup, which ends at `t_rb_done` with original
;    content. On success the journal is cleared after that; when the rollback
;    fails the journal is rewritten (tmp file + rename, never absent) with
;    status recovery_required and kept. A crash anywhere still never serves
;    partial content.
(push)
(declare-const t_fail Int)
(declare-const t_rb_done Int)
(declare-const rb_ok Bool)
(declare-const t_rb_clear Int)
(assert (and (<= t_first t_fail) (< t_fail t_done) (< t_fail t_rb_done)))
(assert (=> rb_ok (> t_rb_clear t_rb_done)))
(define-fun rb_content ((t Int)) Int
  (ite (< t t_first) 0 (ite (and rb_ok (>= t t_rb_done)) 0 1)))
(define-fun rb_journal ((t Int)) Bool
  (and (<= t_journal t) (or (not rb_ok) (< t t_rb_clear))))
(assert (not (rb_journal t_crash)))
(assert (= (rb_content t_crash) 1))
(check-sat)
(pop)

; Rollback fence. Bootstrap (t_clear_fence) deletes restore_fence before the
; audit merge and guild store migration, so a failure at t_fail can come
; after the fence is gone. The engine re-arms the fence at t_rearm, before
; any rollback write, and replays the pre-restore backup in
; [t_rb_first, t_rb_last] only when that re-arm succeeded; otherwise it keeps
; the journal as recovery_required and replays nothing (startup recovery
; replays before any writer starts). Replay keeps the live restore_fence row,
; so once armed it stays armed through the rollback writes.
(declare-const t_fail_rb Int)
(declare-const t_rearm Int)
(declare-const rearm_ok Bool)
(declare-const t_rb_first Int)
(declare-const t_rb_last Int)
(declare-const t_rb_write Int)
(assert (and (<= t_first t_fail_rb)
             (< t_fail_rb t_rearm)
             (< t_rearm t_rb_first)
             (<= t_rb_first t_rb_last)))
(define-fun rb_fenced ((t Int) (rearm Bool)) Bool
  (or (fenced t) (and rearm (<= t_rearm t))))
(define-fun mid_rollback ((t Int)) Bool
  (and (<= t_rb_first t) (<= t t_rb_last)))

; 6. Any rollback replay runs fenced (unsat): it happens only after a
;    successful re-arm, so no outside write lands during it, even when the
;    failure came after bootstrap cleared the fence.
(push)
(define-fun replays () Bool rearm_ok)
(assert replays)
(assert (mid_rollback t_rb_write))
(assert (not (rb_fenced t_rb_write rearm_ok)))
(check-sat)
(pop)

; 7. Counterexample without the re-arm (sat): a failure after bootstrap
;    starts the rollback replay with the fence already deleted, and an
;    outside write lands in it.
(push)
(assert (> t_fail_rb t_clear_fence))
(assert (mid_rollback t_rb_write))
(assert (not (rb_fenced t_rb_write false)))
(check-sat)
(get-value (t_clear_fence t_fail_rb t_rb_first t_rb_write))
(pop)

; Writer generation and guild epoch across a restore. Replay keeps the live
; core meta rows `active_bot_generation`, `active_bot_lease` and
; `restore_fence` (PRESERVED_CORE_META_KEYS in src/backup/sql.rs) and skips
; archived `guild_writer_epoch` rows; afterwards the store is stamped with the
; core's live generation. A guild commit needs epoch == the generation it
; captured at checkout. The archive's values are unconstrained. Work from the
; live generation itself was drained before the fence went up (bot pause +
; drain); this part covers a writer from an older generation, g_old < g_live
; (each fresh claim_active_bot writes the stored generation + 1).
(declare-const g_live Int)
(declare-const g_old Int)
(declare-const archived_gen Int)
(declare-const archived_epoch Int)
(assert (and (>= g_old 1) (> g_live g_old)))
(define-fun commit_ok ((epoch Int) (generation Int)) Bool (= epoch generation))
; preserve_gen / skip_epoch are the two replay rules; the stamp writes the
; generation the core holds after replay.
(define-fun gen_after ((preserve_gen Bool)) Int
  (ite preserve_gen g_live archived_gen))
(define-fun epoch_after ((preserve_gen Bool) (skip_epoch Bool)) Int
  (ite skip_epoch (gen_after preserve_gen) archived_epoch))

; 8. After restore an older-generation writer can neither commit nor match
;    the lease CAS (unsat).
(push)
(assert (or (commit_ok (epoch_after true true) g_old)
            (= (gen_after true) g_old)))
(check-sat)
(pop)

; 9. Counterexample to replaying the archived epoch (sat): an archive taken
;    under the old generation rewinds the epoch and readmits that writer.
(push)
(assert (commit_ok (epoch_after true false) g_old))
(check-sat)
(get-value (g_live g_old archived_epoch))
(pop)

; 10. Counterexample to replaying the archived generation (sat): the core goes
;    back to the archive's generation, the stamp follows it, and the old
;    writer's generation matches again.
(push)
(assert (commit_ok (epoch_after false true) g_old))
(assert (= (gen_after false) g_old))
(check-sat)
(get-value (g_live g_old archived_gen))
(pop)
