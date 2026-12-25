//! Which repositories of the default registry the controller pushed to for each `Build`.
//!
//! One `ConfigMap` per `Build` in the controller's namespace, written before the controller signs
//! a token that pushes to a repository. It names the `Build` and its UID, the registry, the
//! repositories and when the last such token expires. The controller deletes only recorded
//! repositories, so images someone else pushed to a path of the same shape stay. A record without
//! a UID and a registry, as v0.3.10 and earlier wrote it, deletes nothing. A record outlives its
//! `Build` until those tokens have expired, so a later sweep also deletes what a run pushed after
//! the first cleanup.

use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use k8s_openapi::api::core::v1::ConfigMap;
use kube::api::{Api, DeleteParams, ListParams, ObjectMeta, Preconditions};
use thiserror::Error;
use zeabur_builder_api::labels;

use crate::write::{self, Created};

/// Selects the records among the controller's `ConfigMap`s.
const LABEL: &str = "builder.zeabur.com/repositories";
const NAMESPACE: &str = "namespace";
const NAME: &str = "name";
const UID: &str = "uid";
const REGISTRY: &str = "registry";
const REPOSITORIES: &str = "repositories";
const TOKENS_UNTIL: &str = "tokensUntil";

/// Why a record could not be read or written.
#[derive(Debug, Error)]
pub(crate) enum RecordError {
    /// The API server refused.
    #[error(transparent)]
    Kube(#[from] kube::Error),
    /// The `ConfigMap` lacks a key.
    #[error("ConfigMap `{name}` has no {key}")]
    Missing { name: String, key: &'static str },
    /// The time the tokens last until is no time.
    #[error("ConfigMap `{name}`: {}: {source}", TOKENS_UNTIL)]
    TokensUntil {
        name: String,
        #[source]
        source: jiff::Error,
    },
    /// The `ConfigMap`'s name is not the hash of the `Build` it names.
    #[error("ConfigMap `{name}` names another Build")]
    Foreign { name: String },
    #[error("ConfigMap `{name}` was made by another run since it was read")]
    Conflict { name: String },
}

/// Whose repositories a record lists, and where they are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Owner {
    /// The `Build`'s UID.
    pub(crate) uid: String,
    /// The registry's host.
    pub(crate) registry: String,
}

/// The repositories the controller pushed to for one `Build`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Record {
    pub(crate) namespace: String,
    pub(crate) name: String,
    /// `None` in a record of v0.3.10 or earlier.
    pub(crate) owner: Option<Owner>,
    pub(crate) repositories: BTreeSet<String>,
    /// When the last token that pushes to them expires.
    pub(crate) tokens_until: Timestamp,
}

/// The record's `ConfigMap` name. A `Build` name may be 253 characters, so the name is a hash.
pub(crate) fn object_name(namespace: &str, name: &str) -> String {
    let hash = zeabur_builder_core::archive::sha256(format!("{namespace}/{name}").as_bytes());
    let hex: String = hash
        .strip_prefix("sha256:")
        .unwrap_or(&hash)
        .chars()
        .take(20)
        .collect();
    format!("zeabur-builder-repositories-{hex}")
}

impl Record {
    /// Whether another `Build` than the one of UID `uid` pushed to these repositories, in
    /// `registry`.
    pub(crate) fn left_by_another(&self, uid: Option<&str>, registry: &str) -> bool {
        self.owner
            .as_ref()
            .is_some_and(|o| o.registry == registry && Some(o.uid.as_str()) != uid)
    }

    fn to_config_map(&self) -> ConfigMap {
        let repositories: Vec<_> = self.repositories.iter().map(String::as_str).collect();
        let mut data = BTreeMap::from([
            (NAMESPACE.to_owned(), self.namespace.clone()),
            (NAME.to_owned(), self.name.clone()),
            (REPOSITORIES.to_owned(), repositories.join("\n")),
            (TOKENS_UNTIL.to_owned(), self.tokens_until.to_string()),
        ]);
        if let Some(owner) = &self.owner {
            data.insert(UID.to_owned(), owner.uid.clone());
            data.insert(REGISTRY.to_owned(), owner.registry.clone());
        }
        ConfigMap {
            metadata: ObjectMeta {
                name: Some(object_name(&self.namespace, &self.name)),
                labels: Some(BTreeMap::from([
                    (LABEL.to_owned(), "true".to_owned()),
                    (labels::MANAGED_BY.to_owned(), labels::MANAGER.to_owned()),
                ])),
                ..ObjectMeta::default()
            },
            data: Some(data),
            ..ConfigMap::default()
        }
    }

    fn from_config_map(config_map: &ConfigMap) -> Result<Self, RecordError> {
        let name = config_map.metadata.name.as_deref().unwrap_or_default();
        let data = config_map.data.as_ref();
        let field = |key: &'static str| {
            data.and_then(|d| d.get(key))
                .ok_or_else(|| RecordError::Missing {
                    name: name.to_owned(),
                    key,
                })
        };
        let record = Self {
            namespace: field(NAMESPACE)?.clone(),
            name: field(NAME)?.clone(),
            owner: field(UID)
                .ok()
                .zip(field(REGISTRY).ok())
                .map(|(uid, registry)| Owner {
                    uid: uid.clone(),
                    registry: registry.clone(),
                }),
            repositories: field(REPOSITORIES)?
                .lines()
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect(),
            tokens_until: field(TOKENS_UNTIL)?.parse().map_err(|source| {
                RecordError::TokensUntil {
                    name: name.to_owned(),
                    source,
                }
            })?,
        };
        if object_name(&record.namespace, &record.name) != name {
            return Err(RecordError::Foreign {
                name: name.to_owned(),
            });
        }
        Ok(record)
    }
}

/// Records that `repository` of the `Build` `namespace/name` gets a token that pushes to it
/// until `until`. The record becomes `owner`'s. It drops the repositories of a record without an
/// owner or of another registry.
pub(crate) async fn add(
    api: &Api<ConfigMap>,
    namespace: &str,
    name: &str,
    owner: &Owner,
    repository: &str,
    until: Timestamp,
) -> Result<(), RecordError> {
    let object = object_name(namespace, name);
    let existing = api.get_opt(&object).await?;
    let mut record = match &existing {
        Some(config_map) => Record::from_config_map(config_map)?,
        None => Record {
            namespace: namespace.to_owned(),
            name: name.to_owned(),
            owner: None,
            repositories: BTreeSet::new(),
            tokens_until: until,
        },
    };
    if record.namespace != namespace || record.name != name {
        return Err(RecordError::Foreign { name: object });
    }
    if record.owner.as_ref().map(|o| &o.registry) != Some(&owner.registry) {
        record.repositories.clear();
    }
    let added = record.repositories.insert(repository.to_owned());
    if !added && record.tokens_until >= until && record.owner.as_ref() == Some(owner) {
        return Ok(());
    }
    record.owner = Some(owner.clone());
    record.tokens_until = record.tokens_until.max(until);
    let mut config_map = record.to_config_map();
    match existing {
        Some(existing) => {
            config_map.metadata.resource_version = existing.metadata.resource_version;
            write::replace_at(api, &config_map).await.map(drop)?;
        }
        // Another run that made it first makes this run's write a conflict, as a replace would.
        None => match write::create_once(api, &config_map).await? {
            Created::New(_) => {}
            Created::Exists => return Err(RecordError::Conflict { name: object }),
        },
    }
    Ok(())
}

/// Makes `record` the one of the `Build` of UID `uid`, unless it changed since `version`.
pub(crate) async fn hand_over(
    api: &Api<ConfigMap>,
    mut record: Record,
    version: String,
    uid: &str,
) -> Result<(), RecordError> {
    if let Some(owner) = &mut record.owner {
        uid.clone_into(&mut owner.uid);
    }
    let mut config_map = record.to_config_map();
    config_map.metadata.resource_version = Some(version);
    write::replace_at(api, &config_map).await?;
    Ok(())
}

/// The record of the `Build` `namespace/name` and its resource version, if there is one.
pub(crate) async fn get(
    api: &Api<ConfigMap>,
    namespace: &str,
    name: &str,
) -> Result<Option<(Record, String)>, RecordError> {
    let object = object_name(namespace, name);
    api.get_opt(&object)
        .await?
        .map(|c| {
            let version = c.metadata.resource_version.clone().unwrap_or_default();
            Record::from_config_map(&c).map(|r| (r, version))
        })
        .transpose()
}

/// Every record.
pub(crate) async fn list(api: &Api<ConfigMap>, page: u32) -> Result<Vec<Record>, RecordError> {
    let mut params = ListParams::default()
        .labels(&format!("{LABEL}=true"))
        .limit(page);
    let mut all = Vec::new();
    loop {
        let list = api.list(&params).await?;
        for config_map in &list.items {
            match Record::from_config_map(config_map) {
                Ok(record) => all.push(record),
                Err(error) => tracing::warn!(%error, "skipping a repository record"),
            }
        }
        match list.metadata.continue_ {
            Some(next) if !next.is_empty() => params = params.continue_token(&next),
            _ => return Ok(all),
        }
    }
}

/// Deletes the record of the `Build` `namespace/name` unless it changed since `version`.
pub(crate) async fn remove(
    api: &Api<ConfigMap>,
    namespace: &str,
    name: &str,
    version: &str,
) -> Result<(), RecordError> {
    let params = DeleteParams {
        preconditions: Some(Preconditions {
            resource_version: Some(version.to_owned()),
            uid: None,
        }),
        ..DeleteParams::default()
    };
    match api.delete(&object_name(namespace, name), &params).await {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(e)) if e.code == 404 || e.code == 409 => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> Record {
        Record {
            namespace: "team-a".to_owned(),
            name: "api".to_owned(),
            owner: Some(Owner {
                uid: "u1".to_owned(),
                registry: "zot.zot.svc:5000".to_owned(),
            }),
            repositories: BTreeSet::from(["team-a/api".to_owned(), "team-a/api/source".to_owned()]),
            tokens_until: "2026-11-01T09:10:00Z".parse().unwrap(),
        }
    }

    #[test]
    fn a_record_reads_back_as_written() {
        let record = record();
        let config_map = record.to_config_map();
        assert_eq!(Record::from_config_map(&config_map).unwrap(), record);
        assert_eq!(
            config_map.data.unwrap()[REPOSITORIES],
            "team-a/api\nteam-a/api/source"
        );
    }

    #[test]
    fn only_a_build_of_another_uid_left_the_repositories() {
        let mut record = record();
        let here = "zot.zot.svc:5000";
        assert!(record.left_by_another(None, here));
        assert!(record.left_by_another(Some("u2"), here));
        assert!(!record.left_by_another(Some("u1"), here));
        assert!(!record.left_by_another(Some("u2"), "registry.example.com"));

        for key in [UID, REGISTRY] {
            let mut config_map = record.to_config_map();
            config_map.data.as_mut().unwrap().remove(key);
            record = Record::from_config_map(&config_map).unwrap();
            assert_eq!(record.owner, None, "without {key}");
            assert!(!record.left_by_another(None, here), "without {key}");
            record = self::record();
        }
    }

    #[test]
    fn each_build_has_its_own_object() {
        assert_ne!(object_name("team-a", "api"), object_name("team-b", "api"));
        assert_ne!(object_name("team-a", "b-c"), object_name("team-a-b", "c"));
        let long = "a".repeat(253);
        assert!(object_name("team-a", &long).len() <= 63);
    }

    #[test]
    fn a_record_under_another_builds_name_is_refused() {
        let mut config_map = record().to_config_map();
        config_map.metadata.name = Some(object_name("team-b", "api"));
        assert!(Record::from_config_map(&config_map).is_err());
    }
}
