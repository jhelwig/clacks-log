//! Stable workspace-local name of the protected directory value.

use crate::{local_state, store::ClientStore};
use sqlx::SqliteConnection;

/// Local locator only; configuration and credentials are stored together natively.
const KEY: &str = "directory.entry";

/// Matching entry reference whose working value is settled and can be retired.
const CONSUMED_EDIT: &str = "directory.consumed_edit";

/// Locate this workspace's protected directory entry, allocating its fixed name once.
///
/// Persist the name before native access so a failed write can retry at the same
/// location. Reauthorization and credential updates leave the name unchanged;
/// different workspaces remain independent even when enrolled in the same account.
pub async fn reference(store: &ClientStore) -> anyhow::Result<String> {
    let mut transaction = store.write().await?;
    let reference = match local_state::get_in(&mut transaction, KEY).await? {
        Some(reference) if !reference.is_empty() => reference,
        _ => {
            let reference = ulid::Ulid::generate().to_string();
            local_state::set_in(&mut transaction, KEY, &reference).await?;
            reference
        }
    };
    transaction.commit().await?;
    Ok(reference)
}

/// Read the retained legacy native entry reference without allocating one.
pub async fn existing_reference(store: &ClientStore) -> anyhow::Result<Option<String>> {
    let mut transaction = store.pool.begin().await?;
    let reference = local_state::get_in(&mut transaction, KEY).await?;
    transaction.commit().await?;
    Ok(reference.filter(|reference| !reference.is_empty()))
}

/// Report whether this exact legacy entry is ready for native cleanup.
/// A consumed entry has no remaining authoritative working values.
pub async fn edit_consumed(store: &ClientStore, reference: &str) -> anyhow::Result<bool> {
    let mut transaction = store.pool.begin().await?;
    let consumed = edit_consumed_in(&mut transaction, reference).await?;
    transaction.commit().await?;
    Ok(consumed)
}

/// Check whether the supplied nonempty reference still names the legacy entry.
pub(super) async fn matches_in(
    connection: &mut SqliteConnection,
    reference: &str,
) -> anyhow::Result<bool> {
    Ok(!reference.is_empty()
        && local_state::get_in(connection, KEY).await?.as_deref() == Some(reference))
}

/// Look up the retirement marker inside the caller’s transaction.
pub(super) async fn edit_consumed_in(
    connection: &mut SqliteConnection,
    reference: &str,
) -> anyhow::Result<bool> {
    Ok(!reference.is_empty()
        && local_state::get_in(connection, CONSUMED_EDIT)
            .await?
            .as_deref()
            == Some(reference))
}

/// Record in the caller’s transaction that the legacy entry is ready for cleanup.
pub(super) async fn consume_edit_in(
    connection: &mut SqliteConnection,
    reference: &str,
) -> anyhow::Result<()> {
    local_state::set_in(connection, CONSUMED_EDIT, reference).await
}

/// Clear the legacy entry reference after the matching native entry has been retired.
pub async fn retire_reference(store: &ClientStore, expected: &str) -> anyhow::Result<()> {
    let mut transaction = store.write().await?;
    if matches_in(&mut transaction, expected).await? {
        local_state::set_in(&mut transaction, KEY, "").await?;
        local_state::set_in(&mut transaction, CONSUMED_EDIT, "").await?;
    }
    transaction.commit().await?;
    Ok(())
}

/// Mark an installation ready for retryable native cleanup after shared settings are available.
pub async fn mark_consumed(store: &ClientStore, expected: &str) -> anyhow::Result<()> {
    let mut transaction = store.write().await?;
    if matches_in(&mut transaction, expected).await? {
        consume_edit_in(&mut transaction, expected).await?;
    }
    transaction.commit().await?;
    Ok(())
}
