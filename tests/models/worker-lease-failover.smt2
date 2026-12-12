(set-logic QF_LIA)
; Formal verification of active-bot writer-lease failover:
; claim_active_bot / renew_active_bot / release_active_bot and
; ACTIVE_BOT_LEASE_CAS in src/db/bootstrap.rs and src/db_compat.rs,
; reject_active_bot_lease (the commit-time re-read), the local authority
; window in crates/bot/src/activation.rs (note_authority), and the guild
; writer epoch in GuildDataStore::raise_writer_epoch (src/db/guild_data.rs).
;
; Time is integer milliseconds of one real timeline. Each host reads a wall
; clock offset from it by a fixed skew. A process acts only before its local
; deadline, which runs on its monotonic clock (real time here).

(declare-const ttl Int)
(declare-const margin Int)
(declare-const skew_a Int)
(declare-const skew_b Int)

; Owner A renews: `requested_at` is captured, then the wall clock is read
; for `now_ms` (Activation::now_ms runs inside the claim future).
(declare-const req_a Int)
(declare-const wall_read_a Int)
(declare-const prev_expiry Int)

; Owner B reads its wall clock for the claim at real time `claim_b`, then acts
; at or after that instant.
(declare-const claim_b Int)

(assert (and (> margin 0)
             (> ttl margin)
             (>= wall_read_a req_a)))

(define-fun max_i ((x Int) (y Int)) Int (ite (>= x y) x y))
(define-fun abs_i ((x Int)) Int (ite (>= x 0) x (- x)))

; Hosts disagree by at most the safety margin (LEASE_SAFETY_MARGIN).
(define-fun skew_bounded () Bool (<= (abs_i (- skew_a skew_b)) margin))

; ACTIVE_BOT_LEASE_CAS keeps the later expiry:
;   value = owner || max(stored expiry, now_ms + TTL).
(define-fun cas_expiry ((stored Int) (now_ms Int)) Int
  (max_i stored (+ now_ms ttl)))

(define-fun wall_a () Int (+ wall_read_a skew_a))
(define-fun wall_b () Int (+ claim_b skew_b))
(define-fun stored_expiry () Int (cas_expiry prev_expiry wall_a))

; note_authority: deadline = requested_at + (ttl - margin).
(define-fun deadline_a () Int (- (+ req_a ttl) margin))

; lease_blocks: a foreign row blocks a claim while `expires > now_ms`.
(define-fun b_claims ((expiry Int)) Bool (<= expiry wall_b))

; 1. Failover never overlaps authority: with skew within the margin, B's claim
;    succeeds only after A's local deadline has passed, so no real instant has
;    A acting (t < deadline_a) and B acting (t >= claim_b) (unsat).
(push)
(assert skew_bounded)
(assert (b_claims stored_expiry))
(assert (< claim_b deadline_a))
(check-sat)
(pop)

; 2. Counterexample when skew exceeds the safety margin (sat): B's clock runs
;    ahead far enough to claim while A still acts inside its local window.
(push)
(assert (> (- skew_b skew_a) margin))
(assert (b_claims stored_expiry))
(assert (< claim_b deadline_a))
(check-sat)
(get-value (ttl margin skew_a skew_b req_a wall_read_a claim_b))
(pop)

; 3. Counterexample to timing the window from completion instead of
;    `requested_at` (sat): a slow round trip that returns at `done_a` would
;    stretch A's deadline past the stored expiry even with zero skew.
(push)
(declare-const done_a Int)
(assert (>= done_a wall_read_a))
(assert (= skew_a skew_b))
(assert (b_claims stored_expiry))
(assert (< claim_b (- (+ done_a ttl) margin)))
(check-sat)
(get-value (ttl margin req_a wall_read_a done_a claim_b))
(pop)

; 4. A delayed renewal cannot shorten the lease (unsat). A renewal that timed
;    out on the client may still land after a newer one. Renewal 1 reads the
;    clock first; renewal 2 lands first and sets A's current deadline; then
;    renewal 1 lands. With the CAS max, B still cannot claim before A's
;    deadline from renewal 2.
(declare-const req_1 Int)
(declare-const read_1 Int)
(declare-const req_2 Int)
(declare-const read_2 Int)
(assert (and (>= read_1 req_1) (> req_2 read_1) (>= read_2 req_2)))
(define-fun after_both_max () Int
  (cas_expiry (cas_expiry prev_expiry (+ read_2 skew_a)) (+ read_1 skew_a)))
(define-fun deadline_2 () Int (- (+ req_2 ttl) margin))
(push)
(assert skew_bounded)
(assert (b_claims after_both_max))
(assert (< claim_b deadline_2))
(check-sat)
(pop)

; 5. Counterexample to a plain overwrite (sat): without the max, the late
;    renewal 1 rewinds the expiry and B claims inside A's renewal-2 window.
(push)
(assert skew_bounded)
(assert (b_claims (+ (+ read_1 skew_a) ttl)))
(assert (< claim_b deadline_2))
(check-sat)
(get-value (ttl margin req_1 read_1 req_2 read_2 claim_b))
(pop)

; 6. Commit fence and claim agree at the boundary (unsat). On one row
;    `owner=A expiry=E`, at one wall instant `w`, B's claim is not blocked
;    (`E <= w`) while A's commit re-read passes (`E > w`): never both.
(push)
(declare-const row_expiry Int)
(declare-const w Int)
(define-fun commit_passes_for_a () Bool (> row_expiry w))
(define-fun claim_free_for_b () Bool (<= row_expiry w))
(assert commit_passes_for_a)
(assert claim_free_for_b)
(check-sat)
(pop)

; 7. A displaced owner's renewal never matches again (unsat). A fresh claim
;    (row absent, expired, or foreign) writes generation stored + 1; renewals
;    and releases keep it, and restores preserve the live value, so the
;    stored generation never falls. The CAS needs the armed generation.
(push)
(declare-const gen_a Int)
(declare-const gen_before_b Int)
(declare-const gen_now Int)
(assert (>= gen_a 1))
(assert (>= gen_before_b gen_a))
(define-fun gen_b () Int (+ gen_before_b 1))
(assert (>= gen_now gen_b))
(assert (= gen_now gen_a))
(check-sat)
(pop)

; Guild writer epoch: raise_writer_epoch leaves a higher stored epoch in place
; (and reports a lost lease); a guild commit needs epoch == the generation
; captured at checkout. Store events are serialized by the guild writer lock.
(define-fun raise_epoch ((stored Int) (generation Int)) Int
  (ite (> generation stored) generation stored))
(declare-const g_old Int)
(declare-const g_new Int)
(declare-const epoch_0 Int)
(assert (and (>= g_old 1) (> g_new g_old) (>= epoch_0 0) (<= epoch_0 g_old)))

; 8. No stale guild write after the replacement writes (unsat). The old owner
;    raised to g_old; the replacement raised to g_new and committed; then the
;    old owner's deferred epoch retry ran again before its stale commit.
(push)
(define-fun epoch_after_old () Int (raise_epoch epoch_0 g_old))
(define-fun epoch_after_new () Int (raise_epoch epoch_after_old g_new))
(define-fun epoch_after_retry () Int (raise_epoch epoch_after_new g_old))
(assert (= epoch_after_new g_new))
(assert (= epoch_after_retry g_old))
(check-sat)
(pop)

; 9. Counterexample to an unconditional upsert (sat): the deferred retry
;    rewinds the epoch, and the old generation commits after the replacement.
(push)
(define-fun upsert ((stored Int) (generation Int)) Int generation)
(define-fun epoch_new () Int (upsert (upsert epoch_0 g_old) g_new))
(define-fun epoch_retry () Int (upsert epoch_new g_old))
(assert (= epoch_new g_new))
(assert (= epoch_retry g_old))
(check-sat)
(get-value (g_old g_new epoch_0))
(pop)

; 10. Release removes only its own row (unsat). release_active_bot deletes
;     `active_bot_lease` only when the row starts with "{instance} ". After B
;     claimed, the old owner's exit release leaves B's row in place.
(push)
(declare-const owner_row Int)
(declare-const released_by Int)
(declare-const row_after Int)
(define-fun none () Int 0)
(assert (and (> owner_row 0) (> released_by 0) (distinct owner_row released_by)))
(assert (= row_after (ite (= owner_row released_by) none owner_row)))
(assert (= row_after none))
(check-sat)
(pop)

; 11. Graceful handoff does not wait for the TTL (sat). After a release the row
;     is absent, so a replacement claims at once, before the old expiry; after a
;     crash the row stays and item 1 holds until that expiry.
(push)
(declare-const released Bool)
(declare-const old_expiry Int)
(declare-const claim_at Int)
(define-fun claimable ((now_ms Int)) Bool (or released (<= old_expiry now_ms)))
(assert released)
(assert (< claim_at old_expiry))
(assert (claimable claim_at))
(check-sat)
(pop)
