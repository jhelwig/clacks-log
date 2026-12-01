# Callsign Lookup Settings Implementation Plan

**Goal.** Make the same callsign lookup settings editable on desktop and web,
with direct lookup available in an unenrolled workspace.

**Architecture.** Add one protected record kind to ordinary record sync and
Conflict Review. Retire covered recovery alternatives in the shared server
pipeline. Move directory provisioning and both editors onto the record in
one coordinated protocol transition.

**Implementation.** Rust 1.99.1, SQLite, PostgreSQL, SQLx, egui, Leptos, and
the existing native credential and server encryption adapters.

**Design.** [Account directory settings](../../accounts.md#client-direct-directory-lookup)
and [synchronization retention](../../synchronization-model.md#64-retiring-covered-recovery-alternatives).

## Constraints

- Use the pre-alpha sync transition policy in [AGENTS.md](../../../AGENTS.md).
  Preserve working data through schema migrations. Use no older-client shim
  or protocol-version bump.
- Use the ordinary record condition, conflict rules, and receipt coverage
  checks. Preserve the first-enrollment restriction for existing log data.
- Keep credentials out of plaintext persisted payloads, review display values,
  and diagnostic output. Use the supported native credential backends.
- Follow the repository's test policy. Add checks for Clacks-owned behavior
  that existing tests do not cover. Native credential checks use disposable
  workspaces and the documented signed macOS bundle when run on macOS.

## Verification focus

- A resolved recovery alternative disappears from full discovery unless some
  other live record needs it as exact support.
- A workspace with a missing key keeps its encrypted data and can still log.
- Offline upgrade preserves the legacy login without asserting a record version.
- Offline desktop Apply changes the actual lookup input before enrollment.
- Different two-sided changes reach normal review, and a reviewed removal
  survives subsequent sync and returned-state recovery.

## 1. Retire covered recovery alternatives

Primary files are `lib/clacks-server/src/store/synchronization.rs`,
`lib/clacks-server/src/store/synchronization/receipt.rs`,
`lib/clacks-server/src/store/discovery.rs`, and
`lib/clacks-server/sql/discovery/retained.sql`. Add the recovery regression
to `lib/clacks-server/src/store/tests/synchronization/recovery.rs`.

- [ ] Exercise a returned divergent accepted value, observe it in full
  discovery as retained support, then accept a resolution that covers it.
  Assert that a subsequent full discovery omits the covered alternative.
  Include an unresolved alternative as a control. Exercise a payload still
  required as exact support to verify it survives removal of the recovery
  reference through the existing support traversal.
- [ ] Reuse `compare_records` against the actual head under the existing
  account write transaction. Retire only recovery references whose version
  is `Before` or `SameVersion` relative to the head. Apply this when a head
  is installed, and avoid retaining an already-covered alternative at the
  recovery write boundary. Keep divergent and unknown versions. Leave payload
  deletion to existing reachability-based reclamation.
- [ ] Apply the same comparison in full discovery before adding retained
  support, covering rows left by earlier installs. Compare using the
  discovery snapshot's lineage and baselines. Leave exact dependency support
  collection intact.
- [ ] Run the focused server recovery scenarios, then the server library suite
  using the disposable database setup in the [server README](../../../lib/clacks-server/README.md).
  Verify the regression fails with the old retention behavior and passes with
  covered recovery references retired.

## 2. Add the protected settings record

Primary files are `lib/clacks-model/src/directory/values.rs`,
`lib/clacks-sync/src/record.rs`, both stores' `payload.rs` and payload
migrations, `lib/clacks-server/src/secrets/directory.rs`,
`lib/clacks-server/src/maintenance/keys/`, and
`lib/clacks-desktop/src/credentials.rs`.

- [ ] Add `DirectorySettings` with selection and two optional complete logins,
  and a stable account-qualified `RecordId::DirectorySettings` with a matching
  `RecordValue`. Reuse the redacted login representation, moving it to the
  model if needed by the record. Keep the per-QSO directory snapshot kind
  distinct. Compare semantic values independently of encryption or key
  rotation. Represent clearing all settings as a live empty record.
- [ ] Add focused PostgreSQL and SQLite migrations and a protected payload
  root on each side. Bind authenticated encryption to the owner and payload
  purpose. Reuse server account-key protection and extend rotation, key
  reference accounting, and reclamation to the new payload root. On desktop
  pass native key access into the store without making it a prerequisite for
  opening the log. Allocate the key durably before first protected write
  and write ciphertext with its record roles in the SQLite transaction.
- [ ] Verify actual store round trips across working, accepted, and review
  roles. Include a wrong-owner payload and a missing-key read of an existing
  payload. Assert the missing-key path leaves ciphertext and roles intact,
  does not create a substitute key, and permits local contact work. Restore
  access to the matching key and verify the same record can be read. Check
  server rotation preserves semantic values and key references.
- [ ] Refresh affected SQLx metadata using the procedures in the
  [client store README](../../../lib/clacks-client-store/README.md) and
  [server README](../../../lib/clacks-server/README.md). Run their focused
  storage and rotation tests.

## 3. Transition web editing and existing installations

Primary files are `lib/clacks-web/src/actions/directory.rs`,
`lib/clacks-server/src/directory.rs`,
`lib/clacks-server/src/store/directory.rs`,
`lib/clacks-server/src/store/synchronization.rs`,
`lib/clacks-desktop/src/directory/credentials.rs`, and
`lib/clacks-client-store/sql/workspace/populated.sql`.

- [ ] Convert existing server settings on first account access using the
  runtime's account key and ordinary server-authored acceptance under the
  account lock. Gate settings reads, writes, and sync discovery on conversion.
  Keep the schema migration command independent of wrapping keys. Preserve
  selection and both saved logins. Make retries recognize an already-migrated
  account and preserve later record edits. Switch web saves to the same
  acceptance path under the account lock and current web authorization.
  Carry the compared version through the web form and preserve explicit
  keep, replace, and remove semantics.
- [ ] Carry forward the existing owner-checked native directory bundle for
  offline lookup until the new record is usable. Keep it outside accepted
  record history. If the user edits it before catch-up, persist the edit
  without fabricating an accepted version or missing provider material.
  Retain the explicit edits in protected storage. When the authoritative
  record arrives, carry forward shared values for untouched fields whose
  values are unavailable in the legacy bundle. Use actual comparison
  evidence and ordinary review for any ambiguity. Retire the legacy copy
  only after the replacement is durable.
- [ ] Permit the singleton settings identity in the first-enrollment
  populated-workspace check. Preserve the log-data check. Exercise an
  unenrolled workspace with saved settings joining an empty account and an
  existing account, and verify a workspace with contacts still follows the
  current enrollment restriction.
- [ ] Extend the existing server and web directory scenarios to verify
  preserved migrated values, web version checks, and independence of
  selection and login edits. Exercise offline desktop upgrade, both with
  and without a subsequent edit, through the actual workspace and sync paths.

## 4. Wire desktop Settings, lookup, and review

Primary files are `lib/clacks-desktop/src/ui/settings.rs`,
`lib/clacks-desktop/src/session/settings.rs`,
`lib/clacks-desktop/src/directory/lookup/runtime.rs`,
`lib/clacks-desktop/src/review/fields/record.rs`,
`lib/clacks-desktop/src/ui/review/`, and
`lib/clacks-client-store/src/read/review.rs`.

- [ ] Add **Callsign lookup** to Settings. Draft against the effective working
  value. Apply through the ordinary guarded local record save and publish the
  committed working value to the existing lookup runtime. Load it separately
  from mandatory workspace opening. Reuse labeled fields, masked password
  input, explicit removal, and the existing Apply feedback. Surface protected
  payload read failures as settings errors.
- [ ] Route the working settings to the shared lookup runtime used by manual
  entry, capture, and bulk lookup. Remove the enrollment requirement from
  selection. Exercise the normal Apply entry point in an unenrolled
  disposable workspace with a provider fixture. Verify success from the
  selected login, offline switching to the other saved login, restart
  persistence, and disabling without clearing either login.
- [ ] Add the settings kind and fields to standard Conflict Review. Copy
  selected login values from the protected comparison source without a text
  round trip. Keep passwords out of display and diagnostic values. Verify a
  local provider switch versus a shared login change reaches ordinary review,
  a stale reviewed basis is rejected, and an accepted removal remains empty
  after the next sync.
- [ ] Exercise the existing desktop sync interruption path for a protected
  payload read error. Verify the exchange does not advance the failed receipt,
  and it can resume with the restored key. Keep the separate workspace
  opening and logging check from Task 2.

## 5. Complete the protocol transition and verify recovery

Primary files are `lib/clacks-sync/src/protocol/directory.rs`,
`lib/clacks-sync/src/protocol/messages.rs`,
`lib/clacks-desktop/src/synchronization/`, and
`lib/clacks-server/src/synchronization/connection.rs`.

- [ ] Remove the separate provisioning request, response, and worker after
  both editors use record sync. Keep the checked local upgrade path from
  Task 3. Remove legacy server storage only once the conversion is durable.
- [ ] Verify full and incremental sync after login removal transfer the
  current empty field. In the existing restore harness under
  `lib/clacks-server/src/store/tests/synchronization/restore/`, verify a
  desktop can return an accepted removal over an older server state. Verify
  a divergent replacement versus removal uses standard recovery review and
  its resolved alternative is retired by Task 1.
- [ ] Update the owning account, desktop, web, and recovery documentation
  to describe the delivered behavior. Document the matching desktop key
  requirement under existing workspace recovery.
- [ ] Run `cargo fmt --all -- --check`,
  `SQLX_OFFLINE=true cargo test -p clacks-client-store --all-targets --locked --offline`,
  `SQLX_OFFLINE=true cargo test -p clacks-server --lib --locked`,
  `SQLX_OFFLINE=true cargo test -p clacks-desktop --locked`, and
  `LEPTOS_OUTPUT_NAME=clacks-web SQLX_OFFLINE=true cargo test -p clacks-web --features ssr --test integration --locked`
  using the crate READMEs' prerequisites. Record the native macOS and
  Windows storage checks separately from the protocol and store suites.
