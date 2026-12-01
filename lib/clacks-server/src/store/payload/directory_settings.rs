//! Account-key protection for immutable directory settings payloads.

use crate::secrets::{
    directory,
    envelope::DirectoryEnvelope,
    keys::{self, WrappingKeys},
};
use anyhow::Context;
use clacks_model::{directory::values::DirectorySettings, ids::AccountId};
use sqlx::PgConnection;

/// Protect settings under the active account key in the caller's write transaction.
pub(super) async fn insert(
    connection: &mut PgConnection,
    account: AccountId,
    payload: i64,
    value: &DirectorySettings,
    wrapping: Option<&WrappingKeys>,
) -> anyhow::Result<()> {
    let wrapping = wrapping.context("directory settings require runtime wrapping keys")?;
    let key = keys::active_in(connection, wrapping, account).await?;
    let envelope = directory::seal_settings(&key, account, payload, value)?.encode();
    sqlx::query_file!(
        "sql/persistence/directory_settings/insert.sql",
        payload,
        account.to_string(),
        envelope
    )
    .execute(connection)
    .await?;
    Ok(())
}

/// Restore one protected value under the independently expected account and payload.
pub(super) async fn load(
    connection: &mut PgConnection,
    account: AccountId,
    payload: i64,
    wrapping: Option<&WrappingKeys>,
) -> anyhow::Result<DirectorySettings> {
    let wrapping = wrapping.context("directory settings require runtime wrapping keys")?;
    let row = sqlx::query_file!(
        "sql/persistence/directory_settings/select.sql",
        payload,
        account.to_string()
    )
    .fetch_one(&mut *connection)
    .await?;
    let envelope = DirectoryEnvelope::parse(&row.encrypted_envelope)?;
    let key = keys::load_version(connection, wrapping, account, envelope.key_version()).await?;
    directory::open_settings(&key, account, payload, &envelope)
}
