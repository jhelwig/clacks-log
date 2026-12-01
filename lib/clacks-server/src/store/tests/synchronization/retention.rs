//! Retention obligations across real account storage and discovery.

use super::super::support::synchronization::{NativeAccount, qso};
use crate::store::{discovery::Source, metadata::account, synchronization};
use clacks_model::ids::QsoId;
use clacks_sync::{
    acceptance::AcceptanceDecision,
    record::{RecordId, RecordKey, RecordState, RecordValue},
};

#[tokio::test]
async fn retention_journal_pages_shared_installation_revision() -> anyhow::Result<()> {
    let native = NativeAccount::create().await?;
    let mut keys = Vec::new();
    for _ in 0..3 {
        let contact = qso(QsoId::new(), Default::default());
        let key = RecordKey {
            account: native.first.account,
            id: RecordId::Qso(contact.id()),
        };
        let change = native
            .prepare(
                &native.first,
                key,
                RecordState::Live(RecordValue::Qso(Box::new(contact))),
            )
            .await?;
        assert!(matches!(
            synchronization::accept_pending(&native.store, &native.first, &change).await?,
            AcceptanceDecision::Commit(_)
        ));
        keys.push(key);
    }

    let directory = tempfile::tempdir()?;
    let client = clacks_client_store::store::ClientStore::create(
        &directory.path().join("client.sqlite"),
        native.first.account,
        Default::default(),
    )
    .await?;
    use super::super::support::synchronization::transfer::{bind, pull, save};
    bind(&client, &native.second, None).await?;
    pull(&native.store, &native.second, &client).await?;

    let key = *keys.first().unwrap();
    let previous = clacks_client_store::save::load(&client, key)
        .await?
        .unwrap();
    let clacks_sync::record::Observation::Accepted(original) = previous.latest() else {
        anyhow::bail!("contact was not received");
    };
    let RecordState::Live(RecordValue::Qso(contact)) = original.state() else {
        anyhow::bail!("contact is not live");
    };

    let mut fields = contact.as_ref().clone().into_fields();
    fields.comment = Some("unsynchronized correction".into());
    save(
        &client,
        key,
        RecordState::Live(RecordValue::Qso(Box::new(fields.try_into()?))),
    )
    .await?;
    clacks_client_store::synchronization::prepare(&client, key).await?;

    let pending = clacks_client_store::save::load(&client, key)
        .await?
        .unwrap();
    let pending = pending.pending().unwrap().clone();

    crate::enrollment::revoke_in_store(&native.store.pool, &native.principal, native.first.actor)
        .await?;

    let checkpoint = pull(&native.store, &native.second, &client).await?;

    crate::store::retention::collect(
        &native.store,
        key.account,
        10_000,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await?;

    let mut source = Source::start(&native.store, &native.second, Some(&checkpoint)).await?;
    assert!(matches!(
        source.start.mode,
        clacks_sync::transfer::WindowMode::Incremental { .. }
    ));

    let mut receipt = clacks_client_store::transfer::begin(&client, &source.start).await?;
    let mut received = Vec::new();

    while let Some(page) = source.page(&native.store, &native.second, 1).await? {
        assert!(source.end().is_err());
        received.extend(page.requirements.iter().map(|item| item.key));
        clacks_client_store::transfer::install_page(&client, &mut receipt, &page).await?;
        assert_eq!(
            clacks_client_store::synchronization::state(&client)
                .await?
                .checkpoint
                .as_ref(),
            Some(&checkpoint)
        );
    }

    let installed =
        clacks_client_store::transfer::complete(&client, &receipt, &source.end()?).await?;
    assert_eq!(
        clacks_client_store::synchronization::state(&client)
            .await?
            .checkpoint
            .as_ref(),
        Some(&installed)
    );

    synchronization::acknowledge(&native.store, &native.second, &installed).await?;

    assert_ne!(installed.baseline, checkpoint.baseline);

    received.sort();
    keys.sort();
    assert_eq!(received, keys);
    assert_eq!(source.end()?.pages, 3);

    let after = clacks_client_store::save::load(&client, key)
        .await?
        .unwrap();

    let after = after.pending().unwrap();
    assert_eq!(after.original, pending.original);
    assert_eq!(after.working, pending.working);

    // A projected stamp settles the old exact precondition under the existing
    // retry policy; the user's values and comparison basis must survive it.
    assert!(after.prepared.is_none());

    let clacks_client_store::synchronization::PrepareOutcome::Core(preparation) =
        clacks_client_store::synchronization::prepare(&client, key).await?
    else {
        anyhow::bail!("pending correction lost its enrollment");
    };
    let clacks_sync::client::Preparation::Ready { change, .. } = *preparation else {
        anyhow::bail!("equivalent projection prevented preparation");
    };

    assert_eq!(change.state(), &pending.working);
    let previous = pending.prepared.as_ref().unwrap();
    let actor = clacks_sync::clock::ClockActor::Client(native.second.actor);
    assert!(change.vector().component(actor) > previous.vector().component(actor));

    let mut snapshot = clacks_client_store::read::snapshot(&client).await?;
    assert!(snapshot.review_record(key).await?.unwrap().review.is_none());
    snapshot.close().await?;

    let mut overtaken = Source::start(&native.store, &native.second, Some(&checkpoint)).await?;

    crate::store::retention::collect(
        &native.store,
        native.first.account,
        1,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await?;
    assert!(
        overtaken
            .page(&native.store, &native.second, 1)
            .await
            .is_err(),
        "removing part of one revision invalidates its entire incremental interval"
    );
    assert!(matches!(
        Source::start(&native.store, &native.second, Some(&checkpoint))
            .await?
            .start
            .mode,
        clacks_sync::transfer::WindowMode::Full
    ));

    Ok(())
}

#[tokio::test]
async fn retention_installation_preserves_versions_and_is_idle_stable() -> anyhow::Result<()> {
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshot = recorder.snapshotter();
    let _metrics = metrics::set_default_local_recorder(&recorder);

    let native = NativeAccount::create().await?;

    let contact = qso(QsoId::new(), Default::default());
    let key = RecordKey {
        account: native.first.account,
        id: RecordId::Qso(contact.id()),
    };
    let change = native
        .prepare(
            &native.first,
            key,
            RecordState::Live(RecordValue::Qso(Box::new(contact))),
        )
        .await?;
    let AcceptanceDecision::Commit(original) =
        synchronization::accept_pending(&native.store, &native.first, &change).await?
    else {
        anyhow::bail!("QSO not accepted");
    };

    crate::enrollment::revoke_in_store(&native.store.pool, &native.principal, native.first.actor)
        .await?;

    let mut read = native.store.pool.acquire().await?;
    let before = account::load(&mut read, key.account).await?;
    drop(read);

    synchronization::acknowledge(
        &native.store,
        &native.second,
        &synchronization::checkpoint(&before),
    )
    .await?;

    let stop = tokio_util::sync::CancellationToken::new();
    let (first, concurrent) = tokio::join!(
        crate::store::retention::collect(&native.store, key.account, 10_000, &stop),
        crate::store::retention::collect(&native.store, key.account, 10_000, &stop),
    );
    first?;
    concurrent?;

    let mut read = native.store.pool.acquire().await?;

    let installed = account::load(&mut read, key.account).await?;
    let evidence = account::interpretation(&mut read, key.account).await?;
    let clacks_sync::record::Observation::Accepted(projected) =
        synchronization::context::observation(&mut read, &installed, key, None).await?
    else {
        anyhow::bail!("current QSO disappeared");
    };
    assert_eq!(original.accepted.state(), projected.state());
    assert_eq!(
        original.accepted.stamp.accepted_at(),
        projected.stamp.accepted_at()
    );
    assert_eq!(
        clacks_sync::compare::compare_records(&original.accepted, &projected, &evidence.view())?,
        clacks_sync::compare::RecordRelation::SameVersion
    );
    assert_eq!(installed.head.revision, before.head.revision + 1);

    assert_ne!(installed.baseline, before.baseline);
    drop(read);

    let returned = synchronization::receipt::receive(
        &native.store,
        &native.second,
        &clacks_sync::transfer::discovery::DiscoveryPage {
            sequence: 0,
            requirements: vec![],
            accepted: vec![original.accepted.clone()],
            support: vec![],
            baselines: evidence.baselines,
            boundaries: vec![],
            units: vec![],
        },
    )
    .await?;
    assert!(returned.reviews.is_empty());

    crate::store::retention::collect(
        &native.store,
        key.account,
        10_000,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await?;

    let mut read = native.store.pool.acquire().await?;
    assert_eq!(
        account::load(&mut read, key.account).await?,
        installed,
        "idle collection must not create a revision feedback loop"
    );

    let captured = snapshot.snapshot().into_vec();
    for (name, expected) in [
        (
            crate::store::retention::SYNC_JOURNAL_PRUNE_DURATION_SECONDS_METRIC,
            "unchanged",
        ),
        (
            crate::store::retention::SYNC_METADATA_RECLAIM_DURATION_SECONDS_METRIC,
            "reclaimed",
        ),
        (
            crate::store::retention::SYNC_METADATA_RECLAIM_DURATION_SECONDS_METRIC,
            "unchanged",
        ),
    ] {
        assert!(
            captured
                .iter()
                .any(|(key, _, _, _)| key.key().name() == name
                    && key
                        .key()
                        .labels()
                        .any(|label| label.key() == "outcome" && label.value() == expected)),
            "missing {name} outcome {expected}"
        );
    }

    for (key, _, _, value) in &captured {
        if key.key().name().starts_with("clacks_sync_baseline_") {
            eprintln!(
                "{} {:?}: {value:?}",
                key.key().name(),
                key.key().labels().collect::<Vec<_>>()
            );
        }
    }

    let (key, _, _, count) = captured
        .iter()
        .find(|(key, _, _, _)| key.key().name() == "clacks_sync_baseline_contexts_converted_total")
        .unwrap();
    assert_eq!(key.key().labels().count(), 0);
    assert!(matches!(
        count,
        metrics_util::debugging::DebugValue::Counter(1)
    ));

    Ok(())
}

#[tokio::test]
async fn retention_prunes_installations_and_returns_below_floor() -> anyhow::Result<()> {
    use clacks_sync::transfer::WindowMode;
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshot = recorder.snapshotter();
    let _metrics = metrics::set_default_local_recorder(&recorder);

    let native = NativeAccount::create().await?;

    let mut read = native.store.pool.acquire().await?;
    let initial = account::load(&mut read, native.first.account).await?;
    drop(read);

    let checkpoint = synchronization::checkpoint(&initial);
    let mut checkpoints = Vec::new();
    let mut oldest = None;

    for _ in 0..5 {
        let contact = qso(QsoId::new(), Default::default());
        let key = RecordKey {
            account: native.first.account,
            id: RecordId::Qso(contact.id()),
        };
        let change = native
            .prepare(
                &native.first,
                key,
                RecordState::Live(RecordValue::Qso(Box::new(contact))),
            )
            .await?;
        let AcceptanceDecision::Commit(commit) =
            synchronization::accept_pending(&native.store, &native.first, &change).await?
        else {
            anyhow::bail!("new QSO was not accepted");
        };
        checkpoints.push(synchronization::checkpoint(&commit.next_account));
        oldest.get_or_insert(commit.accepted);
    }

    let oldest = oldest.unwrap();
    let RecordState::Live(RecordValue::Qso(contact)) = oldest.state() else {
        panic!("live QSO");
    };

    let mut fields = contact.as_ref().clone().into_fields();
    fields.comment = Some("a later correction".into());
    accept(
        &native,
        oldest.key(),
        RecordState::Live(RecordValue::Qso(Box::new(fields.try_into()?))),
    )
    .await?;

    let mut in_flight = Source::start(&native.store, &native.second, Some(&checkpoint)).await?;
    assert!(matches!(
        in_flight.start.mode,
        WindowMode::Incremental { .. }
    ));

    crate::store::retention::collect(
        &native.store,
        native.first.account,
        3,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await?;

    let mut boundaries = checkpoints.iter().skip(1);
    let before_cutoff = boundaries.next().unwrap();
    let cutoff = boundaries.next().unwrap();
    assert!(matches!(
        Source::start(&native.store, &native.second, Some(before_cutoff))
            .await?
            .start
            .mode,
        WindowMode::Full
    ));

    let mut retained = Source::start(&native.store, &native.second, Some(cutoff)).await?;
    assert!(matches!(
        retained.start.mode,
        WindowMode::Incremental { .. }
    ));

    let mut retained_entries = 0;

    while let Some(page) = retained.page(&native.store, &native.second, 1).await? {
        retained_entries += page.requirements.len();
    }

    assert_eq!(retained_entries, 3);
    assert!(snapshot.snapshot().into_vec().iter().any(|(key, _, _, _)| {
        key.key().name() == crate::store::retention::SYNC_JOURNAL_PRUNE_DURATION_SECONDS_METRIC
            && key
                .key()
                .labels()
                .any(|label| label.key() == "outcome" && label.value() == "pruned")
    }));

    let mut read = native.store.pool.acquire().await?;
    assert!(
        synchronization::context::exact(
            &mut read,
            &clacks_sync::service::VersionReference::from(&oldest),
            None
        )
        .await?
        .is_none(),
        "preserving ordering does not pin the obsolete QSO body"
    );
    drop(read);
    assert!(
        in_flight
            .page(&native.store, &native.second, 1)
            .await
            .is_err()
    );
    assert!(in_flight.end().is_err());

    let mut retry = Source::start(&native.store, &native.second, Some(&checkpoint)).await?;
    assert!(matches!(retry.start.mode, WindowMode::Full));
    let mut qsos = 0;

    while let Some(page) = retry.page(&native.store, &native.second, 2).await? {
        qsos += page
            .accepted
            .iter()
            .filter(|value| matches!(value.key().id, RecordId::Qso(_)))
            .count();
    }
    assert_eq!(qsos, 5);

    Ok(())
}

async fn accept(
    native: &NativeAccount,
    key: RecordKey,
    state: RecordState,
) -> anyhow::Result<clacks_sync::record::AcceptedRecord> {
    let proposal = native.prepare(&native.first, key, state).await?;
    let AcceptanceDecision::Commit(commit) =
        synchronization::accept_pending(&native.store, &native.first, &proposal).await?
    else {
        anyhow::bail!("retention fixture change was not accepted");
    };

    Ok(commit.accepted)
}

#[tokio::test]
async fn retention_reclaims_bodies_without_losing_obligations() -> anyhow::Result<()> {
    use clacks_sync::{record::Observation, service::VersionReference};

    let telemetry = std::env::var_os("CLACKS_TELEMETRY_ACCEPTANCE")
        .map(|_| crate::telemetry::init(true))
        .transpose()?;
    let mut native = NativeAccount::create().await?;

    let mut read = native.store.pool.acquire().await?;
    let before = account::load(&mut read, native.first.account).await?;
    drop(read);

    let initial_checkpoint = synchronization::checkpoint(&before);
    let mut old = Vec::new();
    let mut deleted = None;

    for remove in [false, true] {
        let contact = qso(QsoId::new(), Default::default());
        let key = RecordKey {
            account: native.first.account,
            id: RecordId::Qso(contact.id()),
        };
        old.push(
            accept(
                &native,
                key,
                RecordState::Live(RecordValue::Qso(Box::new(contact.clone()))),
            )
            .await?,
        );
        let next = if remove {
            RecordState::Deleted
        } else {
            let mut fields = contact.into_fields();
            fields.comment = Some("corrected on-air information".into());
            RecordState::Live(RecordValue::Qso(Box::new(fields.try_into()?)))
        };
        let accepted = accept(&native, key, next).await?;
        if remove {
            deleted = Some(accepted);
        }
    }

    let deleted = deleted.unwrap();

    crate::enrollment::revoke_in_store(&native.store.pool, &native.principal, native.first.actor)
        .await?;

    let mut read = native.store.pool.acquire().await?;
    let state = account::load(&mut read, native.first.account).await?;
    drop(read);

    synchronization::acknowledge(
        &native.store,
        &native.second,
        &synchronization::checkpoint(&state),
    )
    .await?;

    // Hold connection recycling until collection finishes, so a queued
    // rollback cannot release the pruning lock before reclamation starts.
    let recycling = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let released = recycling.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .min_connections(2)
        .max_connections(8)
        .after_release(move |_, _| {
            let released = released.clone();
            Box::pin(async move {
                let _ = released.acquire().await;
                Ok(true)
            })
        })
        .connect(&std::env::var("CLACKS_TEST_RUNTIME_DATABASE_URL")?)
        .await?;
    native.store = crate::store::AccountStore::new(pool);

    crate::store::retention::collect(
        &native.store,
        native.first.account,
        10_000,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await?;
    recycling.close();

    let mut read = native.store.pool.acquire().await?;
    for obsolete in &old {
        assert!(
            synchronization::context::exact(&mut read, &VersionReference::from(obsolete), None)
                .await?
                .is_none(),
            "a journal descriptor must not root an otherwise unused QSO body"
        );
    }
    assert!(
        synchronization::context::exact(&mut read, &VersionReference::from(&deleted), None)
            .await?
            .is_none(),
        "an equivalent current tombstone replaces the old envelope representation"
    );

    let current = account::load(&mut read, native.first.account).await?;
    assert!(
        matches!(synchronization::context::observation(&mut read, &current, deleted.key(), None).await?, Observation::Accepted(value) if matches!(value.state(), RecordState::Deleted))
    );
    drop(read);

    let mut source =
        Source::start(&native.store, &native.second, Some(&initial_checkpoint)).await?;
    let mut requirements = Vec::new();

    while let Some(page) = source.page(&native.store, &native.second, 1).await? {
        requirements.extend(page.requirements);
    }

    for original in old {
        assert!(
            requirements
                .iter()
                .any(|required| required.key == original.key()
                    && required.stamp.accepted_at() == original.stamp.accepted_at()
                    && !required.deleted)
        );
    }
    assert!(
        requirements
            .iter()
            .any(|required| required.key == deleted.key()
                && required.stamp.accepted_at() == deleted.stamp.accepted_at()
                && required.deleted)
    );

    if let Some(telemetry) = telemetry {
        tokio::task::spawn_blocking(move || telemetry.shutdown()).await??;
    }
    Ok(())
}
