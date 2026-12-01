//! Query reporting and cancellation at the runtime's actual admission boundary.

use super::*;
async fn execute(store: ClientStore, request: SettingsRequest) -> Option<Completion> {
    super::execute(
        store,
        request,
        None,
        tokio::sync::watch::channel(()).0,
        &Default::default(),
    )
    .await
}

use clacks_client_store::read::{
    contacts::ContactPageQuery, query_state::QueryState, worked_before::WorkedBeforeQuery,
};
use metrics_util::debugging::{DebugValue, DebuggingRecorder};

#[test]
fn query_metrics_count_completed_reads_and_only_read_failures() -> anyhow::Result<()> {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    metrics::with_local_recorder(&recorder, || -> anyhow::Result<()> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let directory = tempfile::tempdir()?;
                let store = ClientStore::create(
                    &directory.path().join("query.sqlite"),
                    Default::default(),
                    Default::default(),
                )
                .await?;
                let filter = clacks_model::query::parse(
                    "comment:PRIVATE_QUERY_SENTINEL",
                    clacks_model::recognition::RecognitionCatalog::adif_318()?,
                )?;
                for action in [
                    contacts::ContactAction::Page {
                        query: ContactPageQuery {
                            filter,
                            ..Default::default()
                        },
                    },
                    contacts::ContactAction::WorkedBefore {
                        query: WorkedBeforeQuery {
                            call_prefix: "PRIVATE_QUERY_SENTINEL".into(),
                            ..Default::default()
                        },
                    },
                    contacts::ContactAction::Page {
                        query: ContactPageQuery {
                            limit: 0,
                            ..Default::default()
                        },
                    },
                ] {
                    let (reply, _receiver) = oneshot::channel();
                    let completion = execute(
                        store.clone(),
                        SettingsRequest {
                            action: SettingsAction::Contacts(action),
                            reply,
                        },
                    )
                    .await
                    .unwrap();
                    assert!(completion.snapshot.is_none());
                }
                // Discarded reads are cancelled; an admitted write still commits after dismissal.
                let (reply, receiver) = oneshot::channel();
                drop(receiver);
                assert!(
                    execute(
                        store.clone(),
                        SettingsRequest {
                            action: SettingsAction::Contacts(contacts::ContactAction::Page {
                                query: Default::default()
                            }),
                            reply
                        }
                    )
                    .await
                    .is_none()
                );
                let state = QueryState {
                    edited: "unfinished private text".into(),
                    applied: String::new(),
                };
                let (reply, receiver) = oneshot::channel();
                drop(receiver);
                assert!(
                    execute(
                        store.clone(),
                        SettingsRequest {
                            action: SettingsAction::Contacts(
                                contacts::ContactAction::SaveQueryState {
                                    state: state.clone()
                                }
                            ),
                            reply
                        }
                    )
                    .await
                    .is_some()
                );
                let mut read = clacks_client_store::read::snapshot(&store).await?;
                assert_eq!(read.history_query_state().await?, state);
                read.close().await?;
                store.close().await?;
                Ok(())
            })
    })?;
    let metrics = snapshotter.snapshot().into_vec();
    let queries: Vec<_> = metrics
        .iter()
        .filter(|(key, _, _, _)| key.key().name().starts_with("client_store.contact_query."))
        .collect();
    assert_eq!(queries.len(), 3);
    for (key, _, _, value) in queries {
        let labels: Vec<_> = key.key().labels().map(|l| (l.key(), l.value())).collect();
        let kind = labels.first().unwrap().1;
        assert_eq!(labels, vec![("kind", kind)]);
        assert!(matches!(kind, "history" | "worked_before"));
        match value {
            DebugValue::Counter(count) => {
                assert_eq!(
                    key.key().name(),
                    "client_store.contact_query.failures_total"
                );
                assert_eq!(kind, "history");
                assert_eq!(*count, 1);
            }
            DebugValue::Histogram(values) => {
                assert_eq!(values.len(), if kind == "history" { 2 } else { 1 })
            }
            _ => panic!("unexpected query metric"),
        }
    }
    Ok(())
}

#[tokio::test]
async fn directory_apply_updates_lookup_before_enrollment_and_survives_reopen() -> anyhow::Result<()>
{
    use clacks_client_store::protected::WorkspaceKeyProvider;
    use clacks_model::directory::values::{DirectoryProvider, DirectorySettings};

    struct FixtureKey;
    impl WorkspaceKeyProvider for FixtureKey {
        fn load(&self, _: &str) -> anyhow::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
            Ok(Some(zeroize::Zeroizing::new([42; 32])))
        }

        fn store(&self, _: &str, _: &[u8; 32]) -> anyhow::Result<()> {
            anyhow::bail!("the fixture already supplies a key")
        }
    }

    let workspace = tempfile::tempdir()?;
    let path = workspace.path().join("workspace.sqlite");
    let store = ClientStore::create(&path, Default::default(), Default::default())
        .await?
        .with_workspace_key_provider(std::sync::Arc::new(FixtureKey));
    let (lookup, _runtime) =
        crate::directory::lookup::runtime::LookupRuntime::new(store.clone(), Default::default())
            .await;
    assert!(!lookup.can_resume_authentication());
    let mut configuration = lookup.configuration_changes();
    use crate::directory::{
        lookup::LookupState,
        providers::FIXTURE_ENDPOINT,
        test_support::{fixture, key, response},
    };
    use clacks_model::directory::values::DirectoryLogin;

    let qrz = fixture(vec![
        response(
            200,
            "<QRZDatabase><Session><Key>fixture-key</Key></Session></QRZDatabase>",
        ),
        response(
            200,
            include_str!("../../directory/providers/fixtures/qrz.xml"),
        ),
    ])
    .await?;
    let hamqth = fixture(vec![
        response(200, r#"{"token":"fixture-token"}"#),
        response(
            200,
            include_str!("../../directory/providers/fixtures/hamqth.json"),
        ),
    ])
    .await?;
    let endpoints: std::collections::BTreeMap<_, _> = [
        (DirectoryProvider::Qrz, qrz.endpoint.clone()),
        (DirectoryProvider::HamQth, hamqth.endpoint.clone()),
    ]
    .into();
    let qrz_login = DirectoryLogin {
        username: "qrz-test".into(),
        password: "qrz password".into(),
    };
    let hamqth_login = DirectoryLogin {
        username: "hamqth-test".into(),
        password: "hamqth password".into(),
    };
    let mut basis = None;
    let mut original = DirectorySettings::default();

    let gate = Default::default();
    for selected in [
        Some(DirectoryProvider::Qrz),
        Some(DirectoryProvider::HamQth),
        None,
    ] {
        let next = DirectorySettings {
            selected,
            qrz: Some(qrz_login.clone()),
            hamqth: Some(hamqth_login.clone()),
        };
        let (reply, _receiver) = oneshot::channel();
        let completion = FIXTURE_ENDPOINT
            .scope(
                endpoints.clone(),
                super::execute(
                    store.clone(),
                    SettingsRequest {
                        action: SettingsAction::ApplyDirectory {
                            expected: basis.take(),
                            original,
                            next: next.clone(),
                        },
                        reply,
                    },
                    Some(lookup.clone()),
                    tokio::sync::watch::channel(()).0,
                    &gate,
                ),
            )
            .await
            .ok_or_else(|| anyhow::anyhow!("directory Apply should return a completion"))?;
        let SettingsResponse::ApplyDirectory(crate::directory::settings::ApplyOutcome::Applied(
            view,
        )) = completion.response
        else {
            anyhow::bail!("directory Apply did not save: {:?}", completion.response);
        };
        let crate::directory::settings::View {
            basis: record,
            settings: applied,
        } = *view;
        assert_eq!(applied, next);
        assert!(configuration.has_changed()?);
        configuration.borrow_and_update();
        assert_eq!(lookup.can_resume_authentication(), selected.is_some());
        if let Some(provider) = selected {
            let query = match provider {
                DirectoryProvider::Qrz => key(),
                DirectoryProvider::HamQth => {
                    use clacks_model::{directory::values::LookupKey, scalar::RecordedCallsign};
                    LookupKey::from_recorded(&RecordedCallsign::new("OK2TEST")?)
                }
            };
            let found = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                lookup.request(query).wait(),
            )
            .await?;
            assert!(
                matches!(found.as_ref(), LookupState::Found(snapshot) if snapshot.provider() == provider),
                "{found:?}"
            );
        }
        basis = record;
        original = applied;
    }

    let (reply, _receiver) = oneshot::channel();
    let stale = super::execute(
        store.clone(),
        SettingsRequest {
            action: SettingsAction::ApplyDirectory {
                expected: None,
                original: DirectorySettings::default(),
                next: DirectorySettings::default(),
            },
            reply,
        },
        Some(lookup.clone()),
        tokio::sync::watch::channel(()).0,
        &gate,
    )
    .await
    .ok_or_else(|| anyhow::anyhow!("stale directory Apply should return a completion"))?;
    assert!(matches!(
        stale.response,
        SettingsResponse::ApplyDirectory(crate::directory::settings::ApplyOutcome::Stale)
    ));

    let form: std::collections::HashMap<_, _> =
        url::form_urlencoded::parse(qrz.login_body()?.as_bytes())
            .into_owned()
            .collect();
    assert_eq!(form.get("username"), Some(&qrz_login.username));
    assert_eq!(form.get("password"), Some(&qrz_login.password));
    let json: serde_json::Value = serde_json::from_str(&hamqth.login_body()?)?;
    assert_eq!(
        json.get("callsign").and_then(serde_json::Value::as_str),
        Some(hamqth_login.username.as_str())
    );
    assert_eq!(
        json.get("password").and_then(serde_json::Value::as_str),
        Some(hamqth_login.password.as_str())
    );

    assert!(
        !clacks_client_store::identity::status(&store)
            .await?
            .enrolled
    );
    store.close().await?;
    let reopened = ClientStore::open_discovered(&path, Default::default())
        .await?
        .with_workspace_key_provider(std::sync::Arc::new(FixtureKey));
    let after_restart = crate::directory::settings::load(&reopened).await?.settings;
    assert_eq!(after_restart, original);
    reopened.close().await?;
    Ok(())
}
