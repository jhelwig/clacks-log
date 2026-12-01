//! A retained competing recovery value is evidence for review, not recovered-prefix coverage.

use super::super::support::synchronization::{NativeAccount, qso};
use crate::store::{
    metadata::account,
    synchronization::{self, receipt},
};
use clacks_model::ids::QsoId;
use clacks_sync::{
    acceptance::{AcceptanceDecision, AcceptanceInput},
    lineage::{BoundaryKind, Coverage, TimelineBoundary},
    record::{Observation, RecordId, RecordKey, RecordState, RecordValue},
    service::VersionReference,
    transfer::{
        WindowMode,
        discovery::{DiscoveryEnd, DiscoveryPage, DiscoveryStart},
        receipt::{ReceiptState, register_page},
    },
};

#[tokio::test]
async fn unresolved_return_does_not_certify_the_old_prefix() -> anyhow::Result<()> {
    retires_after_resolution(false).await
}

#[tokio::test]
async fn late_recovery_evidence_reclaims_the_covered_alternative() -> anyhow::Result<()> {
    retires_after_resolution(true).await
}

/// Exercise the same unresolved return with either an accepted resolution or delayed evidence.
async fn retires_after_resolution(late_evidence: bool) -> anyhow::Result<()> {
    let native = NativeAccount::create().await?;
    let base = qso(QsoId::new(), Default::default());
    let key = RecordKey {
        account: native.first.account,
        id: RecordId::Qso(base.id()),
    };
    let create = native
        .prepare(
            &native.first,
            key,
            RecordState::Live(RecordValue::Qso(Box::new(base.clone()))),
        )
        .await?;
    let AcceptanceDecision::Commit(original) =
        synchronization::accept_pending(&native.store, &native.first, &create).await?
    else {
        anyhow::bail!("the initial contact should be accepted");
    };
    let mut fields = base.clone().into_fields();
    fields.comment = Some("Before restore".into());
    let change = native
        .prepare(
            &native.first,
            key,
            RecordState::Live(RecordValue::Qso(Box::new(fields.try_into()?))),
        )
        .await?;
    let mut tx = native.store.pool.begin().await?;
    let before = account::load(&mut tx, key.account).await?;
    let membership = crate::enrollment::membership::snapshot(&mut tx, &before).await?;
    let interpretation = account::interpretation(&mut tx, key.account).await?;
    tx.commit().await?;
    let AcceptanceDecision::Commit(lost) = clacks_sync::acceptance::plan_acceptance(
        &change,
        &AcceptanceInput {
            account: &before,
            membership: &membership,
            current: &Observation::Accepted(original.accepted),
            references: &[],
            destination_registry: None,
            bindings: &[],
        },
        &interpretation.view(),
    )?
    else {
        anyhow::bail!("the contact edit should be acceptable before the restore");
    };
    let source = synchronization::checkpoint(&lost.next_account);
    synchronization::recovery::negotiate(
        &native.store,
        &native.first,
        Some(&source),
        &interpretation.baselines,
        Some(&interpretation.lineage),
    )
    .await?;
    let mut fields = base.into_fields();
    fields.comment = Some("Competing restored edit".into());
    let restored_writer = if late_evidence {
        // The two branches preserve the same actor's contact context, so the later coverage
        // proof can establish ordering without inventing a previously missing client edit.
        &native.first
    } else {
        &native.second
    };
    let change = native
        .prepare(
            restored_writer,
            key,
            RecordState::Live(RecordValue::Qso(Box::new(fields.try_into()?))),
        )
        .await?;
    let AcceptanceDecision::Commit(restored) =
        synchronization::accept_pending(&native.store, restored_writer, &change).await?
    else {
        anyhow::bail!("the restored account should accept its competing edit");
    };
    let start = DiscoveryStart {
        source: source.clone(),
        mode: WindowMode::Full,
    };
    let page = DiscoveryPage {
        sequence: 0,
        requirements: vec![],
        accepted: vec![lost.accepted.clone()],
        support: vec![],
        baselines: interpretation.baselines,
        boundaries: vec![],
        units: vec![],
    };
    let received = receipt::receive(&native.store, &native.first, &page).await?;
    assert_eq!(received.reviews.len(), 1);
    let mut registered = register_page(&ReceiptState::begin(&start)?, &page)?;
    registered.staged = received
        .staged
        .iter()
        .map(clacks_sync::service::VersionReference::from)
        .collect();
    registered.completed_units = received.completed_units;
    assert!(
        !receipt::complete_return(
            &native.store,
            &native.first,
            &registered,
            &DiscoveryEnd {
                source: source.clone(),
                pages: 1
            }
        )
        .await?
    );
    let mut tx = native.store.pool.begin().await?;
    let after = account::load(&mut tx, key.account).await?;
    assert!(
        !after.installed.covers(lost.accepted.stamp.accepted_at()),
        "receiving the unresolved contact does not certify the pre-restore prefix"
    );
    tx.commit().await?;
    let mut discovery =
        crate::store::discovery::Source::start(&native.store, &native.first, None).await?;
    let mut historical = Vec::new();
    let mut heads = Vec::new();

    while let Some(page) = discovery.page(&native.store, &native.first, 64).await? {
        heads.extend(page.accepted);
        historical.extend(page.support);
    }
    assert!(historical.contains(&lost.accepted));
    assert!(!heads.contains(&lost.accepted));
    assert!(heads.iter().any(|value| value.key() == key));

    let stop = tokio_util::sync::CancellationToken::new();
    crate::store::retention::collect(&native.store, key.account, 1, &stop).await?;
    let mut tx = native.store.pool.begin().await?;
    assert!(
        synchronization::context::exact(&mut tx, &VersionReference::from(&lost.accepted), None)
            .await?
            .is_some(),
        "collection must preserve the unresolved recovery alternative"
    );
    let mut interpretation = account::interpretation(&mut tx, key.account).await?;
    tx.commit().await?;

    if late_evidence {
        let returned_at = lost.accepted.stamp.accepted_at();
        interpretation.lineage.add_boundary(TimelineBoundary {
            at: restored.accepted.stamp.accepted_at(),
            includes: Coverage::from_entries([(returned_at.timeline, returned_at.revision)])?,
            kind: BoundaryKind::RecoveredCoverage,
        })?;
        synchronization::recovery::negotiate(
            &native.store,
            &native.first,
            None,
            &[],
            Some(&interpretation.lineage),
        )
        .await?;
        assert!(
            receipt::complete_return(
                &native.store,
                &native.first,
                &registered,
                &DiscoveryEnd { source, pages: 1 },
            )
            .await?,
            "the later ordering evidence lets the same head represent the returned record"
        );
    } else {
        let review = received
            .reviews
            .first()
            .ok_or_else(|| anyhow::anyhow!("the returned edit requires review"))?;
        let clacks_sync::client::Preparation::Ready { change, .. } =
            clacks_sync::client::preparation::prepare_change(
                &clacks_sync::client::preparation::resolve_review(
                    review,
                    review.local.clone(),
                    &interpretation.view(),
                )?,
                native.first.actor,
                &clacks_sync::client::LocalCounter {
                    actor: native.first.actor,
                    high_water: 0,
                },
                &[],
                &interpretation.view(),
            )?
        else {
            anyhow::bail!("the reviewed resolution should be ready for acceptance");
        };
        assert!(matches!(
            synchronization::accept_pending(&native.store, &native.first, &change).await?,
            AcceptanceDecision::Commit(_)
        ));
    }
    let mut discovery =
        crate::store::discovery::Source::start(&native.store, &native.first, None).await?;
    while let Some(page) = discovery.page(&native.store, &native.first, 64).await? {
        assert!(!page.support.contains(&lost.accepted));
    }

    crate::store::retention::collect(&native.store, key.account, 1, &stop).await?;
    let mut tx = native.store.pool.begin().await?;
    assert!(
        synchronization::context::exact(&mut tx, &VersionReference::from(&lost.accepted), None)
            .await?
            .is_none(),
        "covered recovery evidence without an exact dependency is reclaimable"
    );
    tx.commit().await?;

    Ok(())
}

#[tokio::test]
async fn accepted_tail_witness_forks_without_certifying_its_prefix() -> anyhow::Result<()> {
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
    let mut tx = native.store.pool.begin().await?;
    let before = account::load(&mut tx, key.account).await?;
    let membership = crate::enrollment::membership::snapshot(&mut tx, &before).await?;
    let interpretation = account::interpretation(&mut tx, key.account).await?;
    tx.commit().await?;

    let current = Observation::Absent {
        key,
        checkpoint: synchronization::checkpoint(&before),
    };
    let AcceptanceDecision::Commit(lost) = clacks_sync::acceptance::plan_acceptance(
        &change,
        &AcceptanceInput {
            account: &before,
            membership: &membership,
            current: &current,
            references: &[],
            destination_registry: None,
            bindings: &[],
        },
        &interpretation.view(),
    )?
    else {
        panic!("pre-restore acceptance")
    };
    let page = DiscoveryPage {
        sequence: 0,
        requirements: vec![],
        accepted: vec![lost.accepted.clone()],
        support: vec![],
        baselines: interpretation.baselines,
        boundaries: vec![],
        units: vec![],
    };
    let received = receipt::receive(&native.store, &native.first, &page).await?;
    assert_eq!(received.represented_count, 1);
    let mut tx = native.store.pool.begin().await?;
    let restored = account::load(&mut tx, key.account).await?;
    assert_ne!(restored.head.timeline, before.head.timeline);
    assert!(!restored.installed.covers(lost.accepted.stamp.accepted_at()));
    assert!(
        matches!(synchronization::context::observation(&mut tx, &restored, key, None).await?, Observation::Accepted(value) if value == lost.accepted)
    );
    tx.commit().await?;
    for _ in 0..4 {
        let contact = qso(QsoId::new(), Default::default());
        let next_key = RecordKey {
            account: key.account,
            id: RecordId::Qso(contact.id()),
        };
        let proposal = native
            .prepare(
                &native.first,
                next_key,
                RecordState::Live(RecordValue::Qso(Box::new(contact))),
            )
            .await?;
        assert!(matches!(
            synchronization::accept_pending(&native.store, &native.first, &proposal).await?,
            AcceptanceDecision::Commit(_)
        ));
    }

    crate::store::retention::collect(
        &native.store,
        key.account,
        3,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await?;

    let mut older = crate::store::discovery::Source::start(
        &native.store,
        &native.first,
        Some(&synchronization::checkpoint(&restored)),
    )
    .await?;
    assert!(
        matches!(older.start.mode, WindowMode::Full),
        "the pruned installation requires full reconciliation"
    );

    let mut recovered = None;

    while let Some(page) = older.page(&native.store, &native.first, 2).await? {
        recovered =
            recovered.or_else(|| page.accepted.into_iter().find(|value| value.key() == key));
    }
    older.end()?;
    assert_eq!(
        recovered.as_ref(),
        Some(&lost.accepted),
        "full reconciliation preserves original acceptance context"
    );

    Ok(())
}

#[tokio::test]
async fn exact_historical_support_does_not_replace_deleted_current_heads() -> anyhow::Result<()> {
    use crate::store::tests::support::synchronization::{NativeAccount, qso};
    use clacks_model::{
        ids::{AssociationId, DestinationId, OperationId, QsoId},
        service::{
            destination::{Destination, ExternalRecordKey, RemoteCollection, RemoteRecordId},
            evidence::{
                ServicePayload,
                download::DownloadControl,
                processing::{AssociationState, ExternalAssociation},
            },
        },
    };
    use clacks_sync::{
        acceptance::AcceptanceDecision,
        record::{AcceptedRecord, RecordId, RecordKey, RecordState, RecordValue},
        service::{
            ServiceRecord, ServiceSupport, SupportRequirement, VersionReference,
            operation::CoupledRequirement,
        },
        transfer::discovery::DiscoveryPage,
    };

    async fn accept(
        native: &NativeAccount,
        key: RecordKey,
        state: RecordState,
    ) -> anyhow::Result<AcceptedRecord> {
        let change = native.prepare(&native.first, key, state).await?;
        let AcceptanceDecision::Commit(commit) =
            crate::store::synchronization::accept_pending(&native.store, &native.first, &change)
                .await?
        else {
            anyhow::bail!("valid fixture proposal was not accepted");
        };
        Ok(commit.accepted)
    }

    let native = NativeAccount::create().await?;
    let qso_id = QsoId::new();
    let qso_key = RecordKey {
        account: native.first.account,
        id: RecordId::Qso(qso_id),
    };
    let old_qso = accept(
        &native,
        qso_key,
        RecordState::Live(RecordValue::Qso(Box::new(qso(qso_id, Default::default())))),
    )
    .await?;
    let destination = Destination {
        id: DestinationId::new(),
        collection: RemoteCollection::Qrz {
            book_id: Some("7".parse()?),
        },
        description: "QRZ logbook".into(),
    };
    let association = ExternalAssociation {
        id: AssociationId::new(),
        external: ExternalRecordKey {
            destination: destination.id,
            record: RemoteRecordId::Qrz("8".parse()?),
        },
        qso: qso_id,
        state: AssociationState::Active,
    };
    let payload = ServicePayload::Association(association.clone());
    let association_key = RecordKey {
        account: native.first.account,
        id: RecordId::Service(payload.id()),
    };
    let old_association = accept(
        &native,
        association_key,
        RecordState::Live(RecordValue::Service(Box::new(ServiceRecord {
            payload,
            support: ServiceSupport {
                destination: Some(destination.clone()),
                ..Default::default()
            },
        }))),
    )
    .await?;
    accept(&native, qso_key, RecordState::Deleted).await?;
    let deleted_association = accept(
        &native,
        association_key,
        RecordState::Live(RecordValue::Service(Box::new(ServiceRecord {
            payload: ServicePayload::Association(ExternalAssociation {
                state: AssociationState::DeletedQso,
                ..association
            }),
            support: ServiceSupport {
                destination: Some(destination.clone()),
                ..Default::default()
            },
        }))),
    )
    .await?;

    let payload = ServicePayload::Download(DownloadControl::new(destination.id)?);
    let control_key = RecordKey {
        account: native.first.account,
        id: RecordId::Service(payload.id()),
    };
    let control = accept(
        &native,
        control_key,
        RecordState::Live(RecordValue::Service(Box::new(ServiceRecord {
            payload,
            support: ServiceSupport {
                destination: Some(destination),
                required: vec![
                    SupportRequirement::ExactFact(VersionReference::from(&old_association)),
                    SupportRequirement::CoveredEffect(VersionReference::from(&old_qso)),
                ],
                ..Default::default()
            },
        }))),
    )
    .await?;
    let mut read = native.store.pool.begin().await?;
    let interpretation =
        crate::store::metadata::account::interpretation(&mut read, native.first.account).await?;
    read.commit().await?;

    let operation = OperationId::new();
    let result = receipt::receive(
        &native.store,
        &native.first,
        &DiscoveryPage {
            sequence: 0,
            requirements: vec![],
            accepted: vec![old_association.clone(), control.clone()],
            support: vec![],
            baselines: interpretation.baselines,
            boundaries: vec![],
            units: vec![CoupledRequirement {
                id: operation,
                members: [&old_qso, &old_association]
                    .into_iter()
                    .map(VersionReference::from)
                    .collect(),
            }],
        },
    )
    .await?;
    assert!(
        result.staged.is_empty(),
        "an old effect covered by deletion must not wait on its historical active value"
    );
    assert!(result.completed_units.contains(&operation));
    assert_eq!(result.represented_count, 2);
    assert!(result.reviews.is_empty());

    let mut read = native.store.pool.begin().await?;

    let current = account::load(&mut read, native.first.account).await?;
    assert!(
        matches!(synchronization::context::observation(&mut read, &current, deleted_association.key(), None).await?, Observation::Accepted(value) if value == deleted_association)
    );
    assert!(
        matches!(synchronization::context::observation(&mut read, &current, qso_key, None).await?, Observation::Accepted(value) if matches!(value.state(), RecordState::Deleted))
    );
    read.commit().await?;

    let RecordState::Live(RecordValue::Service(mut changed)) = control.state().clone() else {
        panic!("download coordination");
    };
    let ServicePayload::Download(download) = &mut changed.payload else {
        panic!("download coordination");
    };
    download
        .progress
        .push(clacks_model::service::evidence::download::StreamProgress {
            query: clacks_model::service::evidence::observation::QueryIdentity {
                destination: download.destination,
                stream: clacks_model::service::evidence::observation::QueryStream::Qrz,
                selected_fields: ["CALL".into()].into(),
                own_call: None,
                since: None,
            },
            watermark: Some(clacks_model::scalar::UtcSecond::from_unix_seconds(1)),
        });
    accept(
        &native,
        control_key,
        RecordState::Live(RecordValue::Service(changed)),
    )
    .await?;

    crate::store::retention::collect(
        &native.store,
        native.first.account,
        10_000,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await?;

    let mut read = native.store.pool.acquire().await?;
    assert!(
        crate::store::synchronization::context::exact(
            &mut read,
            &VersionReference::from(&control),
            None
        )
        .await?
        .is_none(),
        "obsolete coordination snapshots are not distinct immutable evidence"
    );
    assert!(
        crate::store::synchronization::context::exact(
            &mut read,
            &VersionReference::from(&old_qso),
            None
        )
        .await?
        .is_none()
    );
    assert!(
        crate::store::synchronization::context::exact(
            &mut read,
            &VersionReference::from(&old_association),
            None
        )
        .await?
        .is_some()
    );
    drop(read);

    let mut source =
        crate::store::discovery::Source::start(&native.store, &native.first, None).await?;
    let mut transferred_support = Vec::new();

    while let Some(page) = source.page(&native.store, &native.first, 100).await? {
        transferred_support.extend(page.support);
    }
    assert!(
        transferred_support.contains(&old_association),
        "a genuine exact fact stays available"
    );
    assert!(
        !transferred_support.contains(&old_qso),
        "the accepted deletion already covers the old QSO effect"
    );

    Ok(())
}
