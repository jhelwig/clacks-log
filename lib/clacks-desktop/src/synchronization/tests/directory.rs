//! Web directory edits reach the ordinary protected native record pipeline.

use crate::enrollment::{credentials, tests::support::Server};
use crate::session::{
    self,
    settings::{SettingsAction, SettingsRequest, SettingsResponse},
};
use anyhow::Context;
use clacks_client_store::{
    error::StoreError,
    identity::{self, EnrollmentBinding},
    store::ClientStore,
};
use clacks_web::actions::directory::{DirectorySaveOutcome, SaveDirectory};
use leptos::server_fn::ServerFn;
use tokio::sync::oneshot;

#[tokio::test]
async fn directory_updates_arrive_as_protected_records_without_qso_changes() -> anyhow::Result<()> {
    tokio::time::timeout(std::time::Duration::from_secs(90), async {
        let server = Server::start().await?;
        let authorized = server.authorize(&server.entry, "Directory desktop").await?;
        let binding = EnrollmentBinding {
            account: authorized.identity.account,
            actor: authorized.identity.actor,
            server: authorized.server,
            credential_reference: authorized.credential_reference,
        };
        let mut desktop = session::tests::Fixture::new()?;
        let keys = std::sync::Arc::new(crate::credentials::TestWorkspaceKeys::default());
        desktop.resources.workspace_keys = keys.clone();
        let store = ClientStore::create(
            &desktop.resources.paths.database,
            binding.account,
            Default::default(),
        )
        .await?
        .with_workspace_key_provider(keys.clone());
        identity::bind(&store, None, binding.clone()).await?;
        let task = tokio::spawn(session::run(
            desktop.resources,
            desktop.input,
            desktop.updates,
        ));
        session::tests::next_matching(&mut desktop.status, |state| {
            matches!(state, session::SessionStatus::Ready { .. })
        })
        .await?;

        let origin = server.origin.as_str();
        let mut version = "null".to_owned();
        for (index, (operation, provider, selected, password, qrz, hamqth)) in [
            ("keep", "", "qrz", "", None, None),
            (
                "save",
                "qrz",
                "",
                "directory-qrz",
                Some("directory-qrz"),
                None,
            ),
            (
                "save",
                "hamqth",
                "",
                "directory-hamqth",
                Some("directory-qrz"),
                Some("directory-hamqth"),
            ),
            ("remove", "qrz", "", "", None, Some("directory-hamqth")),
        ]
        .into_iter()
        .enumerate()
        {
            let interrupted = if index == 2 {
                session::tests::next_matching(&mut desktop.status, |status| {
                    matches!(
                        status,
                        session::SessionStatus::Ready {
                            synchronization: crate::synchronization::Status::UpToDate,
                            ..
                        }
                    )
                })
                .await?;
                let checkpoint = clacks_client_store::synchronization::state(&store)
                    .await?
                    .checkpoint;
                anyhow::ensure!(
                    checkpoint.is_some(),
                    "the preceding settings receipt must be complete"
                );
                Some((checkpoint, keys.remove()?))
            } else {
                None
            };
            let response: DirectorySaveOutcome = server
                .browser
                .post(format!("{origin}{}", SaveDirectory::PATH))
                .header("origin", origin)
                .form(&[
                    ("expected_version", version.as_str()),
                    ("selected", selected),
                    ("operation", operation),
                    ("provider", provider),
                    ("username", "directory-user"),
                    ("password", password),
                ])
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let DirectorySaveOutcome::Committed { setup, .. } = response else {
                anyhow::bail!("Web directory fixture edit did not commit");
            };
            version = setup.version;
            let retry_checkpoint = if let Some((checkpoint, key)) = interrupted {
                let interrupted = session::tests::next_matching(&mut desktop.status, |status| {
                    matches!(
                        status,
                        session::SessionStatus::Ready {
                            synchronization: crate::synchronization::Status::Failed(_),
                            ..
                        }
                    )
                })
                .await?;
                let session::SessionStatus::Ready {
                    synchronization:
                        crate::synchronization::Status::Failed(
                            crate::synchronization::SyncFailure::Exchange(cause),
                        ),
                    ..
                } = interrupted
                else {
                    anyhow::bail!("the interrupted exchange should report a failure");
                };
                assert!(
                    matches!(
                        cause.downcast_ref::<StoreError>(),
                        Some(StoreError::ProtectedPayloadUnavailable)
                    ),
                    "the missing native workspace key must cause the synchronization failure"
                );
                assert_eq!(
                    clacks_client_store::synchronization::state(&store)
                        .await?
                        .checkpoint,
                    checkpoint,
                    "a failed protected payload read must leave the preceding receipt installed"
                );
                keys.restore(&key)?;
                checkpoint
            } else {
                None
            };

            tokio::time::timeout(std::time::Duration::from_secs(20), async {
                loop {
                    desktop.settings_view.borrow_and_update();
                    let (reply, receiver) = oneshot::channel();
                    desktop
                        .settings
                        .send(SettingsRequest {
                            action: SettingsAction::ReadDirectory,
                            reply,
                        })
                        .await
                        .map_err(|_| {
                            anyhow::anyhow!("The desktop settings request channel closed")
                        })?;
                    if let SettingsResponse::Directory(crate::directory::settings::View {
                        basis: Some(_),
                        settings,
                    }) = receiver.await?
                        && settings.qrz.as_ref().map(|login| login.password.as_str()) == qrz
                        && settings
                            .hamqth
                            .as_ref()
                            .map(|login| login.password.as_str())
                            == hamqth
                    {
                        return Ok::<_, anyhow::Error>(());
                    }
                    desktop.settings_view.changed().await?;
                }
            })
            .await??;
            if let Some(previous) = retry_checkpoint {
                session::tests::next_matching(&mut desktop.status, |status| {
                    matches!(
                        status,
                        session::SessionStatus::Ready {
                            synchronization: crate::synchronization::Status::UpToDate,
                            ..
                        }
                    )
                })
                .await?;
                let current = clacks_client_store::synchronization::state(&store)
                    .await?
                    .checkpoint;
                assert!(
                    current.is_some_and(|checkpoint| checkpoint != previous),
                    "retry with the same key must complete the new receipt"
                );
            }
            assert!(
                credentials::load(&binding.credential_reference)?
                    .refresh
                    .is_some()
            );
        }
        desktop
            .commands
            .send(session::SessionCommand::BeginShutdown)
            .await?;
        task.await??;
        store.close().await?;
        Ok(())
    })
    .await
    .context("Directory synchronization exceeded the fixture time limit")?
}
