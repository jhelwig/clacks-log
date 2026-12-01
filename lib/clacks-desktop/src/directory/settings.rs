//! Working lookup configuration and offline conversion of the former native bundle.

use super::credentials::Bundle;
use clacks_client_store::{directory, identity, save::SaveOutcome, store::ClientStore};
use clacks_model::directory::values::{DirectoryLoginError, DirectoryProvider, DirectorySettings};
use clacks_sync::{
    client::ClientRecord,
    protocol::directory::ProvisionedConfiguration,
    record::{Observation, RecordState, RecordValue},
};

/// Working settings and the guarded record basis shown to the editor.
#[derive(Debug)]
pub(crate) struct View {
    /// Record basis, absent before a regular settings record is available.
    pub basis: Option<ClientRecord>,
    /// Values currently used by the desktop.
    pub settings: DirectorySettings,
}

/// Outcome of a guarded callsign lookup settings edit.
#[derive(Debug)]
pub(crate) enum ApplyOutcome {
    /// The submitted settings are now the working value.
    Applied(Box<View>),
    /// The edit basis changed before the write could begin.
    Stale,
    /// The submitted provider login is incomplete.
    Invalid(DirectoryLoginError),
}

/// Serializes edits and conversion of a workspace's old native directory entry.
pub(crate) type UpgradeGate = std::sync::Arc<tokio::sync::Mutex<()>>;

/// Read working settings, keeping unconverted offline edits authoritative across restart.
pub(crate) async fn load(store: &ClientStore) -> anyhow::Result<View> {
    if let Some(LegacyEntry { binding, reference }) = legacy_entry(store).await?
        && !directory::installation::edit_consumed(store, &reference).await?
        && let Some(Bundle {
            installation: base,
            edited: edit,
            ..
        }) =
            tokio::task::spawn_blocking(move || super::credentials::legacy(&binding, &reference))
                .await??
    {
        return Ok(View {
            basis: None,
            settings: edit.unwrap_or_else(|| legacy_value(&base)),
        });
    }

    let basis = directory::load_settings(store).await?;
    let settings = match &basis {
        Some(record) => value(record.working_state())?.clone(),
        None => DirectorySettings::default(),
    };
    Ok(View { basis, settings })
}

/// Extract a live settings value from a record state.
fn value(state: Option<&RecordState>) -> anyhow::Result<&DirectorySettings> {
    match state {
        Some(RecordState::Live(RecordValue::DirectorySettings(settings))) => Ok(settings),
        _ => anyhow::bail!("The directory settings record has no settings value"),
    }
}

/// Locator and ownership needed to read a legacy native entry.
struct LegacyEntry {
    /// Account and deployment the protected value must match.
    binding: identity::EnrollmentBinding,
    /// Stable native credential reference.
    reference: String,
}

/// Locate the previous native entry for the currently enrolled workspace.
async fn legacy_entry(store: &ClientStore) -> anyhow::Result<Option<LegacyEntry>> {
    let Some(reference) = directory::installation::existing_reference(store).await? else {
        return Ok(None);
    };
    Ok(identity::binding(store)
        .await?
        .map(|binding| LegacyEntry { binding, reference }))
}

/// Project the previously provisioned login into working settings.
fn legacy_value(old: &ProvisionedConfiguration) -> DirectorySettings {
    let mut settings = DirectorySettings {
        selected: old.configuration.selected,
        ..Default::default()
    };
    if let Some(material) = &old.material {
        match settings.selected {
            Some(DirectoryProvider::Qrz) => settings.qrz = Some(material.login.clone()),
            Some(DirectoryProvider::HamQth) => settings.hamqth = Some(material.login.clone()),
            None => {}
        }
    }
    settings
}

/// Save through the ordinary working record, or retain an explicit offline upgrade edit.
pub(crate) async fn save(
    store: &ClientStore,
    gate: &UpgradeGate,
    expected: Option<&ClientRecord>,
    original: DirectorySettings,
    next: DirectorySettings,
) -> anyhow::Result<ApplyOutcome> {
    if let Err(error) = next.validate() {
        return Ok(ApplyOutcome::Invalid(error));
    }
    let upgrade = gate.clone().lock_owned().await;
    if expected.is_none()
        && let Some(LegacyEntry { binding, reference }) = legacy_entry(store).await?
        && !directory::installation::edit_consumed(store, &reference).await?
    {
        let legacy = tokio::task::spawn_blocking({
            let next = next.clone();
            move || {
                let _upgrade = upgrade;
                let Some(mut bundle) = super::credentials::legacy(&binding, &reference)? else {
                    return Ok::<_, anyhow::Error>(None);
                };
                let base = legacy_value(&bundle.installation);
                if bundle.edited.as_ref().unwrap_or(&base) != &original {
                    return Ok(Some(ApplyOutcome::Stale));
                }
                bundle.edited = (next != base).then(|| next.clone());
                super::credentials::store_edit(&reference, &bundle)?;
                Ok(Some(ApplyOutcome::Applied(Box::new(View {
                    basis: None,
                    settings: next,
                }))))
            }
        })
        .await??;
        if let Some(outcome) = legacy {
            return Ok(outcome);
        }
    }
    match directory::save_settings(store, expected, next).await? {
        SaveOutcome::Saved(record) | SaveOutcome::Unchanged(record) => {
            let settings = value(record.working_state())?.clone();
            Ok(ApplyOutcome::Applied(Box::new(View {
                basis: Some(record),
                settings,
            })))
        }
        SaveOutcome::Stale { .. } => Ok(ApplyOutcome::Stale),
    }
}

/// Retire legacy storage once the first complete receipt establishes the shared basis.
pub(crate) async fn finish_upgrade(store: &ClientStore, gate: &UpgradeGate) -> anyhow::Result<()> {
    let _upgrade = gate.lock().await;
    let Some(LegacyEntry { binding, reference }) = legacy_entry(store).await? else {
        return Ok(());
    };
    if directory::installation::edit_consumed(store, &reference).await? {
        cleanup_legacy(store, reference).await;
        return Ok(());
    }
    let legacy = tokio::task::spawn_blocking({
        let reference = reference.clone();
        move || super::credentials::legacy(&binding, &reference)
    })
    .await??;
    let Some(Bundle {
        installation: base,
        edited: edit,
        ..
    }) = legacy
    else {
        return directory::installation::retire_reference(store, &reference).await;
    };
    let record = directory::load_settings(store).await?;
    let Some(edit) = edit else {
        if record.is_some() {
            directory::installation::mark_consumed(store, &reference).await?;
            cleanup_legacy(store, reference).await;
        }
        return Ok(());
    };
    let qrz_known = old_login_known(&base, DirectoryProvider::Qrz);
    let hamqth_known = old_login_known(&base, DirectoryProvider::HamQth);
    let base = legacy_value(&base);
    let shared = if let Some(record) = &record {
        let Observation::Accepted(shared) = record.latest() else {
            anyhow::bail!("The shared callsign lookup settings are not available yet");
        };
        value(Some(shared.state()))?.clone()
    } else {
        DirectorySettings::default()
    };
    let outcome = directory::save_migrated_settings(
        store,
        &reference,
        record.as_ref(),
        apply_legacy_edit(edit, &shared, qrz_known, hamqth_known),
        (qrz_known && hamqth_known).then_some(&base),
    )
    .await?;
    anyhow::ensure!(
        !matches!(outcome, SaveOutcome::Stale { .. }),
        "Callsign lookup settings changed during upgrade"
    );
    tracing::info!(
        event = "directory.installation.upgraded",
        account_id = %store.account_id(),
        "Installed the legacy directory edit as a protected record"
    );
    cleanup_legacy(store, reference).await;
    Ok(())
}

/// Retry deletion of a consumed native entry without blocking publication of committed work.
async fn cleanup_legacy(store: &ClientStore, reference: String) {
    let cleanup = async {
        let entry = reference.clone();
        tokio::task::spawn_blocking(move || super::credentials::remove(&entry)).await??;
        directory::installation::retire_reference(store, &reference).await
    };
    if cleanup.await.is_err() {
        tracing::warn!(
            event = "directory.installation.cleanup_failed",
            account_id = %store.account_id(),
            "Could not retire the previous directory credential entry"
        );
    }
}

/// Preserve shared values that were unavailable locally and received no edit.
fn apply_legacy_edit(
    edit: DirectorySettings,
    shared: &DirectorySettings,
    qrz_known: bool,
    hamqth_known: bool,
) -> DirectorySettings {
    DirectorySettings {
        selected: edit.selected,
        qrz: if qrz_known || edit.qrz.is_some() {
            edit.qrz
        } else {
            shared.qrz.clone()
        },
        hamqth: if hamqth_known || edit.hamqth.is_some() {
            edit.hamqth
        } else {
            shared.hamqth.clone()
        },
    }
}

/// Determine whether the old installation knew this provider’s login or its absence.
fn old_login_known(old: &ProvisionedConfiguration, provider: DirectoryProvider) -> bool {
    old.configuration.selected == Some(provider)
        || !old.configuration.configured.contains(&provider)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_edit_preserves_unavailable_shared_login() {
        let base = DirectorySettings {
            selected: Some(DirectoryProvider::Qrz),
            qrz: Some(super::super::test_support::material()),
            ..Default::default()
        };
        let mut shared = base.clone();
        shared.hamqth = Some(super::super::test_support::material());
        let edit = DirectorySettings {
            selected: None,
            qrz: None,
            hamqth: None,
        };
        let result = apply_legacy_edit(edit, &shared, true, false);
        assert_eq!(result.selected, None);
        assert_eq!(result.qrz, None);
        assert_eq!(result.hamqth, shared.hamqth);
    }

    #[cfg(any(target_os = "macos", windows))]
    #[tokio::test]
    async fn offline_upgrade_keeps_the_native_login_and_pending_edit() -> anyhow::Result<()> {
        use clacks_client_store::transfer;
        use clacks_model::{
            directory::values::DirectoryConfiguration,
            ids::{BaselineId, TimelineId},
        };
        use clacks_sync::protocol::directory::DirectoryMaterial;
        use clacks_sync::{
            account::{AccountMetadata, InstalledCheckpoint},
            clock::{ClockActor, RecordVector},
            record::{AcceptedRecord, Position, RecordId, RecordKey, VersionStamp},
            transfer::{
                RecordRequirement, WindowMode,
                discovery::{DiscoveryEnd, DiscoveryPage, DiscoveryStart},
            },
        };

        let workspace = tempfile::tempdir()?;
        let path = workspace.path().join("workspace.sqlite");
        let account = clacks_model::ids::AccountId::new();
        let keys = std::sync::Arc::new(crate::credentials::TestWorkspaceKeys::default());
        let store = ClientStore::create(&path, account, Default::default())
            .await?
            .with_workspace_key_provider(keys.clone());
        let binding = identity::EnrollmentBinding {
            account,
            actor: clacks_model::ids::ClientActorId::new(),
            server: "https://directory-upgrade.example".into(),
            credential_reference: "directory-upgrade-fixture".into(),
        };
        identity::bind(&store, None, binding.clone()).await?;
        let reference = directory::installation::reference(&store).await?;
        struct LegacyEntry(String);
        impl Drop for LegacyEntry {
            fn drop(&mut self) {
                let _ = super::super::credentials::remove(&self.0);
            }
        }
        let _entry = LegacyEntry(reference.clone());
        let login = super::super::test_support::material();
        super::super::credentials::save(
            &binding,
            &reference,
            &ProvisionedConfiguration {
                account,
                configuration: DirectoryConfiguration {
                    revision: 1,
                    selected: Some(DirectoryProvider::Qrz),
                    configured: [DirectoryProvider::Qrz].into(),
                },
                material: Some(DirectoryMaterial {
                    id: clacks_model::ids::DirectoryMaterialId::new(),
                    revision: 1,
                    login: login.clone(),
                }),
            },
        )?;
        let View { basis, settings } = load(&store).await?;
        assert!(basis.is_none());
        assert_eq!(settings.qrz, Some(login.clone()));
        let mut next = settings.clone();
        next.selected = None;
        save(
            &store,
            &Default::default(),
            basis.as_ref(),
            settings,
            next.clone(),
        )
        .await?;
        // Persist the shared receipt, then reopen before conversion has run.
        let timeline = TimelineId::new();
        let (_, baseline) = AccountMetadata::initialize(account, timeline, BaselineId::new());
        let key = RecordKey {
            account,
            id: RecordId::DirectorySettings,
        };
        let accepted = AcceptedRecord::new(
            key,
            RecordState::Live(RecordValue::DirectorySettings(Box::new(
                DirectorySettings {
                    selected: Some(DirectoryProvider::Qrz),
                    qrz: Some(login),
                    hamqth: None,
                },
            ))),
            VersionStamp::new(
                Position {
                    timeline,
                    revision: 1,
                },
                baseline.id,
                RecordVector::from_entries([(ClockActor::Server(timeline), 1)])?,
            )?,
        )?;
        let checkpoint = InstalledCheckpoint {
            account,
            baseline: baseline.id,
            coverage: accepted.stamp.accepted_at().into(),
        };
        let mut receipt = transfer::begin(
            &store,
            &DiscoveryStart {
                source: checkpoint.clone(),
                mode: WindowMode::Full,
            },
        )
        .await?;
        transfer::install_page(
            &store,
            &mut receipt,
            &DiscoveryPage {
                sequence: 0,
                requirements: vec![RecordRequirement {
                    key,
                    stamp: accepted.stamp.clone(),
                    deleted: false,
                }],
                baselines: vec![baseline],
                boundaries: vec![],
                units: vec![],
                accepted: vec![accepted],
                support: vec![],
            },
        )
        .await?;
        transfer::complete(
            &store,
            &receipt,
            &DiscoveryEnd {
                source: checkpoint,
                pages: 1,
            },
        )
        .await?;
        store.close().await?;
        let reopened = ClientStore::open_discovered(&path, Default::default())
            .await?
            .with_workspace_key_provider(keys);
        let View { basis, settings } = load(&reopened).await?;
        assert!(basis.is_none());
        assert_eq!(settings, next);
        let gate: UpgradeGate = Default::default();
        let pause = gate.lock().await;
        next.qrz = None;
        let save = save(&reopened, &gate, basis.as_ref(), settings, next.clone());
        let upgrade = finish_upgrade(&reopened, &gate);
        tokio::pin!(save, upgrade);
        assert!(futures_util::poll!(&mut save).is_pending());
        assert!(futures_util::poll!(&mut upgrade).is_pending());
        drop(pause);
        let (saved, converted) = tokio::join!(&mut save, &mut upgrade);
        let ApplyOutcome::Applied(saved) = saved? else {
            anyhow::bail!("the queued edit should save before conversion");
        };
        assert_eq!(saved.settings, next);
        converted?;
        let View { basis, settings } = load(&reopened).await?;
        assert!(basis.is_some_and(|record| record.pending().is_some()));
        assert_eq!(settings, next);
        assert!(
            directory::installation::existing_reference(&reopened)
                .await?
                .is_none()
        );
        reopened.close().await?;
        Ok(())
    }
}
