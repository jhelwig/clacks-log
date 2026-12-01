//! Directory lifecycle assertions through the production account store.

use crate::{
    auth::{error::AuthError, oidc::VerifiedIdentity, principal::Principal},
    config::WrappingKeyConfig,
    directory::{CredentialChange, DirectoryUpdate, DirectoryUpdateOutcome},
    secrets::keys::WrappingKeys,
    store::{AccountStore, directory},
};
use clacks_model::{
    directory::values::{DirectoryLogin, DirectoryProvider},
    ids::{AccountId, DirectoryMaterialId},
};
use clacks_sync::protocol::directory::DirectoryMaterial;
use jiff::SignedDuration;
use sqlx::postgres::PgPoolOptions;

#[tokio::test]
async fn directory_configuration_is_account_scoped_and_stale_safe() -> anyhow::Result<()> {
    let _maintenance = crate::maintenance::keys::tests::SERIAL.lock().await;
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect(&std::env::var("CLACKS_TEST_DATABASE_URL")?)
        .await?;
    crate::maintenance::migrate::run(&pool).await?;
    let store = AccountStore::new(pool.clone());
    let mut principals = Vec::new();
    for _ in 0..2 {
        let login = store
            .provision_login(
                VerifiedIdentity {
                    issuer: "https://directory-test.example".into(),
                    subject: ulid::Ulid::generate().to_string(),
                    display_name: None,
                },
                SignedDuration::from_hours(24),
            )
            .await?;
        principals.push(
            store
                .authenticate(&login, SignedDuration::from_hours(24))
                .await?
                .unwrap(),
        );
    }
    let first = principals.first().unwrap();
    let second = principals.last().unwrap();
    let temporary = tempfile::tempdir()?;
    let keyfile = temporary.path().join("key");
    std::fs::write(&keyfile, [27u8; 32])?;
    let wrapping_id = format!("{}-directory-test", first.account_id);
    let keys = WrappingKeys::load(&WrappingKeyConfig {
        active: wrapping_id.clone(),
        files: [(wrapping_id.clone(), keyfile.clone())].into(),
    })?;
    seed_legacy(&pool, first.account_id, &keys).await?;
    let migrated = directory::setup(&store, &keys, first).await?;
    assert!(
        migrated.version.is_some(),
        "first settings access must install an ordinary accepted record"
    );
    assert_eq!(
        migrated.configuration.selected,
        Some(DirectoryProvider::HamQth)
    );
    assert_eq!(migrated.usernames[&DirectoryProvider::Qrz], "legacy-qrz");
    assert_eq!(
        migrated.usernames[&DirectoryProvider::HamQth],
        "legacy-hamqth"
    );
    assert!(
        directory::setup(&store, &keys, second)
            .await?
            .version
            .is_none()
    );
    let directory::CurrentSettings { version, settings } =
        directory::current(&mut *pool.acquire().await?, first.account_id, &keys).await?;
    assert_eq!(version, migrated.version);
    assert_eq!(
        settings.qrz.as_ref().map(|value| value.password.as_str()),
        Some("legacy-qrz-secret"),
    );
    assert_eq!(
        settings
            .hamqth
            .as_ref()
            .map(|value| value.password.as_str()),
        Some("legacy-hamqth-secret"),
    );
    let unlinked = Principal {
        account_id: first.account_id,
        identity_id: second.identity_id,
    };
    let refusal = directory::update(
        &store,
        &keys,
        &unlinked,
        DirectoryUpdate {
            expected_revision: migrated.version.clone(),
            selected: None,
            credential: CredentialChange::Keep,
        },
    )
    .await
    .expect_err("The first account's write requires a login linked to that account");
    assert!(matches!(
        AuthError::from_store(refusal),
        AuthError::Conflict(message)
            if message == "The account login changed. Sign in and restart the action."
    ));

    let outcome = directory::update_preserving_selection(
        &store,
        &keys,
        first,
        DirectoryUpdate {
            expected_revision: migrated.version.clone(),
            selected: None,
            credential: CredentialChange::Save {
                provider: DirectoryProvider::Qrz,
                username: "renamed-user".into(),
                password: None,
            },
        },
    )
    .await?;
    let DirectoryUpdateOutcome::Committed(edited) = outcome else {
        anyhow::bail!("username change did not commit");
    };
    assert_eq!(
        edited.configuration.selected,
        Some(DirectoryProvider::HamQth)
    );
    assert_ne!(edited.version, migrated.version);
    let stale = directory::update(
        &store,
        &keys,
        first,
        DirectoryUpdate {
            expected_revision: migrated.version,
            selected: None,
            credential: CredentialChange::Remove {
                provider: DirectoryProvider::Qrz,
            },
        },
    )
    .await?;
    assert!(
        matches!(stale, DirectoryUpdateOutcome::Stale(current) if current.version == edited.version)
    );

    let edited_values = directory::current(&mut *pool.acquire().await?, first.account_id, &keys)
        .await?
        .settings;
    let qrz = edited_values
        .qrz
        .as_ref()
        .expect("the username edit preserved the QRZ login");
    assert_eq!(qrz.username, "renamed-user");
    assert_eq!(qrz.password, "legacy-qrz-secret");
    assert_eq!(edited_values.hamqth, settings.hamqth);

    use crate::maintenance::keys::account::{AccountRotationRequest, rotate};
    use sqlx::Connection;
    let request = AccountRotationRequest::new(first.account_id, 1, 2, 1)?;
    let report = rotate(
        sqlx::PgConnection::connect(&std::env::var("CLACKS_TEST_DATABASE_URL")?).await?,
        &keys,
        &request,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await?;
    assert_eq!(
        report.migrated_values, 2,
        "rotate both accepted payload versions without leftover legacy credentials"
    );
    assert_eq!(report.remaining_values, 0);
    assert_eq!(
        directory::current(&mut *pool.acquire().await?, first.account_id, &keys).await?,
        directory::CurrentSettings {
            version: edited.version.clone(),
            settings: edited_values.clone(),
        }
    );
    let repeated = rotate(
        sqlx::PgConnection::connect(&std::env::var("CLACKS_TEST_DATABASE_URL")?).await?,
        &keys,
        &request,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await?;
    assert_eq!(repeated.migrated_values, 0);

    let target_file = temporary.path().join("target-key");
    std::fs::write(&target_file, [28u8; 32])?;
    let target_id = format!("{}-next", wrapping_id);
    let target = WrappingKeys::load(&WrappingKeyConfig {
        active: target_id.clone(),
        files: [
            (wrapping_id.clone(), keyfile),
            (target_id.clone(), target_file.clone()),
        ]
        .into(),
    })?;
    let request =
        crate::maintenance::keys::rewrap::RewrapRequest::new(wrapping_id, target_id.clone(), 1)?;
    let report = crate::maintenance::keys::rewrap::run(
        sqlx::PgConnection::connect(&std::env::var("CLACKS_TEST_DATABASE_URL")?).await?,
        &target,
        &request,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await?;
    assert_eq!(report.migrated_account_keys, 2);
    let keys = WrappingKeys::load(&WrappingKeyConfig {
        active: target_id.clone(),
        files: [(target_id, target_file)].into(),
    })?;
    assert_eq!(
        directory::current(&mut *pool.acquire().await?, first.account_id, &keys).await?,
        directory::CurrentSettings {
            version: edited.version.clone(),
            settings: edited_values,
        },
    );

    let outcome = directory::update(
        &store,
        &keys,
        first,
        DirectoryUpdate {
            expected_revision: edited.version,
            selected: None,
            credential: CredentialChange::Remove {
                provider: DirectoryProvider::Qrz,
            },
        },
    )
    .await?;
    let DirectoryUpdateOutcome::Committed(removed) = outcome else {
        anyhow::bail!("removal did not commit");
    };
    assert_eq!(removed.configuration.selected, None);
    assert!(
        !removed
            .configuration
            .configured
            .contains(&DirectoryProvider::Qrz)
    );
    assert!(
        removed
            .configuration
            .configured
            .contains(&DirectoryProvider::HamQth)
    );
    let unchanged = directory::update(
        &store,
        &keys,
        first,
        DirectoryUpdate {
            expected_revision: removed.version.clone(),
            selected: None,
            credential: CredentialChange::Remove {
                provider: DirectoryProvider::Qrz,
            },
        },
    )
    .await?;
    assert!(
        matches!(unchanged, DirectoryUpdateOutcome::Unchanged(current) if current.version == removed.version)
    );
    assert_eq!(
        directory::setup(&store, &keys, first).await?.version,
        removed.version
    );
    Ok(())
}

/// Build legacy rows as they existed before first-access conversion.
async fn seed_legacy(
    pool: &sqlx::PgPool,
    owner: AccountId,
    keys: &WrappingKeys,
) -> anyhow::Result<()> {
    use crate::secrets::{
        directory::{DirectoryContext, seal},
        keys::active_in,
    };
    let mut tx = pool.begin().await?;
    let owner_text = owner.to_string();
    sqlx::query("SELECT account_id FROM clacks.accounts WHERE account_id = $1 FOR UPDATE")
        .bind(&owner_text)
        .fetch_one(&mut *tx)
        .await?;
    let key = active_in(&mut tx, keys, owner).await?;
    for (provider, username, password) in [
        (DirectoryProvider::Qrz, "legacy-qrz", "legacy-qrz-secret"),
        (
            DirectoryProvider::HamQth,
            "legacy-hamqth",
            "legacy-hamqth-secret",
        ),
    ] {
        let material = DirectoryMaterial {
            id: DirectoryMaterialId::new(),
            revision: 1,
            login: DirectoryLogin {
                username: username.into(),
                password: password.into(),
            },
        };
        let context = DirectoryContext {
            account: owner,
            provider,
            material_id: material.id,
            material_revision: material.revision,
        };
        let ciphertext = seal(&key, &context, &material)?.encode();
        sqlx::query("INSERT INTO clacks.directory_material (account_id, provider, material_id, material_revision, encrypted_envelope) VALUES ($1, $2, $3, $4, $5)")
            .bind(&owner_text).bind(provider.as_str()).bind(material.id.to_string())
            .bind(material.revision).bind(ciphertext)
            .execute(&mut *tx).await?;
    }
    sqlx::query("INSERT INTO clacks.directory_configuration (account_id, revision, selected_provider) VALUES ($1, 3, 'hamqth')")
        .bind(owner_text)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

#[tokio::test]
async fn native_negotiation_converts_legacy_before_reviewing_divergent_return() -> anyhow::Result<()>
{
    use super::support::synchronization::NativeAccount;
    use crate::store::{
        discovery::Source,
        metadata::account,
        synchronization::{self, context, receipt, recovery},
    };
    use clacks_sync::{
        acceptance::{AcceptanceDecision, AcceptanceInput, plan_acceptance},
        client::{LocalCounter, Preparation, preparation},
        record::{Observation, RecordId, RecordKey, RecordState, RecordValue},
        transfer::discovery::DiscoveryPage,
    };

    let native = NativeAccount::create().await?;
    let owner = native.first.account;
    let wrapping = native
        .store
        .wrapping
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("native fixture needs runtime wrapping keys"))?;
    let migration = PgPoolOptions::new()
        .max_connections(1)
        .connect(&std::env::var("CLACKS_TEST_DATABASE_URL")?)
        .await?;
    seed_legacy(&migration, owner, wrapping).await?;
    recovery::negotiate(&native.store, &native.first, None, &[], None).await?;

    let key = RecordKey {
        account: owner,
        id: RecordId::DirectorySettings,
    };
    let mut full = Source::start(&native.store, &native.first, None).await?;
    let baseline = full.start.source.clone();
    let mut converted = None;
    while let Some(page) = full.page(&native.store, &native.first, 16).await? {
        for value in page.accepted {
            if value.key() == key {
                converted = Some(value);
            }
        }
    }
    let original =
        converted.ok_or_else(|| anyhow::anyhow!("full discovery omitted converted settings"))?;
    let RecordState::Live(RecordValue::DirectorySettings(initial)) = original.state() else {
        anyhow::bail!("expected accepted directory settings");
    };
    assert_eq!(initial.selected, Some(DirectoryProvider::HamQth));
    let mut replacement = initial.clone();
    replacement.qrz = Some(DirectoryLogin {
        username: "replacement".into(),
        password: "replacement-secret".into(),
    });
    let mut removal = initial.clone();
    removal.qrz = None;
    let removed_state = RecordState::Live(RecordValue::DirectorySettings(removal));

    // Build a concurrent accepted removal to exercise ordinary conflict review
    // against the replacement. The archive scenario covers actual restore and return.
    let change = native
        .prepare(&native.first, key, removed_state.clone())
        .await?;
    let mut read = native.store.pool.acquire().await?;
    let before = account::load(&mut read, owner).await?;
    let interpretation = account::interpretation(&mut read, owner).await?;
    let membership = crate::enrollment::membership::snapshot(&mut read, &before).await?;
    drop(read);
    let AcceptanceDecision::Commit(lost) = plan_acceptance(
        &change,
        &AcceptanceInput {
            account: &before,
            membership: &membership,
            current: &Observation::Accepted(original),
            references: &[],
            destination_registry: None,
            bindings: &[],
        },
        &interpretation.view(),
    )?
    else {
        anyhow::bail!("the original server state must accept the removal");
    };

    let source = synchronization::checkpoint(&lost.next_account);
    recovery::negotiate(
        &native.store,
        &native.first,
        Some(&source),
        &interpretation.baselines,
        Some(&interpretation.lineage),
    )
    .await?;
    let change = native
        .prepare(
            &native.second,
            key,
            RecordState::Live(RecordValue::DirectorySettings(replacement)),
        )
        .await?;
    assert!(matches!(
        synchronization::accept_pending(&native.store, &native.second, &change).await?,
        AcceptanceDecision::Commit(_)
    ));

    let returned = receipt::receive(
        &native.store,
        &native.first,
        &DiscoveryPage {
            sequence: 0,
            requirements: vec![],
            accepted: vec![lost.accepted.clone()],
            support: vec![],
            baselines: interpretation.baselines,
            boundaries: vec![],
            units: vec![],
        },
    )
    .await?;
    assert!(returned.staged.is_empty());
    let [review] = returned.reviews.as_slice() else {
        anyhow::bail!("divergent replacement and removal must reach review");
    };
    assert_eq!(review.local, removed_state);
    assert!(review.retained.contains(&lost.accepted));
    let mut source = Source::start(&native.store, &native.first, None).await?;
    let mut retained = false;
    while let Some(page) = source.page(&native.store, &native.first, 16).await? {
        retained |= page.support.contains(&lost.accepted);
    }
    assert!(
        retained,
        "the unresolved removal must be retained for review"
    );

    let interpretation =
        account::interpretation(&mut *native.store.pool.acquire().await?, owner).await?;
    let resolved =
        preparation::resolve_review(review, removed_state.clone(), &interpretation.view())?;
    let Preparation::Ready { change, .. } = preparation::prepare_change(
        &resolved,
        native.first.actor,
        &LocalCounter {
            actor: native.first.actor,
            high_water: 0,
        },
        &[],
        &interpretation.view(),
    )?
    else {
        anyhow::bail!("reviewed removal must be ready for ordinary publication");
    };
    assert!(matches!(
        synchronization::accept_pending(&native.store, &native.first, &change).await?,
        AcceptanceDecision::Commit(_)
    ));
    let mut read = native.store.pool.acquire().await?;
    let account = account::load(&mut read, owner).await?;
    assert!(
        matches!(context::observation(&mut read, &account, key, Some(wrapping)).await?,
            Observation::Accepted(value) if *value.state() == removed_state)
    );
    drop(read);

    for after in [None, Some(&baseline)] {
        let mut source = Source::start(&native.store, &native.second, after).await?;
        if after.is_some() {
            assert!(matches!(
                source.start.mode,
                clacks_sync::transfer::WindowMode::Incremental { .. }
            ));
        }
        let mut seen = false;
        while let Some(page) = source.page(&native.store, &native.second, 16).await? {
            assert!(!page.support.contains(&lost.accepted));
            for value in page.accepted {
                if value.key() == key {
                    assert_eq!(*value.state(), removed_state);
                    seen = true;
                }
            }
        }
        assert!(seen, "the accepted removal must be available in discovery");
    }
    Ok(())
}
