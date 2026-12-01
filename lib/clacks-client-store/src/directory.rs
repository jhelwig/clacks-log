//! Workspace-local protected-entry locator and contact-associated snapshot operations.

pub mod installation;

pub mod snapshots;

use clacks_model::directory::values::DirectorySettings;
use clacks_sync::{
    client::ClientRecord,
    record::{RecordId, RecordKey, RecordState, RecordValue},
};

use crate::{
    save::{self, SaveOutcome},
    store::ClientStore,
};

/// Identify the shared directory settings record for the workspace’s account.
fn settings_key(store: &ClientStore) -> RecordKey {
    RecordKey {
        account: store.account_id(),
        id: RecordId::DirectorySettings,
    }
}

/// Read the exact saved settings record and its comparison basis, if present.
pub async fn load_settings(store: &ClientStore) -> anyhow::Result<Option<ClientRecord>> {
    save::load(store, settings_key(store)).await
}

/// Save the directory settings against the record originally shown in the editor.
pub async fn save_settings(
    store: &ClientStore,
    expected: Option<&ClientRecord>,
    settings: DirectorySettings,
) -> anyhow::Result<SaveOutcome> {
    save::save(
        store,
        settings_key(store),
        expected,
        RecordState::Live(RecordValue::DirectorySettings(Box::new(settings))),
    )
    .await
}

/// Preserve an offline legacy edit and commit consumption of the exact native entry.
///
/// A complete legacy original equal to the accepted settings supports an ordinary
/// pending edit. Other edits against accepted settings retain a comparison.
/// With no record, a completed checkpoint establishes shared absence for creation.
pub async fn save_migrated_settings(
    store: &ClientStore,
    reference: &str,
    expected: Option<&ClientRecord>,
    settings: DirectorySettings,
    known_original: Option<&DirectorySettings>,
) -> anyhow::Result<SaveOutcome> {
    let key = settings_key(store);
    anyhow::ensure!(
        expected.is_none_or(|record| record.key() == key),
        "invalid directory settings comparison"
    );
    let working = RecordState::Live(RecordValue::DirectorySettings(Box::new(settings)));
    working.validate(key)?;
    store
        .key_access
        .scope(async {
            let mut transaction = store.write().await?;
            let current = crate::metadata::client::load(&mut transaction, key).await?;
            if !installation::matches_in(&mut transaction, reference).await? {
                return Ok(SaveOutcome::Stale { current });
            }
            if installation::edit_consumed_in(&mut transaction, reference).await? {
                return Ok(match current {
                    Some(current) => SaveOutcome::Unchanged(current),
                    None => SaveOutcome::Stale { current: None },
                });
            }
            if current.as_ref() != expected {
                return Ok(SaveOutcome::Stale { current });
            }
            let outcome = match current {
                Some(current) => {
                    compare_migrated_settings(&mut transaction, current, working, known_original)
                        .await?
                }
                None => {
                    anyhow::ensure!(
                        crate::metadata::lineage::current_checkpoint(&mut transaction, key.account)
                            .await?
                            .is_some(),
                        "the first completed receipt is required to migrate directory settings"
                    );
                    save::save_in(&mut transaction, key, None, working).await?
                }
            };
            installation::consume_edit_in(&mut transaction, reference).await?;
            transaction.commit().await?;
            Ok(outcome)
        })
        .await
}

/// Settle a legacy edit against a known accepted value or retain it for Conflict Review.
async fn compare_migrated_settings(
    connection: &mut sqlx::SqliteConnection,
    current: ClientRecord,
    working: RecordState,
    known_original: Option<&DirectorySettings>,
) -> anyhow::Result<SaveOutcome> {
    use clacks_sync::{
        client::{OriginalBasis, PendingRecord, ReviewInput, ReviewReason},
        error::UnknownReason,
        record::Observation,
    };

    let key = current.key();
    let Observation::Accepted(shared) = current.latest() else {
        anyhow::bail!("migrated directory settings require accepted shared values");
    };
    if current.working_state() == Some(&working) {
        return Ok(SaveOutcome::Unchanged(current));
    }
    anyhow::ensure!(
        current.pending().is_none(),
        "directory settings already have a pending edit"
    );
    if let Some(original) = known_original
        && let RecordState::Live(RecordValue::DirectorySettings(shared)) = shared.state()
        && shared.as_ref() == original
    {
        return save::save_in(connection, key, Some(&current), working).await;
    }
    let original = OriginalBasis::Unavailable {
        key,
        reason: UnknownReason::MissingOriginal,
    };
    let review = ReviewInput {
        original: original.clone(),
        local: working.clone(),
        shared: Observation::Accepted(shared.clone()),
        reason: ReviewReason::MissingOriginal,
        retained: current.retained().to_vec(),
    };
    let mut fields = current.into_fields();
    fields.pending = Some(PendingRecord {
        key,
        original,
        working,
        prepared: None,
        witness: None,
    });
    let record = ClientRecord::try_from(fields)?;
    crate::metadata::client::store(connection, &record).await?;
    crate::metadata::review::store(connection, key, Some(&review)).await?;
    Ok(SaveOutcome::Saved(record))
}
