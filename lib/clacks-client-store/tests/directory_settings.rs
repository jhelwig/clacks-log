//! Protected values use the ordinary workspace and enrollment roles.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use clacks_client_store::{
    directory::{load_settings, save_settings},
    enrollment::first,
    identity::EnrollmentBinding,
    protected::WorkspaceKeyProvider,
    save::{self, SaveOutcome},
    store::{ClientStore, StoreSettings},
};
use clacks_model::directory::values::{DirectoryLogin, DirectoryProvider, DirectorySettings};
use clacks_sync::record::{RecordState, RecordValue};
use zeroize::Zeroizing;

#[derive(Default)]
struct NativeKeys(Mutex<BTreeMap<String, [u8; 32]>>);

impl WorkspaceKeyProvider for NativeKeys {
    fn load(&self, reference: &str) -> anyhow::Result<Option<Zeroizing<[u8; 32]>>> {
        Ok(self
            .0
            .lock()
            .expect("test key map is not poisoned")
            .get(reference)
            .copied()
            .map(Zeroizing::new))
    }

    fn store(&self, reference: &str, key: &[u8; 32]) -> anyhow::Result<()> {
        let previous = self
            .0
            .lock()
            .expect("test key map is not poisoned")
            .insert(reference.into(), *key);
        assert!(
            previous.is_none(),
            "an existing workspace key must not be replaced"
        );
        Ok(())
    }
}

#[tokio::test]
async fn saved_directory_settings_survive_first_enrollment_and_unavailable_key()
-> anyhow::Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("workspace.sqlite");
    let account = crate::support::id(1);
    let store = ClientStore::create(&path, account, StoreSettings::default()).await?;
    let keys = Arc::new(NativeKeys::default());
    let store = store.with_workspace_key_provider(keys.clone());
    let settings = DirectorySettings {
        selected: Some(DirectoryProvider::Qrz),
        qrz: Some(DirectoryLogin {
            username: "operator".into(),
            password: "test-secret-for-directory".into(),
        }),
        hamqth: None,
    };
    assert!(matches!(
        save_settings(&store, None, settings.clone()).await?,
        SaveOutcome::Saved(_)
    ));
    let working = RecordState::Live(RecordValue::DirectorySettings(Box::new(settings)));
    assert_eq!(
        load_settings(&store)
            .await?
            .as_ref()
            .and_then(|record| record.working_state()),
        Some(&working)
    );
    first::check_eligible(&store).await?;
    let enrolled = first::install(
        &store,
        &EnrollmentBinding {
            account: crate::support::id(2),
            actor: crate::support::id(3),
            server: "https://clacks.example".into(),
            credential_reference: "native-enrollment-ref".into(),
        },
    )
    .await?;

    let qualified = load_settings(&enrolled)
        .await?
        .expect("first enrollment preserves working settings");
    assert_eq!(qualified.key().account, enrolled.account_id());
    assert_eq!(qualified.working_state(), Some(&working));
    enrolled.close().await?;
    assert!(
        !std::fs::read(&path)?
            .windows(b"test-secret-for-directory".len())
            .any(|bytes| bytes == b"test-secret-for-directory")
    );

    let missing = Arc::new(NativeKeys::default());
    let reopened = ClientStore::open(&path, enrolled.account_id(), StoreSettings::default())
        .await?
        .with_workspace_key_provider(missing.clone());
    assert!(load_settings(&reopened).await.is_err());
    assert!(
        save_settings(&reopened, Some(&qualified), DirectorySettings::default())
            .await
            .is_err()
    );
    assert!(
        missing
            .0
            .lock()
            .expect("test key map is not poisoned")
            .is_empty()
    );
    let qso = crate::support::id(20);
    let mut key = crate::support::qso_key(qso);
    key.account = reopened.account_id();
    assert!(matches!(
        save::save(
            &reopened,
            key,
            None,
            crate::support::contact(crate::support::qso(qso))
        )
        .await?,
        SaveOutcome::Saved(_)
    ));
    let recovered = reopened.with_workspace_key_provider(keys);
    assert_eq!(load_settings(&recovered).await?, Some(qualified));
    Ok(())
}

#[tokio::test]
async fn migrated_directory_edit_preserves_shared_settings_in_review() -> anyhow::Result<()> {
    use clacks_client_store::{
        directory::{installation, save_migrated_settings},
        read::{
            self,
            review::{RecordKind, ReviewQuery, ReviewSection},
        },
    };
    use clacks_sync::{
        account::AccountMetadata,
        client::{OriginalBasis, ReviewReason},
    };

    let workspace = crate::logbook_support::Workspace::new().await?;
    let reference = installation::reference(&workspace.store).await?;
    let keys = Arc::new(NativeKeys::default());
    let store = workspace
        .store
        .clone()
        .with_workspace_key_provider(keys.clone());
    let shared_settings = DirectorySettings {
        selected: Some(DirectoryProvider::Qrz),
        qrz: Some(DirectoryLogin {
            username: "account".into(),
            password: "shared-qrz-secret".into(),
        }),
        hamqth: Some(DirectoryLogin {
            username: "account".into(),
            password: "shared-hamqth-secret".into(),
        }),
    };
    let shared_state = RecordState::Live(RecordValue::DirectorySettings(Box::new(
        shared_settings.clone(),
    )));
    let accepted = crate::support::accepted(1, shared_state);
    let (_, baseline) = AccountMetadata::initialize(
        crate::support::id(1),
        crate::support::id(2),
        crate::support::id(3),
    );
    let checkpoint_before = clacks_client_store::synchronization::state(&store)
        .await?
        .checkpoint;
    let mut incoming = crate::logbook_transfer::remember(&store, &accepted, baseline).await?;
    assert!(
        incoming
            .page(&workspace.store, std::slice::from_ref(&accepted))
            .await
            .is_err(),
        "a protected page must fail when the workspace key provider is unavailable"
    );
    assert!(load_settings(&store).await?.is_none());
    assert_eq!(
        clacks_client_store::synchronization::state(&store)
            .await?
            .checkpoint,
        checkpoint_before,
        "the failed protected page must not advance the installed receipt"
    );
    incoming
        .page(&store, std::slice::from_ref(&accepted))
        .await?;
    incoming.finish(&store).await?;
    assert_ne!(
        clacks_client_store::synchronization::state(&store)
            .await?
            .checkpoint,
        checkpoint_before,
        "retry with the workspace key must complete the receipt"
    );
    let expected = load_settings(&store)
        .await?
        .expect("received settings have a shared comparison");
    let local = DirectorySettings {
        selected: Some(DirectoryProvider::HamQth),
        ..shared_settings
    };
    assert!(matches!(
        save_migrated_settings(&store, &reference, Some(&expected), local.clone(), None).await?,
        SaveOutcome::Saved(_)
    ));
    assert!(matches!(
        save_settings(&store, Some(&expected), DirectorySettings::default()).await?,
        SaveOutcome::Stale { current: Some(_) }
    ));

    assert!(installation::edit_consumed(&store, &reference).await?);
    assert!(!installation::edit_consumed(&store, "another-legacy-entry").await?);
    let saved = load_settings(&store)
        .await?
        .expect("the protected edit is durable");
    assert!(matches!(
        save_migrated_settings(&store, &reference, Some(&saved), DirectorySettings::default(), None).await?,
        SaveOutcome::Unchanged(current) if current == saved
    ));
    let mut snapshot = read::snapshot(&store).await?;
    let page = snapshot
        .review_page(&ReviewQuery {
            kind: Some(RecordKind::DirectorySettings),
            section: Some(ReviewSection::Conflicts),
            ..ReviewQuery::default()
        })
        .await?;
    let [row] = page.rows.as_slice() else {
        anyhow::bail!("the persisted directory comparison should be the only selected row");
    };
    let shown = row
        .review
        .as_ref()
        .expect("a migrated edit with unknown basis requires review");
    assert_eq!(shown.reason, ReviewReason::MissingOriginal);
    assert!(matches!(shown.original, OriginalBasis::Unavailable { .. }));
    assert_eq!(
        shown.shared,
        clacks_sync::record::Observation::Accepted(accepted)
    );
    assert_eq!(
        shown.local,
        RecordState::Live(RecordValue::DirectorySettings(Box::new(local)))
    );
    assert_eq!(row.record.working_state(), Some(&shown.local));
    snapshot.close().await?;
    Ok(())
}

#[tokio::test]
async fn first_enrollment_compares_offline_settings_against_received_account() -> anyhow::Result<()>
{
    use clacks_client_store::{
        read,
        synchronization::{self, PrepareOutcome},
    };
    use clacks_sync::{
        account::{AccountMetadata, InstalledCheckpoint},
        client::{Preparation, ReviewReason},
        record::Observation,
        transfer::{
            WindowMode,
            discovery::{DiscoveryPage, DiscoveryStart},
        },
    };
    let (account, baseline) = AccountMetadata::initialize(
        crate::support::id(1),
        crate::support::id(2),
        crate::support::id(3),
    );

    for already_configured in [false, true] {
        let folder = tempfile::tempdir()?;
        let store = ClientStore::create(
            &folder.path().join("workspace.sqlite"),
            crate::support::id(11),
            StoreSettings::default(),
        )
        .await?
        .with_workspace_key_provider(Arc::new(NativeKeys::default()));
        let local = DirectorySettings {
            selected: Some(DirectoryProvider::Qrz),
            ..DirectorySettings::default()
        };
        save_settings(&store, None, local.clone()).await?;
        let store = first::install(
            &store,
            &EnrollmentBinding {
                account: account.account,
                actor: crate::support::id(12),
                server: "https://clacks.example".into(),
                credential_reference: "native-enrollment-ref".into(),
            },
        )
        .await?;

        if already_configured {
            let shared = DirectorySettings {
                selected: Some(DirectoryProvider::HamQth),
                ..DirectorySettings::default()
            };
            let accepted = crate::support::accepted(
                1,
                RecordState::Live(RecordValue::DirectorySettings(Box::new(shared))),
            );
            let mut incoming =
                crate::logbook_transfer::remember(&store, &accepted, baseline.clone()).await?;
            incoming
                .page(&store, std::slice::from_ref(&accepted))
                .await?;
            incoming.finish(&store).await?;
            let row = read::snapshot(&store)
                .await?
                .review_record(accepted.key())
                .await?
                .expect("the local settings are retained through initial receipt");
            assert_eq!(row.record.latest(), &Observation::Accepted(accepted));
            assert_eq!(
                row.review.map(|review| review.reason),
                Some(ReviewReason::BothDifferent)
            );
        } else {
            let source = crate::incoming::Source {
                start: DiscoveryStart {
                    source: InstalledCheckpoint {
                        account: account.account,
                        baseline: baseline.id,
                        coverage: account.installed.clone(),
                    },
                    mode: WindowMode::Full,
                },
                page: DiscoveryPage {
                    sequence: 0,
                    requirements: vec![],
                    baselines: vec![baseline.clone()],
                    boundaries: vec![],
                    units: vec![],
                    accepted: vec![],
                    support: vec![],
                },
            };
            crate::incoming::Incoming::begin(&store, &source)
                .await?
                .finish(&store)
                .await?;
            let row = load_settings(&store)
                .await?
                .expect("the local settings are retained in the empty account");
            assert!(matches!(row.latest(), Observation::Absent { .. }));
            assert!(matches!(
                synchronization::prepare(&store, row.key()).await?,
                PrepareOutcome::Core(result) if matches!(*result, Preparation::Ready { .. })
            ));
        }
        let row = load_settings(&store)
            .await?
            .expect("initial synchronization retains the working settings");
        assert_eq!(
            row.working_state(),
            Some(&RecordState::Live(RecordValue::DirectorySettings(
                Box::new(local)
            )))
        );
    }
    Ok(())
}

#[tokio::test]
async fn legacy_edit_consumption_reopens_with_certified_absence_basis() -> anyhow::Result<()> {
    use clacks_client_store::directory::{installation, save_migrated_settings};
    use clacks_sync::{
        account::{AccountMetadata, InstalledCheckpoint},
        client::OriginalBasis,
        transfer::{
            WindowMode,
            discovery::{DiscoveryPage, DiscoveryStart},
        },
    };

    let workspace = crate::logbook_support::Workspace::new().await?;
    let reference = installation::reference(&workspace.store).await?;
    let keys = Arc::new(NativeKeys::default());
    let store = workspace
        .store
        .clone()
        .with_workspace_key_provider(keys.clone());
    let settings = DirectorySettings {
        selected: Some(DirectoryProvider::HamQth),
        ..DirectorySettings::default()
    };
    assert!(
        save_migrated_settings(&store, &reference, None, settings.clone(), None)
            .await
            .is_err()
    );
    assert!(!installation::edit_consumed(&store, &reference).await?);

    let (account, baseline) = AccountMetadata::initialize(
        workspace.store.account_id(),
        crate::support::id(2),
        crate::support::id(3),
    );
    let source = crate::incoming::Source {
        start: DiscoveryStart {
            source: InstalledCheckpoint {
                account: account.account,
                baseline: baseline.id,
                coverage: account.installed.clone(),
            },
            mode: WindowMode::Full,
        },
        page: DiscoveryPage {
            sequence: 0,
            requirements: vec![],
            baselines: vec![baseline],
            boundaries: vec![],
            units: vec![],
            accepted: vec![],
            support: vec![],
        },
    };
    let checkpoint = crate::incoming::Incoming::begin(&store, &source)
        .await?
        .finish(&store)
        .await?;
    assert!(
        save_migrated_settings(&workspace.store, &reference, None, settings.clone(), None)
            .await
            .is_err(),
        "the protected write cannot commit without a workspace key provider"
    );
    assert!(!installation::edit_consumed(&store, &reference).await?);
    assert!(load_settings(&store).await?.is_none());
    let SaveOutcome::Saved(record) =
        save_migrated_settings(&store, &reference, None, settings, None).await?
    else {
        anyhow::bail!("the edit should create a pending record after a full receipt");
    };
    assert_eq!(
        record.pending().map(|pending| &pending.original),
        Some(&OriginalBasis::NeverCreated {
            key: record.key(),
            checkpoint: Some(checkpoint)
        })
    );
    store.close().await?;

    let reopened =
        ClientStore::open(&workspace.path, account.account, StoreSettings::default()).await?;
    assert!(installation::edit_consumed(&reopened, &reference).await?);
    let reopened = reopened.with_workspace_key_provider(keys);
    assert_eq!(load_settings(&reopened).await?, Some(record));
    installation::retire_reference(&reopened, &reference).await?;
    assert!(!installation::edit_consumed(&reopened, &reference).await?);
    assert!(installation::existing_reference(&reopened).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn complete_legacy_basis_matching_shared_settings_stages_ordinary_edit() -> anyhow::Result<()>
{
    use clacks_client_store::{
        directory::{installation, save_migrated_settings},
        read,
    };
    use clacks_sync::{account::AccountMetadata, client::OriginalBasis};

    let workspace = crate::logbook_support::Workspace::new().await?;
    let reference = installation::reference(&workspace.store).await?;
    let store = workspace
        .store
        .clone()
        .with_workspace_key_provider(Arc::new(NativeKeys::default()));
    let original = DirectorySettings {
        selected: Some(DirectoryProvider::Qrz),
        ..DirectorySettings::default()
    };
    let shared = crate::support::accepted(
        1,
        RecordState::Live(RecordValue::DirectorySettings(Box::new(original.clone()))),
    );
    let (_, baseline) = AccountMetadata::initialize(
        crate::support::id(1),
        crate::support::id(2),
        crate::support::id(3),
    );
    let mut incoming = crate::logbook_transfer::remember(&store, &shared, baseline).await?;
    incoming.page(&store, std::slice::from_ref(&shared)).await?;
    incoming.finish(&store).await?;

    let expected = load_settings(&store)
        .await?
        .expect("the accepted record was installed");
    let outcome = save_migrated_settings(
        &store,
        &reference,
        Some(&expected),
        DirectorySettings::default(),
        Some(&original),
    )
    .await?;
    let SaveOutcome::Saved(record) = outcome else {
        anyhow::bail!("a local-only edit should save a pending change");
    };
    assert_eq!(
        record.pending().map(|pending| &pending.original),
        Some(&OriginalBasis::Accepted(shared))
    );
    assert!(installation::edit_consumed(&store, &reference).await?);
    let mut snapshot = read::snapshot(&store).await?;
    let row = snapshot
        .review_record(record.key())
        .await?
        .expect("the saved settings are reviewable");
    assert!(row.review.is_none());
    snapshot.close().await?;
    Ok(())
}

#[tokio::test]
async fn canceled_first_write_cannot_replace_another_stores_key() -> anyhow::Result<()> {
    use std::{sync::mpsc, time::Duration};
    use tokio::sync::oneshot;

    /// Pause one native write before it replaces the entry, as an OS call can stall.
    struct PausedKeys {
        keys: Arc<NativeKeys>,
        pause: Mutex<Option<Pause>>,
    }

    /// Bounded handshake with the first native write.
    struct Pause {
        entered: oneshot::Sender<()>,
        release: mpsc::Receiver<()>,
        finished: oneshot::Sender<()>,
    }

    impl WorkspaceKeyProvider for PausedKeys {
        fn load(&self, reference: &str) -> anyhow::Result<Option<Zeroizing<[u8; 32]>>> {
            self.keys.load(reference)
        }

        fn store(&self, reference: &str, key: &[u8; 32]) -> anyhow::Result<()> {
            let pause = self
                .pause
                .lock()
                .expect("the test only takes the one-shot pause")
                .take();
            if let Some(Pause {
                entered,
                release,
                finished,
            }) = pause
            {
                let _ = entered.send(());
                release.recv_timeout(Duration::from_secs(10))?;
                self.keys
                    .0
                    .lock()
                    .expect("the test key map is not poisoned")
                    .insert(reference.into(), *key);
                let _ = finished.send(());
                return Ok(());
            }
            self.keys.store(reference, key)
        }
    }

    let folder = tempfile::tempdir()?;
    let path = folder.path().join("workspace.sqlite");
    let account = crate::support::id(1);
    let keys = Arc::new(NativeKeys::default());
    let (entered, in_native_store) = oneshot::channel();
    let (release_native_store, release) = mpsc::channel();
    let (finished, native_store_finished) = oneshot::channel();
    let first = ClientStore::create(&path, account, StoreSettings::default())
        .await?
        .with_workspace_key_provider(Arc::new(PausedKeys {
            keys: keys.clone(),
            pause: Mutex::new(Some(Pause {
                entered,
                release,
                finished,
            })),
        }));
    let second = ClientStore::open(&path, account, StoreSettings::default())
        .await?
        .with_workspace_key_provider(keys);
    let abandoned =
        tokio::spawn(
            async move { save_settings(&first, None, DirectorySettings::default()).await },
        );

    tokio::time::timeout(Duration::from_secs(5), in_native_store).await??;
    abandoned.abort();
    assert!(matches!(abandoned.await, Err(error) if error.is_cancelled()));

    let retry = save_settings(&second, None, DirectorySettings::default());
    tokio::pin!(retry);
    let early = tokio::time::timeout(Duration::from_secs(1), &mut retry).await;
    release_native_store.send(())?;
    tokio::time::timeout(Duration::from_secs(5), native_store_finished).await??;
    let outcome = match early {
        Ok(result) => result?,
        Err(_) => tokio::time::timeout(Duration::from_secs(5), &mut retry).await??,
    };

    let SaveOutcome::Saved(record) = outcome else {
        anyhow::bail!("the retry should commit the first working settings");
    };
    assert_eq!(load_settings(&second).await?, Some(record));
    Ok(())
}
