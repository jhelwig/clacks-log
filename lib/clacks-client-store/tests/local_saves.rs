use crate::support;
use clacks_client_store::{
    save::{self, SaveOutcome},
    store::{ClientStore, StoreSettings},
};
use clacks_sync::{client::OriginalBasis, record::RecordState};
use support::{contact, id, qso, qso_key};

#[tokio::test]
async fn new_creation_before_first_receipt_keeps_known_absence() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("workspace.sqlite");
    let store = ClientStore::create(&file, id(1), StoreSettings::default()).await?;
    let original = qso(id(10));
    let key = qso_key(original.id());
    let SaveOutcome::Saved(first) =
        save::save(&store, key, None, contact(original.clone())).await?
    else {
        panic!("new local save expected")
    };
    assert!(matches!(
        first.pending().as_ref().unwrap().original,
        OriginalBasis::NeverCreated {
            checkpoint: None,
            ..
        }
    ));
    assert!(first.pending().as_ref().unwrap().prepared.is_none());
    let mut changed = original.clone();
    support::edit(&mut changed, |changed| {
        changed.comment = Some("intervening edit".into());
        Ok(())
    });
    let SaveOutcome::Saved(second) =
        save::save(&store, key, Some(&first), contact(changed.clone())).await?
    else {
        panic!("edit expected")
    };
    let stale = save::save(&store, key, Some(&first), contact(original)).await?;
    assert_eq!(
        stale,
        SaveOutcome::Stale {
            current: Some(second.clone())
        }
    );
    assert_eq!(
        save::save(&store, key, Some(&second), contact(changed)).await?,
        SaveOutcome::Unchanged(second.clone())
    );
    store.close().await?;
    let store = ClientStore::open(&file, id(1), StoreSettings::default()).await?;
    assert_eq!(save::load(&store, key).await?, Some(second.clone()));
    let SaveOutcome::Saved(deleted) =
        save::save(&store, key, Some(&second), RecordState::Deleted).await?
    else {
        panic!("deletion expected")
    };
    assert_eq!(deleted.working_state(), Some(&RecordState::Deleted));
    assert!(matches!(
        save::save(&store, key, Some(&second), contact(qso(id(10)))).await?,
        SaveOutcome::Stale { .. }
    ));
    store.close().await?;
    Ok(())
}

#[tokio::test]
async fn import_rejects_stale_basis_and_rolls_back_invalid_assertion() -> anyhow::Result<()> {
    use clacks_client_store::save::import::{
        ImportRowError, ImportRowOutcome, ResolvedImportRow, apply_import_row,
    };
    use clacks_model::service::{
        destination::Service,
        evidence::{ImportedClaim, ServicePayload, ServiceRecordId},
    };
    use clacks_sync::record::{RecordId, RecordKey, RecordValue};

    let directory = tempfile::tempdir()?;
    let store = ClientStore::create(
        &directory.path().join("workspace.sqlite"),
        id(1),
        StoreSettings::default(),
    )
    .await?;
    let original = qso(id(10));
    let key = qso_key(original.id());
    let SaveOutcome::Saved(first) =
        save::save(&store, key, None, contact(original.clone())).await?
    else {
        anyhow::bail!("Saving a new contact should establish its first basis");
    };
    let mut changed = original;
    support::edit(&mut changed, |fields| {
        fields.comment = Some("intervening edit".into());
        Ok(())
    });
    let SaveOutcome::Saved(current) =
        save::save(&store, key, Some(&first), contact(changed.clone())).await?
    else {
        anyhow::bail!("The intervening edit should save against the current basis");
    };
    let mut proposed = changed;
    support::edit(&mut proposed, |fields| {
        fields.comment = Some("proposed import edit".into());
        Ok(())
    });
    assert_eq!(
        apply_import_row(
            &store,
            ResolvedImportRow {
                expected: Some(&first),
                qso: proposed.clone(),
                assertions: vec![],
            },
        )
        .await?,
        ImportRowOutcome::Stale,
    );
    assert_eq!(save::load(&store, key).await?.as_ref(), Some(&current));

    let imported = |contact: &_, assertion| {
        let RecordState::Live(RecordValue::Service(record)) =
            support::service::imported(contact, assertion, Service::Lotw, ImportedClaim::Uploaded)?
        else {
            anyhow::bail!("The fixture should return a live service record");
        };
        let ServicePayload::Imported(assertion) = record.payload else {
            anyhow::bail!("The fixture should return an imported assertion");
        };
        Ok::<_, anyhow::Error>(*assertion)
    };
    let valid = imported(&proposed, 20)?;
    let wrong_contact = imported(&qso(id(11)), 21)?;
    let assertion_ids = [valid.id, wrong_contact.id];
    let error = apply_import_row(
        &store,
        ResolvedImportRow {
            expected: Some(&current),
            qso: proposed,
            assertions: vec![valid, wrong_contact],
        },
    )
    .await
    .expect_err("The second assertion belongs to a different contact");
    assert!(matches!(
        error.downcast_ref::<ImportRowError>(),
        Some(ImportRowError::AssertionForAnotherContact)
    ));
    assert_eq!(
        error.to_string(),
        "Import assertion belongs to another contact"
    );
    assert_eq!(save::load(&store, key).await?, Some(current));
    for id in assertion_ids {
        let key = RecordKey {
            account: store.account_id(),
            id: RecordId::Service(ServiceRecordId::Assertion(id)),
        };
        assert_eq!(save::load(&store, key).await?, None);
    }

    store.close().await?;
    Ok(())
}
