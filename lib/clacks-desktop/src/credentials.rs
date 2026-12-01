//! Native credential entry construction shared by desktop secret owners.

/// Native storage for the key that protects a workspace's record payloads.
pub(crate) struct WorkspaceKeys;

/// Native namespace for protected workspace payload keys.
const WORKSPACE_KEYS: &str = "com.w7hex.clacks-log.workspace-payload";

/// Native provider that owns the keys created by one disposable test workspace.
#[cfg(all(test, any(target_os = "macos", windows)))]
#[derive(Default)]
pub(crate) struct TestWorkspaceKeys(std::sync::Mutex<Option<String>>);

#[cfg(all(test, any(target_os = "macos", windows)))]
impl TestWorkspaceKeys {
    /// Remove the created native key and retain its bytes for a same-key recovery.
    pub(crate) fn remove(&self) -> anyhow::Result<zeroize::Zeroizing<Vec<u8>>> {
        let reference = self
            .0
            .lock()
            .expect("the disposable key reference has no panicking writers");
        let reference = reference
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("No test key was created"))?;
        let entry = entry(WORKSPACE_KEYS, reference)?;
        let key = zeroize::Zeroizing::new(entry.get_secret()?);
        entry.delete_credential()?;
        Ok(key)
    }

    /// Restore the original key through the native credential backend.
    pub(crate) fn restore(&self, key: &[u8]) -> anyhow::Result<()> {
        let reference = self
            .0
            .lock()
            .expect("the disposable key reference has no panicking writers");
        let reference = reference
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("No test key was created"))?;
        entry(WORKSPACE_KEYS, reference)?.set_secret(key)?;
        Ok(())
    }
}

#[cfg(all(test, any(target_os = "macos", windows)))]
impl Drop for TestWorkspaceKeys {
    fn drop(&mut self) {
        if let Ok(reference) = self.0.get_mut()
            && let Some(reference) = reference
            && let Ok(entry) = entry(WORKSPACE_KEYS, reference)
        {
            let _ = entry.delete_credential();
        }
    }
}

#[cfg(all(test, any(target_os = "macos", windows)))]
impl clacks_client_store::protected::WorkspaceKeyProvider for TestWorkspaceKeys {
    fn load(&self, reference: &str) -> anyhow::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        WorkspaceKeys.load(reference)
    }

    fn store(&self, reference: &str, key: &[u8; 32]) -> anyhow::Result<()> {
        let mut captured = self
            .0
            .lock()
            .expect("the disposable key reference has no panicking writers");
        anyhow::ensure!(
            captured
                .as_deref()
                .is_none_or(|created| created == reference),
            "the test provider belongs to one disposable workspace"
        );
        *captured = Some(reference.to_owned());
        WorkspaceKeys.store(reference, key)
    }
}

impl clacks_client_store::protected::WorkspaceKeyProvider for WorkspaceKeys {
    fn load(&self, reference: &str) -> anyhow::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        let bytes = match entry(WORKSPACE_KEYS, reference)?.get_secret() {
            Ok(bytes) => zeroize::Zeroizing::new(bytes),
            Err(keyring_core::Error::NoEntry) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut key = zeroize::Zeroizing::new([0_u8; 32]);
        anyhow::ensure!(bytes.len() == key.len(), "Invalid workspace payload key");
        key.copy_from_slice(&bytes);
        Ok(Some(key))
    }

    fn store(&self, reference: &str, key: &[u8; 32]) -> anyhow::Result<()> {
        entry(WORKSPACE_KEYS, reference)?.set_secret(key)?;
        Ok(())
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    /// Both production secret owners must use app-isolated, local protected storage.
    #[test]
    fn macos_secrets_use_data_protection_without_user_presence_or_cloud_sync() -> anyhow::Result<()>
    {
        for service in [
            "com.w7hex.clacks-log.authorization",
            "com.w7hex.clacks-log.directory",
        ] {
            let entry = super::entry(service, "backend-selection-fixture")?;
            let protected = entry
                .as_any()
                .downcast_ref::<apple_native_keyring_store::protected::Cred>()
                .ok_or_else(|| {
                    anyhow::anyhow!("Clacks selected a non-protected Keychain backend")
                })?;
            assert_eq!(protected.service, service);
            assert_eq!(protected.account, "backend-selection-fixture");
            assert_eq!(
                protected.access_policy,
                apple_native_keyring_store::protected::AccessPolicy::WhenUnlocked
            );
            assert!(!protected.cloud_synchronize);
            assert!(protected.access_group.is_none());
        }
        Ok(())
    }
}

/// Resolve an app-owned native entry without changing global stores.
///
/// macOS uses the local Data Protection Keychain and the signed app's default
/// access group. Access requires a correctly provisioned app; no legacy fallback,
/// user-presence requirement or cloud synchronization is selected.
pub(crate) fn entry(service: &str, reference: &str) -> anyhow::Result<keyring_core::Entry> {
    #[cfg(target_os = "macos")]
    {
        use keyring_core::api::CredentialStoreApi;
        Ok(apple_native_keyring_store::protected::Store::new()?.build(service, reference, None)?)
    }
    #[cfg(windows)]
    {
        use keyring_core::api::CredentialStoreApi;
        let modifiers = [("persistence", "local")].into();
        Ok(windows_native_keyring_store::Store::new()?.build(
            service,
            reference,
            Some(&modifiers),
        )?)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (service, reference);
        anyhow::bail!("Protected desktop credential storage is not supported on this platform yet.")
    }
}
