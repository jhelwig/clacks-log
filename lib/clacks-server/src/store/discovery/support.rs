//! Sufficient service support and coupled effects accompanying accepted discovery input.

use crate::secrets::keys::WrappingKeys;
use crate::store::{metadata, synchronization::context};
use clacks_sync::{
    account::AccountMetadata,
    record::{AcceptedRecord, Observation, RecordState, RecordValue},
    service::{SupportRequirement, VersionReference, operation::CoupledRequirement},
};
use sqlx::PgConnection;
use std::collections::BTreeSet;

/// Include every required service prerequisite and coupled member reachable from this page.
///
/// Complete discovery rejects missing exact support; returned facts may retain an incomplete closure for staging.
pub(crate) async fn load(
    connection: &mut PgConnection,
    account: &AccountMetadata,
    heads: &mut Vec<AcceptedRecord>,
    support: &mut Vec<AcceptedRecord>,
    require_complete: bool,
    wrapping: Option<&WrappingKeys>,
) -> anyhow::Result<Vec<CoupledRequirement>> {
    let interpretation = metadata::account::interpretation(connection, account.account).await?;

    let mut values = heads.clone();
    values.extend(support.iter().cloned());
    let mut units = Vec::new();
    let mut known_units = BTreeSet::new();

    let mut index = 0;

    while let Some(value) = values.get(index).cloned() {
        index += 1;

        let key = value.key();
        let mut requirements = Vec::new();
        let mut keys = clacks_sync::acceptance::required_references(key, value.state());

        if let RecordState::Live(RecordValue::Service(service)) = value.state() {
            keys.extend(clacks_sync::service::dependency::required_keys(
                account.account,
                service,
            ));
            requirements.extend(service.support.required.iter().cloned());
        }

        for row in sqlx::query_file!(
            "sql/discovery/units.sql",
            account.account.to_string(),
            crate::store::payload::kind(key.id),
            key.id.to_string()
        )
        .fetch_all(&mut *connection)
        .await?
        {
            if known_units.insert(row.operation_id.clone()) {
                let mut members = Vec::new();
                for member in sqlx::query_file!(
                    "sql/discovery/members.sql",
                    account.account.to_string(),
                    row.operation_id
                )
                .fetch_all(&mut *connection)
                .await?
                {
                    let key = clacks_sync::record::RecordKey {
                        account: account.account,
                        id: crate::store::payload::record_id(&member.kind, &member.record_id)?,
                    };
                    members.push(VersionReference {
                        key,
                        stamp: metadata::clock::load_stamp(connection, key, member.stamp_id)
                            .await?,
                        deleted: member.deleted,
                    });
                }
                requirements.extend(
                    members
                        .iter()
                        .cloned()
                        .map(SupportRequirement::CoveredEffect),
                );
                units.push(CoupledRequirement {
                    id: row.operation_id.parse()?,
                    members,
                });
            }
        }

        for key in keys {
            if !heads.iter().any(|value| value.key() == key)
                && let Observation::Accepted(value) =
                    context::observation(connection, account, key, wrapping).await?
            {
                heads.push(value.clone());
                if !values.contains(&value) {
                    values.push(value);
                }
            }
        }
        for requirement in requirements {
            let reference = requirement.reference();
            if matches!(requirement, SupportRequirement::CoveredEffect(_))
                && let Observation::Accepted(current) =
                    context::observation(connection, account, reference.key, wrapping).await?
                && !values.contains(&current)
            {
                support.push(current.clone());
                values.push(current);
            }

            let mut represented = false;
            for actual in &values {
                if clacks_sync::service::dependency::represents(
                    &requirement,
                    &clacks_sync::transfer::RecordRequirement::from(actual),
                    &interpretation.view(),
                )? {
                    represented = true;
                    break;
                }
            }

            if !represented {
                match context::exact(connection, reference, wrapping).await? {
                    Some(value) => {
                        support.push(value.clone());
                        values.push(value);
                    }
                    None if require_complete => {
                        anyhow::bail!(super::SourceError::MissingSupport)
                    }
                    None => {}
                }
            }
        }
    }

    support.retain(|value| !heads.contains(value));

    Ok(units)
}
