//! Account-locked conversion and accepted settings edits.

use super::{
    AccountStore,
    identities::IdentityError,
    metadata::account,
    rows::directory::{ConfigurationRow, MaterialRow},
    synchronization::{self, context},
};
use crate::{
    auth::principal::Principal,
    directory::{
        CredentialChange, CredentialInputError, DirectorySetup, DirectoryUpdate,
        DirectoryUpdateOutcome,
    },
    secrets::{
        directory::{self as protected, DirectoryContext},
        envelope::DirectoryEnvelope,
        keys::{self, WrappingKeys},
    },
};
use anyhow::Context;
use clacks_model::{
    directory::values::{
        DirectoryConfiguration, DirectoryLogin, DirectoryProvider, DirectorySettings,
    },
    ids::AccountId,
};
use clacks_sync::{
    acceptance::{AcceptanceDecision, ServerChange, plan_server_acceptance},
    client::VersionCondition,
    protocol::directory::DirectoryMaterial,
    record::{Observation, RecordId, RecordKey, RecordState, RecordValue},
};
use sqlx::{PgConnection, Postgres, Transaction};

/// Read the current editable settings after converting any legacy rows.
pub(crate) async fn setup(
    store: &AccountStore,
    wrapping: &WrappingKeys,
    principal: &Principal,
) -> anyhow::Result<DirectorySetup> {
    let mut tx = begin(store, principal).await?;
    let converted = migrate_locked(&mut tx, principal.account_id, Some(wrapping)).await?;
    let CurrentSettings { version, settings } =
        current(&mut tx, principal.account_id, wrapping).await?;
    let setup = summarize(version, &settings)?;
    tx.commit().await?;
    if converted {
        log_migration(principal.account_id);
        let _ = store.changes.send(principal.account_id);
    }
    Ok(setup)
}

/// Report installation of migrated credentials after the account transaction commits.
pub(crate) fn log_migration(owner: AccountId) {
    tracing::info!(
        event = "directory.settings.migrated",
        account_id = %owner,
        "Legacy directory settings installed"
    );
}

/// Start an account-locked transaction after checking the browser principal.
async fn begin(
    store: &AccountStore,
    principal: &Principal,
) -> anyhow::Result<Transaction<'static, Postgres>> {
    let account = principal.account_id.to_string();
    let mut tx = store.pool.begin().await?;
    sqlx::query_file!("sql/account_lock.sql", account)
        .fetch_one(&mut *tx)
        .await?;
    let authority = sqlx::query_file!(
        "sql/directory/principal.sql",
        account,
        principal.identity_id.to_string()
    )
    .fetch_one(&mut *tx)
    .await?;
    anyhow::ensure!(authority.present, IdentityError::LoginChanged);
    Ok(tx)
}

/// Locate the account-wide settings record independently of the selected provider.
fn key(account: AccountId) -> RecordKey {
    RecordKey {
        account,
        id: RecordId::DirectorySettings,
    }
}

/// Move legacy rows into an accepted record while the caller holds the account lock.
pub(crate) async fn migrate_locked(
    connection: &mut PgConnection,
    owner: AccountId,
    wrapping: Option<&WrappingKeys>,
) -> anyhow::Result<bool> {
    let Some(legacy) = legacy_configuration(connection, owner).await? else {
        return Ok(false);
    };
    let wrapping = wrapping.context("legacy directory settings require runtime wrapping keys")?;
    let current = current(connection, owner, wrapping).await?;
    let mut converted = false;
    if current.version.is_none() {
        let settings = DirectorySettings {
            selected: legacy.selected,
            qrz: legacy_material(connection, wrapping, owner, DirectoryProvider::Qrz)
                .await?
                .map(|value| value.login),
            hamqth: legacy_material(connection, wrapping, owner, DirectoryProvider::HamQth)
                .await?
                .map(|value| value.login),
        };
        accept_locked(connection, owner, wrapping, None, settings).await?;
        converted = true;
    }
    // Consumption and accepted installation must commit in the same transaction.
    sqlx::query_file!("sql/directory/consume.sql", owner.to_string())
        .execute(connection)
        .await?;
    Ok(converted)
}

/// One accepted settings snapshot, or default settings with no accepted version.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct CurrentSettings {
    /// Exact accepted version for stale detection.
    pub(crate) version: Option<VersionCondition>,
    /// Complete saved settings for that version.
    pub(crate) settings: DirectorySettings,
}

/// Load the accepted settings, rejecting unavailable or invalid payloads.
pub(crate) async fn current(
    connection: &mut PgConnection,
    owner: AccountId,
    wrapping: &WrappingKeys,
) -> anyhow::Result<CurrentSettings> {
    let metadata = account::load(connection, owner).await?;
    let observation =
        context::observation(connection, &metadata, key(owner), Some(wrapping)).await?;
    match &observation {
        Observation::Absent { .. } => Ok(CurrentSettings {
            version: None,
            settings: DirectorySettings::default(),
        }),
        Observation::Unavailable { .. } => {
            anyhow::bail!("directory settings observation is unavailable")
        }
        Observation::Accepted(value) => {
            let RecordState::Live(RecordValue::DirectorySettings(settings)) = value.state() else {
                anyhow::bail!("directory settings head lacks a live settings value");
            };
            Ok(CurrentSettings {
                version: Some(VersionCondition::from_observation(&observation)?),
                settings: settings.as_ref().clone(),
            })
        }
    }
}

/// Build an editable view carrying the version and usernames without passwords.
fn summarize(
    version: Option<VersionCondition>,
    settings: &DirectorySettings,
) -> anyhow::Result<DirectorySetup> {
    let revision = match &version {
        Some(VersionCondition::Is { stamp, .. }) => i64::try_from(stamp.accepted_at().revision)?,
        _ => 0,
    };
    let usernames: std::collections::BTreeMap<_, _> = [
        (DirectoryProvider::Qrz, settings.qrz.as_ref()),
        (DirectoryProvider::HamQth, settings.hamqth.as_ref()),
    ]
    .into_iter()
    .filter_map(|(provider, login)| login.map(|login| (provider, login.username.clone())))
    .collect();
    Ok(DirectorySetup {
        configuration: DirectoryConfiguration {
            revision,
            selected: settings.selected,
            configured: usernames.keys().copied().collect(),
        },
        version,
        usernames,
    })
}

/// Install an ordinary accepted edit while the caller holds the account lock.
async fn accept_locked(
    connection: &mut PgConnection,
    owner: AccountId,
    wrapping: &WrappingKeys,
    expected: Option<VersionCondition>,
    settings: DirectorySettings,
) -> anyhow::Result<VersionCondition> {
    let key = key(owner);
    let state = RecordState::Live(RecordValue::DirectorySettings(Box::new(settings)));
    let loaded = context::load(connection, key, &state, &[], Some(wrapping)).await?;
    let change = ServerChange {
        key,
        state,
        expected: match expected {
            Some(expected) => expected,
            None => VersionCondition::from_observation(&loaded.current)?,
        },
        dependencies: vec![],
    };
    let decision = plan_server_acceptance(&change, &loaded.input(), &loaded.interpretation.view())?;
    let AcceptanceDecision::Commit(commit) = decision else {
        anyhow::bail!("directory settings acceptance changed under account lock");
    };
    synchronization::install(connection, &commit, Some(wrapping)).await?;
    VersionCondition::from_observation(&Observation::Accepted(commit.accepted))
}

/// Load public selection/material availability inside the caller's transaction.
async fn legacy_configuration(
    connection: &mut PgConnection,
    account: AccountId,
) -> anyhow::Result<Option<DirectoryConfiguration>> {
    let row = sqlx::query_file_as!(
        ConfigurationRow,
        "sql/directory/configuration.sql",
        account.to_string()
    )
    .fetch_optional(&mut *connection)
    .await?;
    let providers = sqlx::query_file!("sql/directory/providers.sql", account.to_string())
        .fetch_all(&mut *connection)
        .await?;
    if row.is_none() && providers.is_empty() {
        return Ok(None);
    }
    let configured = providers
        .into_iter()
        .map(|r| r.provider.parse())
        .collect::<anyhow::Result<_>>()?;
    let configuration = match row {
        Some(row) => DirectoryConfiguration {
            revision: row.revision,
            selected: row.selected_provider.map(|p| p.parse()).transpose()?,
            configured,
        },
        None => DirectoryConfiguration {
            configured,
            ..Default::default()
        },
    };
    anyhow::ensure!(
        configuration.revision >= 0,
        "negative directory configuration revision"
    );
    Ok(Some(configuration))
}

/// Authenticate one complete directory row with its independently expected owner/purpose.
async fn legacy_material(
    connection: &mut PgConnection,
    wrapping: &WrappingKeys,
    account: AccountId,
    provider: DirectoryProvider,
) -> anyhow::Result<Option<DirectoryMaterial>> {
    let row = sqlx::query_file_as!(
        MaterialRow,
        "sql/directory/material.sql",
        account.to_string(),
        provider.as_str()
    )
    .fetch_optional(&mut *connection)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    anyhow::ensure!(
        row.account_id == account.to_string() && row.provider == provider.as_str(),
        "directory row crossed owner/purpose"
    );
    let context = DirectoryContext {
        account,
        provider,
        material_id: row.material_id.parse()?,
        material_revision: row.material_revision,
    };
    let envelope = DirectoryEnvelope::parse(&row.encrypted_envelope)?;
    let key =
        keys::load_version(&mut *connection, wrapping, account, envelope.key_version()).await?;
    Ok(Some(protected::open(&key, &context, &envelope)?))
}

/// Compare the displayed accepted record and commit the user's complete intent.
pub(crate) async fn update(
    store: &AccountStore,
    wrapping: &WrappingKeys,
    principal: &Principal,
    change: DirectoryUpdate,
) -> anyhow::Result<DirectoryUpdateOutcome> {
    update_in(store, wrapping, principal, change, false).await
}

/// Apply a credential-only edit while preserving current selection.
pub(crate) async fn update_preserving_selection(
    store: &AccountStore,
    wrapping: &WrappingKeys,
    principal: &Principal,
    change: DirectoryUpdate,
) -> anyhow::Result<DirectoryUpdateOutcome> {
    update_in(store, wrapping, principal, change, true).await
}

/// Apply the web edit and commit any conversion under one account lock.
async fn update_in(
    store: &AccountStore,
    wrapping: &WrappingKeys,
    principal: &Principal,
    change: DirectoryUpdate,
    preserve_selection: bool,
) -> anyhow::Result<DirectoryUpdateOutcome> {
    let owner = principal.account_id;
    let mut tx = begin(store, principal).await?;
    let converted = migrate_locked(&mut tx, owner, Some(wrapping)).await?;
    let CurrentSettings { version, settings } = current(&mut tx, owner, wrapping).await?;
    let result = if version != change.expected_revision {
        DirectoryUpdateOutcome::Stale(summarize(version, &settings)?)
    } else {
        let mut next = settings.clone();
        if !preserve_selection {
            next.selected = change.selected;
        }
        apply_credential(&mut next, change.credential)?;
        if next == settings {
            DirectoryUpdateOutcome::Unchanged(summarize(version, &settings)?)
        } else {
            let version = accept_locked(&mut tx, owner, wrapping, version, next.clone()).await?;
            DirectoryUpdateOutcome::Committed(summarize(Some(version), &next)?)
        }
    };
    tx.commit().await?;
    if converted {
        log_migration(owner);
    }
    let committed = if let DirectoryUpdateOutcome::Committed(setup) = &result {
        tracing::info!(
            event = "directory.configuration.changed",
            account_id = %owner,
            revision = setup.configuration.revision,
            "Directory configuration committed"
        );
        true
    } else {
        false
    };
    if converted || committed {
        let _ = store.changes.send(owner);
    }
    Ok(result)
}

/// Apply the exact credential intent while keeping unspecified credential fields.
fn apply_credential(
    settings: &mut DirectorySettings,
    change: CredentialChange,
) -> anyhow::Result<()> {
    let provider = match &change {
        CredentialChange::Keep => return Ok(()),
        CredentialChange::Save { provider, .. }
        | CredentialChange::Replace { provider, .. }
        | CredentialChange::Remove { provider } => *provider,
    };
    let login = match provider {
        DirectoryProvider::Qrz => &mut settings.qrz,
        DirectoryProvider::HamQth => &mut settings.hamqth,
    };
    let replacement = match change {
        CredentialChange::Keep => return Ok(()),
        CredentialChange::Remove { .. } => None,
        CredentialChange::Replace { login, .. } => Some(login),
        CredentialChange::Save {
            username, password, ..
        } => {
            let password = match password {
                Some(password) => password,
                None => login
                    .as_ref()
                    .ok_or(CredentialInputError::MissingPassword)?
                    .password
                    .clone(),
            };
            Some(DirectoryLogin { username, password })
        }
    };
    if let Some(value) = &replacement {
        anyhow::ensure!(
            !value.username.trim().is_empty(),
            CredentialInputError::MissingUsername
        );
        anyhow::ensure!(
            !value.password.is_empty(),
            CredentialInputError::MissingPassword
        );
    }
    *login = replacement;
    Ok(())
}
