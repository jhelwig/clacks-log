//! One protected directory value per workspace, independent from enrollment secrets.

use anyhow::Context;
use clacks_client_store::identity::EnrollmentBinding;
use clacks_sync::protocol::directory::ProvisionedConfiguration;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// Purpose-specific native namespace, independent of authorization secrets.
const SERVICE: &str = "com.w7hex.clacks-log.directory";

/// Complete protected installation, checked against the independently known owner.
#[derive(Serialize, Deserialize)]
pub(super) struct Bundle {
    /// Trusted enrolled deployment origin.
    server: String,
    /// Configuration and optional login form one native value.
    pub(super) installation: ProvisionedConfiguration,
    /// Explicit offline working settings prior to conversion.
    #[serde(default)]
    pub(super) edited: Option<clacks_model::directory::values::DirectorySettings>,
}

/// Create or replace the complete installation at the workspace's fixed native entry.
///
/// This uses the backend's single-value add/update operation. There is no second
/// database commit or old native entry to clean up after credential replacement.
#[cfg(all(test, any(target_os = "macos", windows)))]
pub(crate) fn save(
    binding: &EnrollmentBinding,
    reference: &str,
    installation: &ProvisionedConfiguration,
) -> anyhow::Result<()> {
    installation.validate()?;
    anyhow::ensure!(
        installation.account == binding.account,
        "Directory installation belongs to another account"
    );
    let bundle = Bundle {
        server: binding.server.clone(),
        installation: installation.clone(),
        edited: None,
    };
    let encoded = Zeroizing::new(serde_json::to_vec(&bundle)?);
    crate::credentials::entry(SERVICE, reference)?
        .set_secret(encoded.as_slice())
        .context("Could not save the protected directory configuration")
}

/// Read the whole installed value; absence is unconfigured, while access/decode failures propagate.
pub(super) fn legacy(
    binding: &EnrollmentBinding,
    reference: &str,
) -> anyhow::Result<Option<Bundle>> {
    let encoded = match crate::credentials::entry(SERVICE, reference)?.get_secret() {
        Ok(encoded) => Zeroizing::new(encoded),
        Err(keyring_core::Error::NoEntry) => return Ok(None),
        Err(error) => {
            return Err(error).context("Could not read protected directory configuration");
        }
    };
    let bundle: Bundle = serde_json::from_slice(&encoded)
        .context("Protected directory configuration could not be decoded")?;
    anyhow::ensure!(
        bundle.server == binding.server && bundle.installation.account == binding.account,
        "Protected directory configuration belongs to another owner"
    );
    bundle.installation.validate()?;
    Ok(Some(bundle))
}

/// Save an offline edit without claiming a shared basis for the former bundle.
pub(super) fn store_edit(reference: &str, bundle: &Bundle) -> anyhow::Result<()> {
    let encoded = Zeroizing::new(serde_json::to_vec(bundle)?);
    crate::credentials::entry(SERVICE, reference)?.set_secret(encoded.as_slice())?;
    Ok(())
}

/// Retire the old native entry when the record pipeline has the working value.
pub(crate) fn remove(reference: &str) -> anyhow::Result<()> {
    match crate::credentials::entry(SERVICE, reference)?.delete_credential() {
        Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
        Err(error) => Err(error).context("Could not remove protected directory configuration"),
    }
}
