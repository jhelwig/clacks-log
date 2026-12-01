//! Native key access for protected workspace payloads.

use std::{
    fmt,
    fs::{File, OpenOptions},
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
};

use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use clacks_model::{directory::values::DirectorySettings, ids::AccountId};
use sqlx::SqliteConnection;
use zeroize::Zeroizing;

use crate::{error::StoreError, local_state};

/// Workspace-local key identifying the native credential entry.
const KEY_REFERENCE: &str = "workspace_key_reference";
/// Presence means a protected write has committed using the native key.
const KEY_INITIALIZED: &str = "workspace_key_initialized";

/// Access the native secret identified by an opaque, stable workspace reference.
pub trait WorkspaceKeyProvider: Send + Sync {
    /// Read a key, returning `None` only when the native secret does not exist.
    fn load(&self, reference: &str) -> anyhow::Result<Option<Zeroizing<[u8; 32]>>>;

    /// Persist the new key durably before the associated SQLite transaction may commit.
    fn store(&self, reference: &str, key: &[u8; 32]) -> anyhow::Result<()>;
}

/// Native key access attached to a workspace store.
#[derive(Clone, Default)]
pub(crate) struct KeyAccess(Option<Arc<NativeKeyStore>>);

/// Provider and database location needed to serialize native key creation.
struct NativeKeyStore {
    /// Native provider for this workspace.
    provider: Arc<dyn WorkspaceKeyProvider>,
    /// Database path used to find the first-write lock shared by independent opens.
    database: PathBuf,
}

impl fmt::Debug for KeyAccess {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("KeyAccess").finish_non_exhaustive()
    }
}

tokio::task_local! {
    /// Access for the storage operation currently resolving payloads.
    static WORKSPACE_KEY: KeyAccess;
}

impl KeyAccess {
    /// Attach the provider to the database that owns its native reference.
    pub(crate) fn with_provider(provider: Arc<dyn WorkspaceKeyProvider>, database: &Path) -> Self {
        Self(Some(Arc::new(NativeKeyStore {
            provider,
            database: database.to_owned(),
        })))
    }

    /// Provide this workspace's key provider for one storage operation.
    pub(crate) async fn scope<F: Future>(&self, operation: F) -> F::Output {
        WORKSPACE_KEY.scope(self.clone(), operation).await
    }
}

/// Select the workspace key, allocating it only for the first protected write.
/// Callers requesting allocation must hold the SQLite immediate writer lock.
async fn workspace_key(
    connection: &mut SqliteConnection,
    writing: bool,
) -> anyhow::Result<Zeroizing<[u8; 32]>> {
    let native = WORKSPACE_KEY
        .try_with(|access| access.0.clone())
        .ok()
        .flatten()
        .ok_or(StoreError::ProtectedPayloadUnavailable)?;
    let reference = local_state::get_in(connection, KEY_REFERENCE)
        .await?
        .ok_or(StoreError::ProtectedPayloadUnavailable)?;
    let initialized = local_state::get_in(connection, KEY_INITIALIZED)
        .await?
        .is_some();
    let key = tokio::task::spawn_blocking(move || {
        let _allocation = if writing && !initialized {
            Some(lock_allocation(&native.database)?)
        } else {
            None
        };
        match native
            .provider
            .load(&reference)
            .map_err(|_| StoreError::ProtectedPayloadUnavailable)?
        {
            Some(key) => Ok(key),
            None if writing && !initialized => {
                let mut key = Zeroizing::new([0; 32]);
                getrandom::fill(key.as_mut())
                    .map_err(|_| StoreError::ProtectedPayloadUnavailable)?;
                native
                    .provider
                    .store(&reference, &key)
                    .map_err(|_| StoreError::ProtectedPayloadUnavailable)?;
                Ok(key)
            }
            None => Err(StoreError::ProtectedPayloadUnavailable),
        }
    })
    .await
    .map_err(|_| StoreError::ProtectedPayloadUnavailable)??;
    if writing && !initialized {
        local_state::set_in(connection, KEY_INITIALIZED, "1").await?;
    }
    Ok(key)
}

/// Hold the OS lock over the complete native load-and-create operation.
/// A canceled caller can release SQLite before its blocking operation returns.
fn lock_allocation(database: &Path) -> Result<File, StoreError> {
    let mut path = database
        .canonicalize()
        .map_err(|_| StoreError::ProtectedPayloadUnavailable)?
        .into_os_string();
    path.push(".payload-key.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|_| StoreError::ProtectedPayloadUnavailable)?;
    file.lock()
        .map_err(|_| StoreError::ProtectedPayloadUnavailable)?;
    Ok(file)
}

/// Bind the ciphertext to its workspace account and exact payload slot.
fn associated_data(account: AccountId, payload: i64) -> String {
    format!("clacks:workspace:directory-settings:v1:{account}:{payload}")
}

/// Encrypt and insert settings in the caller’s immediate write transaction.
pub(crate) async fn insert_settings(
    connection: &mut SqliteConnection,
    account: AccountId,
    payload: i64,
    value: &DirectorySettings,
) -> anyhow::Result<()> {
    let key = workspace_key(connection, true).await?;
    let SealedSettings { nonce, ciphertext } = seal_settings(&key, account, payload, value)?;
    sqlx::query_file!(
        "sql/protected/directory_settings_insert.sql",
        payload,
        account.to_string(),
        nonce.as_slice(),
        ciphertext
    )
    .execute(connection)
    .await?;
    Ok(())
}

/// Authenticate and open one settings payload, reporting unavailable keys or values.
pub(crate) async fn load_settings(
    connection: &mut SqliteConnection,
    account: AccountId,
    payload: i64,
) -> anyhow::Result<DirectorySettings> {
    let row = sqlx::query_file!(
        "sql/protected/directory_settings_select.sql",
        payload,
        account.to_string()
    )
    .fetch_one(&mut *connection)
    .await?;
    let key = workspace_key(connection, false).await?;
    let nonce: [u8; 12] = row
        .nonce
        .try_into()
        .map_err(|_| StoreError::ProtectedPayloadUnavailable)?;
    let sealed = SealedSettings {
        nonce,
        ciphertext: row.ciphertext,
    };
    Ok(open_settings(&key, account, payload, &sealed)?)
}

/// Native representation of one encrypted directory settings payload.
struct SealedSettings {
    /// Unique nonce used when sealing this payload.
    nonce: [u8; 12],
    /// Ciphertext authenticated against the workspace account and payload identity.
    ciphertext: Vec<u8>,
}

/// Seal a settings value for its exact workspace account and payload identity.
fn seal_settings(
    key: &[u8; 32],
    account: AccountId,
    payload: i64,
    value: &DirectorySettings,
) -> Result<SealedSettings, StoreError> {
    let cipher = Aes256Gcm::new_from_slice(key.as_ref())
        .map_err(|_| StoreError::ProtectedPayloadUnavailable)?;
    let plain = Zeroizing::new(
        serde_json::to_vec(value).map_err(|_| StoreError::ProtectedPayloadUnavailable)?,
    );
    let mut nonce = [0; 12];
    getrandom::fill(&mut nonce).map_err(|_| StoreError::ProtectedPayloadUnavailable)?;
    let associated = associated_data(account, payload);
    let ciphertext = cipher
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: &plain,
                aad: associated.as_bytes(),
            },
        )
        .map_err(|_| StoreError::ProtectedPayloadUnavailable)?;
    Ok(SealedSettings { nonce, ciphertext })
}

/// Open a settings value only for its authenticated workspace account and payload identity.
fn open_settings(
    key: &[u8; 32],
    account: AccountId,
    payload: i64,
    sealed: &SealedSettings,
) -> Result<DirectorySettings, StoreError> {
    let cipher = Aes256Gcm::new_from_slice(key.as_ref())
        .map_err(|_| StoreError::ProtectedPayloadUnavailable)?;
    let associated = associated_data(account, payload);
    let plain = Zeroizing::new(
        cipher
            .decrypt(
                &Nonce::from(sealed.nonce),
                Payload {
                    msg: &sealed.ciphertext,
                    aad: associated.as_bytes(),
                },
            )
            .map_err(|_| StoreError::ProtectedPayloadUnavailable)?,
    );
    serde_json::from_slice(&plain).map_err(|_| StoreError::ProtectedPayloadUnavailable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ciphertext_is_bound_to_its_workspace_account_and_payload() -> anyhow::Result<()> {
        let owner = AccountId::new();
        let another_owner = AccountId::new();
        let key = Zeroizing::new([57; 32]);
        let payload = 12;
        let settings = DirectorySettings {
            qrz: Some(clacks_model::directory::values::DirectoryLogin {
                username: "operator".into(),
                password: "fixture-password".into(),
            }),
            ..Default::default()
        };
        let sealed = seal_settings(&key, owner, payload, &settings)?;

        assert_eq!(open_settings(&key, owner, payload, &sealed)?, settings);
        assert!(matches!(
            open_settings(&key, another_owner, payload, &sealed),
            Err(StoreError::ProtectedPayloadUnavailable)
        ));
        assert!(matches!(
            open_settings(&key, owner, payload + 1, &sealed),
            Err(StoreError::ProtectedPayloadUnavailable)
        ));
        Ok(())
    }
}
