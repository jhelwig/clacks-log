use super::ExchangeGate;
use tokio_util::sync::CancellationToken;
use tracing::instrument::WithSubscriber;

#[tokio::test]
async fn shutdown_releases_a_worker_waiting_for_an_import() -> anyhow::Result<()> {
    let gate = ExchangeGate::default();
    let stop = CancellationToken::new();
    let import = gate
        .pause(&stop)
        .await
        .expect("A fresh token and an idle gate allow the import hold");
    let output = tempfile::NamedTempFile::new()?;
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(std::sync::Mutex::new(output.reopen()?))
        .finish();
    let exchange = gate.exchange(&stop, || {}).with_subscriber(subscriber);
    tokio::pin!(exchange);
    assert!(futures_util::poll!(&mut exchange).is_pending());
    let logged = std::fs::read_to_string(output.path())?;
    assert!(logged.contains("sync.waiting_for_workspace_hold"));

    stop.cancel();
    assert!(matches!(
        futures_util::poll!(&mut exchange),
        std::task::Poll::Ready(Err(_))
    ));
    drop(import);
    Ok(())
}

#[tokio::test]
async fn cancelling_import_while_waiting_for_sync_reports_cancellation() -> anyhow::Result<()> {
    use crate::import::workflow::{PrepareRequest, operation::run};
    use clacks_client_store::{read, save, store::ClientStore};
    use clacks_model::{
        defaults::account_definitions,
        ids::{AccountId, TagId},
        tag::LogbookTag,
    };
    use clacks_sync::record::{RecordId, RecordKey, RecordState, RecordValue};
    use std::sync::{Arc, OnceLock};
    use tokio::{
        sync::{oneshot, watch},
        time::{Duration, timeout},
    };

    let directory = tempfile::tempdir()?;
    let account = AccountId::new();
    let store = ClientStore::create_with_definitions(
        &directory.path().join("workspace.sqlite"),
        account,
        &account_definitions()?,
        Default::default(),
    )
    .await?;
    let tag = TagId::new();
    save::save(
        &store,
        RecordKey {
            account,
            id: RecordId::Tag(tag),
        },
        None,
        RecordState::Live(RecordValue::Tag(Box::new(LogbookTag::new(
            tag,
            "History".into(),
        )))),
    )
    .await?;
    let path = directory.path().join("history.adi");
    tokio::fs::write(
        &path,
        "<CALL:5>K1ABC<STATION_CALLSIGN:5>W7ABC<QSO_DATE:8>20261119\
         <TIME_ON:4>1200<BAND:3>20M<MODE:3>FT8<EOR>",
    )
    .await?;
    let output = tempfile::NamedTempFile::new()?;
    let subscriber = tracing_subscriber::fmt()
        .with_writer(std::sync::Mutex::new(output.reopen()?))
        .finish();

    let gate = ExchangeGate::default();
    let exchange_stop = CancellationToken::new();
    let exchange = gate.exchange(&exchange_stop, || {}).await?;
    let stop = CancellationToken::new();
    let (review, prepared) = oneshot::channel();
    let (completion, outcome) = oneshot::channel();
    let task = tokio::spawn(
        run(
            store.clone(),
            gate.clone(),
            PrepareRequest {
                path,
                tag,
                stop: stop.clone(),
                review,
                completion,
                progress: watch::channel(0).0,
            },
            watch::channel(()).0,
            Arc::new(OnceLock::new()),
        )
        .with_subscriber(subscriber),
    );

    let deadline = Duration::from_secs(5);
    timeout(deadline, async {
        while !std::fs::read_to_string(output.path())?
            .contains("desktop.import.waiting_for_sync_pause")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, std::io::Error>(())
    })
    .await??;
    stop.cancel();
    let report = timeout(deadline, outcome)
        .await??
        .map_err(anyhow::Error::msg)?;
    assert!(report.cancelled);
    assert!(prepared.await.is_err());
    task.await?;

    drop(exchange);
    drop(timeout(deadline, gate.exchange(&exchange_stop, || {})).await??);
    let mut snapshot = read::snapshot(&store).await?;
    assert!(
        snapshot
            .contact_page(&Default::default())
            .await?
            .rows
            .is_empty()
    );
    snapshot.close().await?;
    store.close().await?;
    Ok(())
}
