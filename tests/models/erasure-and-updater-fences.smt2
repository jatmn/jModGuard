(set-logic QF_LIA)
; Formal verification of updater signature verification
; (crates/updater/src/signature.rs::verify_manifest_signature) and directory-side
; tenant erasure fencing (src/db/tenant_lifecycle.rs::advance_erasure_core_step,
; src/db/guild_stores.rs::clear_erased_placement_conn).

; --- Part A: Updater manifest signature verification ---
(declare-const envelope_valid Bool)
(declare-const payload_type_ok Bool)
(declare-const single_sig Bool)
(declare-const key_trusted Bool)
(declare-const crypto_sig_ok Bool)
(declare-const sig_type_ok Bool)
(declare-const component_match Bool)
(declare-const digest_matches_claim Bool)
(declare-const digest_matches_bytes Bool)
(declare-const not_after_present_valid Bool)
(declare-const enforce_expiry Bool)
(declare-const now_s Int)
(declare-const not_after_s Int)

(define-fun sig_base_checks () Bool
  (and envelope_valid
       payload_type_ok
       single_sig
       key_trusted
       crypto_sig_ok
       sig_type_ok
       component_match
       digest_matches_claim
       digest_matches_bytes
       not_after_present_valid))

(define-fun sig_accepted () Bool
  (and sig_base_checks
       (or (not enforce_expiry) (< now_s not_after_s))))

; --- Part B: Tenant directory erasure and placement fencing ---
(declare-const guild_write_fenced Bool)
(declare-const job_row_matches_5tuple Bool)
(declare-const active_enrollment_exists Bool)
(declare-const placement_exists Bool)
(declare-const job_store_id Int)
(declare-const current_store_id Int)
(declare-const job_placement_rev Int)
(declare-const current_placement_rev Int)

; clear_erased_placement_conn enforces placement identity twice inside one
; primary write transaction:
;   1. Rust precheck: `ensure!(&current == expected, GuildWriteFenced)`
;   2. SQL predicate: `DELETE ... WHERE guild_id=?1 AND store_id=?2 AND revision=?3`
(define-fun rust_placement_precheck () Bool
  (and placement_exists
       (= job_store_id current_store_id)
       (= job_placement_rev current_placement_rev)))

(define-fun sql_delete_matches_identity () Bool
  (and placement_exists
       (= job_store_id current_store_id)
       (= job_placement_rev current_placement_rev)))

(define-fun directory_wiped () Bool
  (and (not guild_write_fenced)
       job_row_matches_5tuple
       (not active_enrollment_exists)))

(define-fun placement_deleted () Bool
  (and (not guild_write_fenced)
       job_row_matches_5tuple
       rust_placement_precheck
       sql_delete_matches_identity))

(define-fun placement_fenced_err () Bool
  (and (not guild_write_fenced)
       job_row_matches_5tuple
       placement_exists
       (not rust_placement_precheck)))

; 1. SignatureExpiry::Enforce never accepts a signature at or past not_after
;    (unsat).
(push)
(assert enforce_expiry)
(assert (>= now_s not_after_s))
(assert sig_accepted)
(check-sat)
(pop)

; 2. Counterexample to using `now <= not_after` instead of strict `<` (sat):
;    At the exact boundary `now_s == not_after_s`, an inclusive check accepts a
;    signature that production `now < expires` rejects.
(push)
(define-fun buggy_sig_accepted () Bool
  (and sig_base_checks
       (or (not enforce_expiry) (<= now_s not_after_s))))
(assert enforce_expiry)
(assert buggy_sig_accepted)
(assert (not sig_accepted))
(check-sat)
(get-value (now_s not_after_s))
(pop)

; 3. SignatureExpiry::AllowExpired never weakens key trust, cryptographic
;    verification, component binding, digest binding, or not-after presence
;    (unsat).
(push)
(assert (not enforce_expiry))
(assert sig_accepted)
(assert (not sig_base_checks))
(check-sat)
(pop)

; 4. Rejoined-guild directory protection: an active replacement enrollment, a
;    guild write fence, or a mismatched job 5-tuple always prevents directory
;    wipe (unsat).
(push)
(assert (or active_enrollment_exists
            guild_write_fenced
            (not job_row_matches_5tuple)))
(assert directory_wiped)
(check-sat)
(pop)

; 5. Placement fencing: a stale erasure job targeting a superseded store or
;    revision never deletes the live replacement placement, and when unfenced
;    with a live matching job row it always raises GuildWriteFenced (unsat).
(push)
(assert (not guild_write_fenced))
(assert job_row_matches_5tuple)
(assert placement_exists)
(assert (or (not (= job_store_id current_store_id))
            (not (= job_placement_rev current_placement_rev))))
(assert (or placement_deleted (not placement_fenced_err)))
(check-sat)
(pop)

; 6. Defense-in-depth proof: a guild-ID-only DELETE sitting behind the Rust
;    `&current == expected` precheck in the same write transaction still cannot
;    delete a superseded replacement placement (unsat).
(push)
(define-fun guild_only_delete_with_rust_precheck () Bool
  (and (not guild_write_fenced)
       job_row_matches_5tuple
       rust_placement_precheck
       placement_exists))
(assert (or (not (= job_store_id current_store_id))
            (not (= job_placement_rev current_placement_rev))))
(assert guild_only_delete_with_rust_precheck)
(check-sat)
(pop)

; 7. Counterexample to removing BOTH the Rust `&current == expected` precheck
;    AND the SQL `store_id`/`revision` identity predicates (sat): a stale
;    erasure job deleting by `guild_id` alone can wipe a rejoined guild's live
;    replacement placement.
(push)
(define-fun unguarded_guild_only_delete () Bool
  (and (not guild_write_fenced)
       job_row_matches_5tuple
       placement_exists))
(assert (not (= job_placement_rev current_placement_rev)))
(assert unguarded_guild_only_delete)
(assert (not placement_deleted))
(check-sat)
(get-value (job_store_id current_store_id job_placement_rev current_placement_rev))
(pop)
