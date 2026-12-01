//! Tests Clacks's owner/purpose/identity/revision binding, not the cipher itself.

use super::*;
use clacks_model::directory::values::DirectoryLogin;

#[test]
fn directory_envelope_authenticates_owner_purpose_identity_and_revision() -> anyhow::Result<()> {
    let account = "00000000000000000000000001".parse()?;
    let material = DirectoryMaterial {
        id: "00000000000000000000000002".parse()?,
        revision: 1,
        login: DirectoryLogin {
            username: "fixture".into(),
            password: "secret-sentinel".into(),
        },
    };
    let key = AccountKey {
        account,
        version: 1,
        bytes: Zeroizing::new([17; 32]),
    };
    let expected = DirectoryContext {
        account,
        provider: DirectoryProvider::Qrz,
        material_id: material.id,
        material_revision: 1,
    };
    let encoded = seal(&key, &expected, &material)?.encode();
    let envelope = DirectoryEnvelope::parse(&encoded)?;
    for wrong in [
        DirectoryContext {
            provider: DirectoryProvider::HamQth,
            ..expected
        },
        DirectoryContext {
            material_id: "00000000000000000000000003".parse()?,
            ..expected
        },
        DirectoryContext {
            material_revision: 2,
            ..expected
        },
    ] {
        assert!(open(&key, &wrong, &envelope).is_err());
    }
    let other_account = DirectoryContext {
        account: "00000000000000000000000004".parse()?,
        ..expected
    };
    let other_key = AccountKey {
        account: other_account.account,
        version: 1,
        bytes: Zeroizing::new([17; 32]),
    };
    assert!(open(&other_key, &other_account, &envelope).is_err());
    assert_eq!(open(&key, &expected, &envelope)?, material);
    assert!(!format!("{material:?}").contains("secret-sentinel"));
    Ok(())
}

#[test]
fn settings_envelope_authenticates_owner_payload_and_purpose() -> anyhow::Result<()> {
    use clacks_model::directory::values::DirectorySettings;

    let account = AccountId::new();
    let key = AccountKey {
        account,
        version: 1,
        bytes: Zeroizing::new([17; 32]),
    };
    let other = AccountKey {
        account: AccountId::new(),
        version: 1,
        bytes: Zeroizing::new([17; 32]),
    };
    let settings = DirectorySettings {
        selected: Some(DirectoryProvider::Qrz),
        qrz: Some(DirectoryLogin {
            username: "fixture".into(),
            password: "protected-settings-sentinel".into(),
        }),
        hamqth: None,
    };
    let encoded = seal_settings(&key, account, 1, &settings)?.encode();
    let envelope = DirectoryEnvelope::parse(&encoded)?;
    assert!(open_settings(&other, other.account, 1, &envelope).is_err());
    assert!(open_settings(&key, account, 2, &envelope).is_err());
    // Keep owner, payload, key version and plaintext valid. Only the authenticated
    // purpose is changed, so an unrelated identity or decoding check cannot reject it.
    let other_purpose = serde_json::to_vec(&("clacks.directory.v1", account, 1, key.version()))?;
    let unscoped = serde_json::to_vec(&(account, 1, key.version()))?;
    let plaintext = serde_json::to_vec(&settings)?;
    for aad in [&other_purpose, &unscoped] {
        let substituted = DirectoryEnvelope::new(
            key.version(),
            super::super::encrypt(key.bytes.as_slice(), aad, &plaintext)?,
        )?;
        assert!(open_settings(&key, account, 1, &substituted).is_err());
    }
    assert_eq!(open_settings(&key, account, 1, &envelope)?, settings);
    Ok(())
}
