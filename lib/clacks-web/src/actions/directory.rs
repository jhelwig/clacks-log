//! Account-authorized directory actions with nonsecret browser responses.

use clacks_model::directory::values::{DirectoryConfiguration, DirectoryProvider};
use leptos::prelude::*;
use serde::{Deserialize, Serialize};

/// Editable account setup, excluding saved passwords and their lengths.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DirectorySetup {
    /// Serialized comparison condition used in the settings forms.
    pub version: String,
    /// Current selection and saved-provider availability.
    pub configuration: DirectoryConfiguration,
    /// Saved usernames keyed by their provider.
    pub usernames: std::collections::BTreeMap<DirectoryProvider, String>,
}

/// Public outcome of one complete form submission, never containing saved login bytes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum DirectorySaveOutcome {
    /// The submitted semantic change committed.
    Committed {
        /// Exact condition supplied by the originating form.
        submitted: String,
        /// Current editable configuration after the write.
        setup: DirectorySetup,
    },
    /// Current values already matched the submission.
    Unchanged {
        /// Exact condition supplied by the originating form.
        submitted: String,
        /// Current editable configuration.
        setup: DirectorySetup,
    },
    /// Another submission changed the displayed basis; review current configuration.
    Stale(DirectorySetup),
}

#[cfg(feature = "ssr")]
fn browser_setup(
    setup: clacks_server::directory::DirectorySetup,
) -> Result<DirectorySetup, ServerFnError> {
    Ok(DirectorySetup {
        version: serde_json::to_string(&setup.version)
            .map_err(|_| ServerFnError::new("Could not encode the directory settings version."))?,
        configuration: setup.configuration,
        usernames: setup.usernames,
    })
}

/// Read directory selection and credential availability for the signed-in account.
#[server]
pub async fn load_directory() -> Result<DirectorySetup, ServerFnError> {
    let state = super::state()?;
    let principal = super::principal(&state).await?;
    let setup = clacks_server::directory::setup(&state, &principal)
        .await
        .map_err(clacks_server::auth::error::AuthError::from_store)?;
    browser_setup(setup)
}

/// Save an explicit configuration/material intent; secrets never appear in its response.
#[server]
pub async fn save_directory(
    expected_version: String,
    selected: String,
    operation: String,
    provider: String,
    username: String,
    password: String,
) -> Result<DirectorySaveOutcome, ServerFnError> {
    use clacks_server::auth::error::AuthError;
    use clacks_server::directory::{CredentialChange, DirectoryUpdate, DirectoryUpdateOutcome};
    let state = super::state()?;
    let principal = super::principal(&state).await?;
    let expected_revision = serde_json::from_str(&expected_version).map_err(|_| {
        ServerFnError::new("Reload the page to get the current directory settings.")
    })?;
    let selected = if selected.is_empty() {
        None
    } else {
        Some(
            selected
                .parse()
                .map_err(|_| ServerFnError::new("Choose QRZ, HamQTH or disabled."))?,
        )
    };
    let credential = match operation.as_str() {
        "keep" => CredentialChange::Keep,
        "remove" => CredentialChange::Remove {
            provider: provider
                .parse()
                .map_err(|_| ServerFnError::new("Choose the credential provider."))?,
        },
        "save" => CredentialChange::Save {
            provider: provider
                .parse()
                .map_err(|_| ServerFnError::new("Choose the credential provider."))?,
            username,
            password: (!password.is_empty()).then_some(password),
        },
        _ => {
            return Err(ServerFnError::new("Unknown directory submission."));
        }
    };
    let result = if operation == "keep" {
        clacks_server::directory::update(
            &state,
            &principal,
            DirectoryUpdate {
                expected_revision,
                selected,
                credential,
            },
        )
        .await
    } else {
        clacks_server::directory::update_credentials(
            &state,
            &principal,
            expected_revision,
            credential,
        )
        .await
    }
    .map_err(|error| {
        match error.downcast_ref::<clacks_server::directory::CredentialInputError>() {
            Some(error) => ServerFnError::new(error.to_string()),
            None => AuthError::from_store(error).into(),
        }
    })?;
    Ok(match result {
        DirectoryUpdateOutcome::Committed(configuration) => DirectorySaveOutcome::Committed {
            submitted: expected_version,
            setup: browser_setup(configuration)?,
        },
        DirectoryUpdateOutcome::Unchanged(configuration) => DirectorySaveOutcome::Unchanged {
            submitted: expected_version,
            setup: browser_setup(configuration)?,
        },
        DirectoryUpdateOutcome::Stale(configuration) => {
            DirectorySaveOutcome::Stale(browser_setup(configuration)?)
        }
    })
}
