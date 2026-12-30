//! A build namespace's buildkitd, as a pure function of the namespace and the controller's
//! settings.
//!
//! A headless Service, a `StatefulSet` of zero or one Pod, and a `NetworkPolicy` that admits only
//! that namespace's Pods. All three live in the builder's namespace, where project members cannot
//! exec into the daemon or read its server key.
//!
//! - **One CA per namespace.** buildkitd checks only that a client certificate chains to its
//!   `--tlscacert` and ignores whom it names, so the Secret it mounts holds that namespace's CA
//!   alone. A client certificate read from a project's namespace opens only that project's daemon.
//! - **Ingress.** Port 1234 admits Pods whose namespace is the build namespace, by
//!   `kubernetes.io/metadata.name`, which the API server sets and nobody can change. A Pod label
//!   would not do: project members create Pods with any label they like.
//! - **Cache.** One volume per namespace, kept when the daemon scales to zero (`whenScaled:
//!   Retain`) and deleted with the `StatefulSet` (`whenDeleted: Delete`).
//! - **Room elsewhere.** A volume that only one node can use keeps the daemon there. [`room`] asks
//!   the scheduler whether the daemon would start on another node with a new cache.
//! - **Owner.** Every object names the build Namespace as its owner ([`owner`]), so Kubernetes
//!   garbage collection deletes the daemon and its cache when the Namespace is deleted.
//! - **Spec hash.** The `StatefulSet` carries the SHA-256 of its spec ([`annotations::SPEC_HASH`]),
//!   so the controller sees a changed setting without comparing fields the API server defaults.
//! - **Isolation.** `hostUsers: false` runs the daemon in a user namespace (Kubernetes 1.33 or
//!   later), with only what it needs instead of `privileged`; `runtimeClassName` can move it into a
//!   sandbox such as Kata or gVisor where the cluster has one. Neither is a substitute for the
//!   other.
//! - **Network.** `RUN` steps get their own network namespace through the config's `networkMode =
//!   "bridge"`, so they leave through the Pod's address and the cluster-wide egress policy on
//!   `app.kubernetes.io/name: buildkitd` applies to them; that policy and the config are deployment
//!   files (`deploy/chart/templates/buildkitd.yaml`). Their TCP segments are sized to the Pod's
//!   interface (`START`).
//! - **Probes.** `buildctl debug workers` over the local socket, which needs no client certificate;
//!   every two seconds, since a build waits on readiness after a cold start.

use std::collections::BTreeMap;

use k8s_openapi::api::apps::v1::{
    StatefulSet, StatefulSetPersistentVolumeClaimRetentionPolicy, StatefulSetSpec,
};
use k8s_openapi::api::core::v1::{
    Affinity, AppArmorProfile, Capabilities, ConfigMapVolumeSource, Container, ContainerPort,
    ExecAction, KeyToPath, NodeAffinity, NodeSelector, NodeSelectorRequirement, NodeSelectorTerm,
    PersistentVolumeClaim, PersistentVolumeClaimSpec, PodSpec, PodTemplateSpec, Probe,
    ResourceRequirements, SeccompProfile, SecretVolumeSource, SecurityContext, Service,
    ServicePort, ServiceSpec, Volume, VolumeMount, VolumeResourceRequirements,
};
use k8s_openapi::api::networking::v1::{
    NetworkPolicy, NetworkPolicyIngressRule, NetworkPolicyPeer, NetworkPolicyPort,
    NetworkPolicySpec,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta, OwnerReference};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube_quantity::ParsedQuantity;
use zeabur_builder_api::{annotations, labels};
use zeabur_builder_core::archive::sha256;
use zeabur_builder_core::daemon;

use crate::Placement;

/// The port build Jobs dial.
pub const PORT: i32 = 1234;
/// `app.kubernetes.io/name` of every buildkitd Pod, which the egress policy selects.
pub const APP: &str = "buildkitd";
/// `app.kubernetes.io/name` of the Pods that look for room on another node ([`room`]).
pub const ROOM_APP: &str = "buildkit-room";
const APP_LABEL: &str = "app.kubernetes.io/name";
const SOCKET: &str = "unix:///run/buildkit/buildkitd.sock";
/// The volume claim template of the cache.
const CACHE: &str = "cache";
/// The Secret, in the builder's namespace, that holds the default registry's CA alone. The
/// controller writes it when the registry has a CA of its own.
pub const REGISTRY_CA_SECRET: &str = "registry-ca";
/// Where buildkitd finds that Secret.
///
/// A Secret volume, not a `subPath`, so the kubelet updates the file when the CA rotates.
/// buildkitd reads it when it makes a TLS client for a registry and
/// keeps pull clients across builds, so a new CA also restarts it
/// ([`annotations::REGISTRY_CA_HASH`]).
pub const REGISTRY_CA_DIR: &str = "/etc/buildkit-registry-ca";

/// The Pod volume of [`REGISTRY_CA_SECRET`].
const REGISTRY_CA_VOLUME: &str = "registry-ca";

/// Whether the Pods of `set` trust `registry_ca`: they mount [`REGISTRY_CA_SECRET`] and started
/// with that CA. Daemons made by releases before the Secret do not mount it.
#[must_use]
pub fn trusts_registry_ca(set: &StatefulSet, registry_ca: Option<&str>) -> bool {
    let Some(ca) = registry_ca else {
        return true;
    };
    let template = set.spec.as_ref().map(|s| &s.template);
    let mounts = template
        .and_then(|t| t.spec.as_ref())
        .and_then(|p| p.volumes.as_ref())
        .is_some_and(|v| v.iter().any(|v| v.name == REGISTRY_CA_VOLUME));
    let started_with = template
        .and_then(|t| t.metadata.as_ref())
        .and_then(|m| m.annotations.as_ref())
        .and_then(|a| a.get(annotations::REGISTRY_CA_HASH));
    mounts && started_with == Some(&sha256(ca.as_bytes()))
}

/// How the container starts buildkitd (`sh -c START buildkitd <args>`): first, the TCP
/// connections of `RUN` steps get a maximum segment size that fits the Pod's interface, since
/// buildkit's bridge network has an MTU of 1500 and the Pod's is often smaller (1450 under
/// flannel's VXLAN). Without the rule buildkitd still starts.
const START: &str = "\
if iptables -t mangle -A FORWARD -p tcp --tcp-flags SYN,RST SYN -j TCPMSS --clamp-mss-to-pmtu; then
  echo \"RUN steps: TCP MSS clamped to the route MTU (eth0: $(cat /sys/class/net/eth0/mtu))\"
else
  echo 'warning: cannot clamp the TCP MSS of RUN steps; they may hang where the Pod MTU is under 1500' >&2
fi
exec buildkitd \"$@\"";

/// The capabilities buildkitd gets. In the Pod's user namespace they act only on that namespace.
const CAPABILITIES: [&str; 3] = [
    // overlayfs and the namespaces of `RUN` steps
    "SYS_ADMIN",
    // the bridge CNI of `RUN` steps and the TCP MSS clamp of `START`
    "NET_ADMIN",
    // runc opening a `RUN` step's mount namespace
    "SYS_PTRACE",
];

/// buildkitd's security context. `procMount: Unmasked` lets the bridge plugin write
/// `net.ipv4.ip_forward`; seccomp and `AppArmor` stay unconfined because runc creates a session
/// keyring for each `RUN` step.
fn security_context() -> SecurityContext {
    SecurityContext {
        capabilities: Some(Capabilities {
            add: Some(CAPABILITIES.map(str::to_owned).to_vec()),
            drop: None,
        }),
        proc_mount: Some("Unmasked".to_owned()),
        seccomp_profile: Some(SeccompProfile {
            type_: "Unconfined".to_owned(),
            localhost_profile: None,
        }),
        app_armor_profile: Some(AppArmorProfile {
            type_: "Unconfined".to_owned(),
            localhost_profile: None,
        }),
        ..SecurityContext::default()
    }
}

/// The Secret with a namespace's CA and certificates. buildkitd mounts its `ca.pem`, `cert.pem`
/// and `key.pem`; the controller copies the client pair into the namespace.
#[must_use]
pub fn tls_secret(namespace: &str) -> String {
    format!("{}-tls", daemon::name(namespace))
}

/// The cache claim of a namespace's daemon Pod: `<template>-<StatefulSet>-<ordinal>`
/// ([`getPersistentVolumeClaimName`]).
///
/// [`getPersistentVolumeClaimName`]: https://github.com/kubernetes/kubernetes/blob/v1.34.0/pkg/controller/statefulset/stateful_set_utils.go#L118-L121
#[must_use]
pub fn cache_claim(namespace: &str) -> String {
    format!("{CACHE}-{}", daemon::pod(namespace))
}

/// The build Namespace `namespace`, with UID `uid`, as the owner of its daemon's objects.
///
/// A namespaced object may have a cluster-scoped owner ([owners and dependents]).
/// `blockOwnerDeletion` stays false: setting it needs `update` on `namespaces/finalizers`.
///
/// [owners and dependents]: https://kubernetes.io/docs/concepts/overview/working-with-objects/owners-dependents/
#[must_use]
pub fn owner(namespace: &str, uid: &str) -> OwnerReference {
    OwnerReference {
        api_version: "v1".to_owned(),
        kind: "Namespace".to_owned(),
        name: namespace.to_owned(),
        uid: uid.to_owned(),
        block_owner_deletion: Some(false),
        controller: None,
    }
}

/// Whether `meta` names a Namespace other than the one with UID `uid` as its owner: the object
/// belongs to a deleted Namespace of the same name and waits for garbage collection.
#[must_use]
pub fn of_deleted_namespace(meta: &ObjectMeta, uid: &str) -> bool {
    meta.owner_references
        .iter()
        .flatten()
        .any(|o| o.kind == "Namespace" && o.api_version == "v1" && o.uid != uid)
}

/// What the controller decided for one namespace's buildkitd.
#[derive(Debug, Clone, Copy)]
pub struct DaemonInputs<'a> {
    /// The build namespace it serves.
    pub namespace: &'a str,
    /// The UID of that namespace, the owner of every object.
    pub namespace_uid: &'a str,
    /// The builder's namespace, where it runs.
    pub daemon_namespace: &'a str,
    /// `moby/buildkit`, rootful.
    pub image: &'a str,
    /// The `ConfigMap` with `buildkitd.toml`, in `daemon_namespace`.
    pub config_map: &'a str,
    /// 1 to run, 0 when idle.
    pub replicas: i32,
    /// The cache volume's size, such as `20Gi`.
    pub cache_size: &'a str,
    /// The cache volume's storage class; the cluster's default when unset.
    pub storage_class: Option<&'a str>,
    /// A sandboxed runtime, such as `kata` or `gvisor`; runc when unset.
    pub runtime_class: Option<&'a str>,
    /// Requests and limits of one build, as quantities such as `100m` and `512Mi`.
    pub resources: &'a Resources,
    /// Builds the daemon runs at once. The container's requests and limits are `resources` times
    /// this, since BuildKit has no limit per build.
    pub builds: u32,
    /// The nodes the daemon runs on.
    pub placement: &'a Placement,
    /// The default registry's CA, PEM, when it has one of its own.
    pub registry_ca: Option<&'a str>,
}

/// The resources of one build on the daemon.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resources {
    /// `requests.cpu`.
    pub cpu_request: Option<String>,
    /// `requests.memory`.
    pub memory_request: Option<String>,
    /// `limits.cpu`.
    pub cpu_limit: Option<String>,
    /// `limits.memory`.
    pub memory_limit: Option<String>,
}

/// A Kubernetes quantity, such as `250m`, `1.5Gi` or `1e3`, times `n`; `None` for anything
/// else, a zero or a negative number.
#[must_use]
pub fn times(quantity: &str, n: u32) -> Option<String> {
    let parsed = ParsedQuantity::try_from(quantity).ok()?;
    let zero = ParsedQuantity::try_from("0").ok()?;
    (n > 0 && parsed > zero).then(|| (parsed * n).to_string_with_precision(28))
}

/// Whether the quantity `a` is larger than `b`; `false` when either is not a quantity.
#[must_use]
pub fn exceeds(a: &str, b: &str) -> bool {
    match (ParsedQuantity::try_from(a), ParsedQuantity::try_from(b)) {
        (Ok(a), Ok(b)) => a > b,
        _ => false,
    }
}

/// The objects of one namespace's buildkitd.
#[derive(Debug, Clone, PartialEq)]
pub struct Daemon {
    /// The headless Service behind `<name>-0.<name>.<daemon namespace>.svc`.
    pub service: Service,
    /// The daemon itself.
    pub stateful_set: StatefulSet,
    /// Admits the build namespace's Pods on [`PORT`], and nothing else.
    pub network_policy: NetworkPolicy,
}

/// Builds the objects.
#[must_use]
pub fn daemon(inputs: &DaemonInputs<'_>) -> Daemon {
    let name = daemon::name(inputs.namespace);
    let selector = BTreeMap::from([
        (APP_LABEL.to_owned(), APP.to_owned()),
        (labels::NAMESPACE.to_owned(), inputs.namespace.to_owned()),
    ]);
    let mut object_labels = selector.clone();
    object_labels.insert(labels::MANAGED_BY.to_owned(), labels::MANAGER.to_owned());
    let meta = ObjectMeta {
        name: Some(name.clone()),
        namespace: Some(inputs.daemon_namespace.to_owned()),
        labels: Some(object_labels.clone()),
        owner_references: Some(vec![owner(inputs.namespace, inputs.namespace_uid)]),
        ..ObjectMeta::default()
    };

    let service = Service {
        metadata: meta.clone(),
        spec: Some(ServiceSpec {
            cluster_ip: Some("None".to_owned()),
            selector: Some(selector.clone()),
            ports: Some(vec![ServicePort {
                name: Some("grpc".to_owned()),
                port: PORT,
                ..ServicePort::default()
            }]),
            ..ServiceSpec::default()
        }),
        status: None,
    };

    let network_policy = network_policy(inputs.namespace, meta.clone(), selector.clone());

    let mut spec = StatefulSetSpec {
        service_name: Some(name),
        replicas: Some(inputs.replicas),
        pod_management_policy: Some("Parallel".to_owned()),
        persistent_volume_claim_retention_policy: Some(
            StatefulSetPersistentVolumeClaimRetentionPolicy {
                when_scaled: Some("Retain".to_owned()),
                when_deleted: Some("Delete".to_owned()),
            },
        ),
        selector: LabelSelector {
            match_labels: Some(selector),
            ..LabelSelector::default()
        },
        template: PodTemplateSpec {
            metadata: Some(ObjectMeta {
                labels: Some(object_labels),
                ..ObjectMeta::default()
            }),
            spec: Some(pod(inputs)),
        },
        volume_claim_templates: Some(vec![PersistentVolumeClaim {
            metadata: ObjectMeta {
                name: Some(CACHE.to_owned()),
                ..ObjectMeta::default()
            },
            spec: Some(PersistentVolumeClaimSpec {
                access_modes: Some(vec!["ReadWriteOnce".to_owned()]),
                storage_class_name: inputs.storage_class.map(str::to_owned),
                resources: Some(VolumeResourceRequirements {
                    requests: Some(BTreeMap::from([(
                        "storage".to_owned(),
                        Quantity(inputs.cache_size.to_owned()),
                    )])),
                    ..VolumeResourceRequirements::default()
                }),
                ..PersistentVolumeClaimSpec::default()
            }),
            status: None,
        }]),
        ..StatefulSetSpec::default()
    };
    let hash = spec_hash(&spec);
    // Outside the spec hash, so a new CA rolls the Pod and keeps the cache volume.
    if let (Some(ca), Some(template)) = (inputs.registry_ca, spec.template.metadata.as_mut()) {
        template.annotations = Some(BTreeMap::from([(
            annotations::REGISTRY_CA_HASH.to_owned(),
            sha256(ca.as_bytes()),
        )]));
    }
    let stateful_set = StatefulSet {
        metadata: ObjectMeta {
            annotations: Some(BTreeMap::from([(annotations::SPEC_HASH.to_owned(), hash)])),
            ..meta
        },
        spec: Some(spec),
        status: None,
    };

    Daemon {
        service,
        stateful_set,
        network_policy,
    }
}

fn spec_hash(spec: &StatefulSetSpec) -> String {
    sha256(&serde_json::to_vec(spec).unwrap_or_default())
}

/// A `StatefulSet` that asks the scheduler whether the daemon would start on one of the nodes
/// `elsewhere` with a new cache.
///
/// Its Pod has the daemon's requests, node selector, tolerations, runtime class and claim, and only
/// sleeps. The scheduler gives a Pod its node after the Pod's volume is made, so a Pod with a node
/// shows that the node has the room and the disk. It keeps the room until it is deleted.
#[must_use]
pub fn room(inputs: &DaemonInputs<'_>, elsewhere: NodeSelector) -> StatefulSet {
    let mut set = daemon(inputs).stateful_set;
    let name = daemon::room(inputs.namespace);
    let relabel = |labels: Option<&mut BTreeMap<String, String>>| {
        if let Some(labels) = labels {
            labels.insert(APP_LABEL.to_owned(), ROOM_APP.to_owned());
        }
    };
    relabel(set.metadata.labels.as_mut());
    set.metadata.name = Some(name.clone());
    if let Some(spec) = &mut set.spec {
        spec.service_name = Some(name);
        spec.replicas = Some(1);
        relabel(spec.selector.match_labels.as_mut());
        if let Some(meta) = &mut spec.template.metadata {
            relabel(meta.labels.as_mut());
            meta.annotations = None;
        }
        if let Some(pod) = &mut spec.template.spec {
            pod.affinity = Some(Affinity {
                node_affinity: Some(NodeAffinity {
                    required_during_scheduling_ignored_during_execution: Some(elsewhere),
                    ..NodeAffinity::default()
                }),
                ..Affinity::default()
            });
            pod.termination_grace_period_seconds = Some(1);
            pod.volumes = None;
            for container in &mut pod.containers {
                *container = Container {
                    name: container.name.clone(),
                    image: container.image.take(),
                    command: Some(["sleep", "infinity"].map(str::to_owned).to_vec()),
                    resources: container.resources.take(),
                    ..Container::default()
                };
            }
        }
        set.metadata.annotations = Some(BTreeMap::from([(
            annotations::SPEC_HASH.to_owned(),
            spec_hash(spec),
        )]));
    }
    set
}

/// The nodes that `volume`, the node affinity of a volume, does not match. `None` when it matches
/// no node, or has an operator without an opposite.
///
/// The terms of a node selector are alternatives and the requirements of a term hold together, so
/// the opposite takes one requirement of every term and turns it around.
#[must_use]
pub fn outside(volume: &NodeSelector) -> Option<NodeSelector> {
    let opposite = |requirement: &NodeSelectorRequirement| {
        let operator = match requirement.operator.as_str() {
            "In" => "NotIn",
            "NotIn" => "In",
            "Exists" => "DoesNotExist",
            "DoesNotExist" => "Exists",
            _ => return None,
        };
        Some(NodeSelectorRequirement {
            operator: operator.to_owned(),
            ..requirement.clone()
        })
    };
    let mut outside = vec![NodeSelectorTerm::default()];
    let mut matches_some = false;
    for term in &volume.node_selector_terms {
        let expressions = term.match_expressions.iter().flatten();
        let fields = term.match_fields.iter().flatten();
        let mut turned = Vec::new();
        for (requirement, is_field) in expressions
            .map(|r| (r, false))
            .chain(fields.map(|r| (r, true)))
        {
            turned.push((opposite(requirement)?, is_field));
        }
        // A term without requirements matches no node.
        if turned.is_empty() {
            continue;
        }
        matches_some = true;
        outside = outside
            .iter()
            .flat_map(|kept| {
                turned.iter().map(|(requirement, is_field)| {
                    let mut term = kept.clone();
                    let list = if *is_field {
                        &mut term.match_fields
                    } else {
                        &mut term.match_expressions
                    };
                    list.get_or_insert_default().push(requirement.clone());
                    term
                })
            })
            .collect();
    }
    matches_some.then_some(NodeSelector {
        node_selector_terms: outside,
    })
}

/// Admits Pods of `namespace` on [`PORT`]; every other ingress is dropped once a policy selects
/// the Pod.
fn network_policy(
    namespace: &str,
    meta: ObjectMeta,
    selector: BTreeMap<String, String>,
) -> NetworkPolicy {
    NetworkPolicy {
        metadata: meta,
        spec: Some(NetworkPolicySpec {
            pod_selector: Some(LabelSelector {
                match_labels: Some(selector),
                ..LabelSelector::default()
            }),
            policy_types: Some(vec!["Ingress".to_owned()]),
            ingress: Some(vec![NetworkPolicyIngressRule {
                from: Some(vec![NetworkPolicyPeer {
                    namespace_selector: Some(LabelSelector {
                        match_labels: Some(BTreeMap::from([(
                            "kubernetes.io/metadata.name".to_owned(),
                            namespace.to_owned(),
                        )])),
                        ..LabelSelector::default()
                    }),
                    ..NetworkPolicyPeer::default()
                }]),
                ports: Some(vec![NetworkPolicyPort {
                    port: Some(IntOrString::Int(PORT)),
                    protocol: Some("TCP".to_owned()),
                    ..NetworkPolicyPort::default()
                }]),
            }]),
            ..NetworkPolicySpec::default()
        }),
    }
}

/// `request`, or `limit` when that is lower: Kubernetes rejects a request above its limit.
pub(crate) fn within(request: Option<&String>, limit: Option<&String>) -> Option<String> {
    let lower = |request: &str, limit: &str| {
        let (request, limit) = (
            ParsedQuantity::try_from(request).ok()?,
            ParsedQuantity::try_from(limit).ok()?,
        );
        (limit < request).then_some(())
    };
    match (request, limit) {
        (Some(r), Some(l)) if lower(r, l).is_some() => Some(l.clone()),
        _ => request.cloned(),
    }
}

/// The container's requests and limits: one build's, times the builds the daemon runs.
fn requirements(inputs: &DaemonInputs<'_>) -> ResourceRequirements {
    let resources = inputs.resources;
    let quantities = |pairs: [(&str, &Option<String>); 2]| {
        let map: BTreeMap<String, Quantity> = pairs
            .iter()
            .filter_map(|(key, quantity)| {
                let quantity = quantity.as_deref()?;
                let scaled =
                    times(quantity, inputs.builds.max(1)).unwrap_or_else(|| quantity.to_owned());
                Some(((*key).to_owned(), Quantity(scaled)))
            })
            .collect();
        (!map.is_empty()).then_some(map)
    };
    ResourceRequirements {
        requests: quantities([
            (
                "cpu",
                &within(resources.cpu_request.as_ref(), resources.cpu_limit.as_ref()),
            ),
            (
                "memory",
                &within(
                    resources.memory_request.as_ref(),
                    resources.memory_limit.as_ref(),
                ),
            ),
        ]),
        limits: quantities([
            ("cpu", &resources.cpu_limit),
            ("memory", &resources.memory_limit),
        ]),
        ..ResourceRequirements::default()
    }
}

fn pod(inputs: &DaemonInputs<'_>) -> PodSpec {
    let probe = |initial, period| Probe {
        exec: Some(ExecAction {
            command: Some(
                ["buildctl", "--addr", SOCKET, "debug", "workers"]
                    .map(str::to_owned)
                    .to_vec(),
            ),
        }),
        initial_delay_seconds: Some(initial),
        period_seconds: Some(period),
        ..Probe::default()
    };
    PodSpec {
        host_users: Some(false),
        runtime_class_name: inputs.runtime_class.map(str::to_owned),
        node_selector: inputs.placement.node_selector(),
        tolerations: inputs.placement.tolerations(),
        automount_service_account_token: Some(false),
        enable_service_links: Some(false),
        containers: vec![Container {
            name: "buildkitd".to_owned(),
            image: Some(inputs.image.to_owned()),
            command: Some(
                ["/bin/sh", "-c", START, "buildkitd"]
                    .map(str::to_owned)
                    .to_vec(),
            ),
            args: Some(vec![
                "--config=/etc/buildkit/buildkitd.toml".to_owned(),
                format!("--addr={SOCKET}"),
                format!("--addr=tcp://0.0.0.0:{PORT}"),
                "--tlscacert=/certs/ca.pem".to_owned(),
                "--tlscert=/certs/cert.pem".to_owned(),
                "--tlskey=/certs/key.pem".to_owned(),
            ]),
            ports: Some(vec![ContainerPort {
                name: Some("grpc".to_owned()),
                container_port: PORT,
                ..ContainerPort::default()
            }]),
            readiness_probe: Some(probe(1, 2)),
            liveness_probe: Some(probe(10, 30)),
            security_context: Some(security_context()),
            resources: Some(requirements(inputs)),
            volume_mounts: Some(vec![
                mount("config", "/etc/buildkit", true),
                mount("certs", "/certs", true),
                mount(REGISTRY_CA_VOLUME, REGISTRY_CA_DIR, true),
                mount(CACHE, "/var/lib/buildkit", false),
            ]),
            ..Container::default()
        }],
        volumes: Some(vec![
            Volume {
                name: "config".to_owned(),
                config_map: Some(ConfigMapVolumeSource {
                    name: inputs.config_map.to_owned(),
                    ..ConfigMapVolumeSource::default()
                }),
                ..Volume::default()
            },
            Volume {
                name: "certs".to_owned(),
                secret: Some(SecretVolumeSource {
                    secret_name: Some(tls_secret(inputs.namespace)),
                    items: Some(
                        ["ca.pem", "cert.pem", "key.pem"]
                            .map(|key| KeyToPath {
                                key: key.to_owned(),
                                path: key.to_owned(),
                                mode: None,
                            })
                            .to_vec(),
                    ),
                    default_mode: Some(0o400),
                    ..SecretVolumeSource::default()
                }),
                ..Volume::default()
            },
            // Optional: a registry with a public CA has no such Secret.
            Volume {
                name: REGISTRY_CA_VOLUME.to_owned(),
                secret: Some(SecretVolumeSource {
                    secret_name: Some(REGISTRY_CA_SECRET.to_owned()),
                    optional: Some(true),
                    ..SecretVolumeSource::default()
                }),
                ..Volume::default()
            },
        ]),
        ..PodSpec::default()
    }
}

fn mount(name: &str, path: &str, read_only: bool) -> VolumeMount {
    VolumeMount {
        name: name.to_owned(),
        mount_path: path.to_owned(),
        read_only: read_only.then_some(true),
        ..VolumeMount::default()
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    fn inputs(resources: &Resources) -> DaemonInputs<'_> {
        DaemonInputs {
            namespace: "team-a",
            namespace_uid: "0b9c2f4e-team-a",
            daemon_namespace: "builder-system",
            image: "docker.io/moby/buildkit:v0.34.2",
            config_map: "buildkitd",
            replicas: 1,
            cache_size: "20Gi",
            storage_class: None,
            runtime_class: None,
            resources,
            builds: 1,
            placement: &NOWHERE,
            registry_ca: None,
        }
    }

    static NOWHERE: Placement = Placement {
        node_selector: BTreeMap::new(),
        tolerations: Vec::new(),
    };

    #[test]
    fn a_new_registry_ca_changes_the_pod_and_not_the_spec_hash() {
        let resources = Resources::default();
        let ca_of = |ca| {
            let set = daemon(&DaemonInputs {
                registry_ca: ca,
                ..inputs(&resources)
            })
            .stateful_set;
            let template = set
                .spec
                .and_then(|s| s.template.metadata)
                .and_then(|m| m.annotations)
                .and_then(|a| a.get(annotations::REGISTRY_CA_HASH).cloned());
            (set.metadata.annotations, template)
        };
        let (none, no_ca) = ca_of(None);
        let (first, first_ca) = ca_of(Some("first"));
        let (second, second_ca) = ca_of(Some("second"));
        assert_eq!(no_ca, None);
        assert_ne!(first_ca, second_ca);
        assert_eq!((&none, &first), (&second, &second));
    }

    #[test]
    fn golden() {
        let resources = Resources {
            cpu_request: Some("100m".to_owned()),
            memory_request: Some("256Mi".to_owned()),
            cpu_limit: Some("1".to_owned()),
            memory_limit: Some("1Gi".to_owned()),
        };
        let daemon = daemon(&inputs(&resources));
        let actual = serde_json::to_string_pretty(&(
            daemon.service,
            daemon.stateful_set,
            daemon.network_policy,
        ))
        .unwrap()
            + "\n";
        if std::env::var_os("ZEABUR_BUILDER_BLESS").is_some() {
            let path = format!("{}/golden/buildkitd.json", env!("CARGO_MANIFEST_DIR"));
            std::fs::write(path, &actual).unwrap();
            return;
        }
        assert_eq!(
            include_str!("../golden/buildkitd.json"),
            actual,
            "golden/buildkitd.json is stale"
        );
    }

    #[test]
    fn certificate_secret_matches_the_pod() {
        let resources = Resources::default();
        let daemon = daemon(&inputs(&resources));
        let pod = daemon.stateful_set.spec.unwrap().template.spec.unwrap();
        let certs = pod
            .volumes
            .unwrap()
            .into_iter()
            .find(|v| v.name == "certs")
            .unwrap();
        assert_eq!(
            certs.secret.unwrap().secret_name.as_deref(),
            Some(tls_secret("team-a").as_str())
        );
        assert_eq!(pod.containers[0].resources.as_ref().unwrap().requests, None);
    }

    #[test]
    fn limits_grow_with_the_builds_it_runs() {
        let resources = Resources {
            cpu_request: Some("100m".to_owned()),
            memory_request: Some("256Mi".to_owned()),
            cpu_limit: Some("1".to_owned()),
            memory_limit: Some("1Gi".to_owned()),
        };
        let mut inputs = inputs(&resources);
        inputs.builds = 3;
        let pod = daemon(&inputs)
            .stateful_set
            .spec
            .unwrap()
            .template
            .spec
            .unwrap();
        let container = pod.containers[0].resources.clone().unwrap();
        let text = |m: Option<BTreeMap<String, Quantity>>, key: &str| m.unwrap()[key].0.clone();
        assert_eq!(text(container.limits.clone(), "cpu"), "3");
        assert_eq!(text(container.limits, "memory"), "3Gi");
        assert_eq!(text(container.requests.clone(), "cpu"), "300m");
        assert_eq!(text(container.requests, "memory"), "768Mi");
    }

    #[test]
    fn requests_stay_within_lowered_limits() {
        let resources = Resources {
            cpu_request: Some("100m".to_owned()),
            memory_request: Some("256Mi".to_owned()),
            cpu_limit: Some("50m".to_owned()),
            memory_limit: Some("128Mi".to_owned()),
        };
        for (builds, cpu, memory) in [(1, "50m", "128Mi"), (2, "100m", "256Mi")] {
            let mut inputs = inputs(&resources);
            inputs.builds = builds;
            let container = requirements(&inputs);
            let text = |m: Option<BTreeMap<String, Quantity>>, key: &str| m.unwrap()[key].0.clone();
            assert_eq!(text(container.requests.clone(), "cpu"), cpu);
            assert_eq!(text(container.requests, "memory"), memory);
            assert_eq!(text(container.limits.clone(), "cpu"), cpu);
            assert_eq!(text(container.limits, "memory"), memory);
        }
    }

    #[test]
    fn quantities_multiply() {
        assert_eq!(times("1", 2).as_deref(), Some("2"));
        assert_eq!(times("1.5Gi", 2).as_deref(), Some("3Gi"));
        assert_eq!(times("250m", 3).as_deref(), Some("750m"));
        assert_eq!(times("1e3", 2).as_deref(), Some("2000"));
        for bad in ["", "0", "-1", "abc", "1Xi", "1Gi ", "m"] {
            assert_eq!(times(bad, 2), None, "{bad:?}");
        }
        assert_eq!(times("1", 0), None);
    }

    #[test]
    fn sandbox_is_optional() {
        let resources = Resources::default();
        let mut inputs = inputs(&resources);
        inputs.runtime_class = Some("kata");
        inputs.replicas = 0;
        let set = daemon(&inputs).stateful_set.spec.unwrap();
        assert_eq!(set.replicas, Some(0));
        let pod = set.template.spec.unwrap();
        assert_eq!(pod.runtime_class_name.as_deref(), Some("kata"));
        assert_eq!(pod.host_users, Some(false));
    }

    #[test]
    fn the_room_is_what_the_daemon_needs_on_another_node() {
        let resources = Resources {
            memory_request: Some("512Mi".to_owned()),
            ..Resources::default()
        };
        let placement = crate::tests::build_node();
        let mut inputs = inputs(&resources);
        inputs.placement = &placement;
        inputs.runtime_class = Some("kata");
        inputs.storage_class = Some("local-path");
        inputs.registry_ca = Some("ca");
        let elsewhere = selector(vec![term(vec![requirement("host", "NotIn", &["a"])])]);
        let daemon = daemon(&inputs).stateful_set;
        let room = room(&inputs, elsewhere.clone());
        assert_eq!(
            room.metadata.owner_references,
            daemon.metadata.owner_references
        );
        let (room, daemon) = (room.spec.unwrap(), daemon.spec.unwrap());
        // The scheduler and the policy of the chart look at these.
        assert_eq!(room.volume_claim_templates, daemon.volume_claim_templates);
        assert_eq!(
            room.persistent_volume_claim_retention_policy,
            daemon.persistent_volume_claim_retention_policy
        );
        assert_ne!(room.selector, daemon.selector);
        assert_eq!(
            room.selector.match_labels.as_ref().unwrap()[APP_LABEL],
            room.template.metadata.unwrap().labels.unwrap()[APP_LABEL]
        );
        let (room, daemon) = (room.template.spec.unwrap(), daemon.template.spec.unwrap());
        assert_eq!(room.node_selector, daemon.node_selector);
        assert_eq!(room.tolerations, daemon.tolerations);
        assert_eq!(room.runtime_class_name, daemon.runtime_class_name);
        assert_eq!(room.host_users, Some(false));
        assert_eq!(room.automount_service_account_token, Some(false));
        assert_eq!(room.containers[0].image, daemon.containers[0].image);
        assert_eq!(room.containers[0].resources, daemon.containers[0].resources);
        assert_eq!(room.containers[0].security_context, None);
        assert_eq!(
            room.affinity
                .unwrap()
                .node_affinity
                .unwrap()
                .required_during_scheduling_ignored_during_execution,
            Some(elsewhere)
        );
    }

    fn requirement(key: &str, operator: &str, values: &[&str]) -> NodeSelectorRequirement {
        NodeSelectorRequirement {
            key: key.to_owned(),
            operator: operator.to_owned(),
            values: (!values.is_empty()).then(|| values.iter().map(|v| (*v).to_owned()).collect()),
        }
    }

    fn term(expressions: Vec<NodeSelectorRequirement>) -> NodeSelectorTerm {
        NodeSelectorTerm {
            match_expressions: Some(expressions),
            match_fields: None,
        }
    }

    fn selector(node_selector_terms: Vec<NodeSelectorTerm>) -> NodeSelector {
        NodeSelector {
            node_selector_terms,
        }
    }

    #[test]
    fn outside_is_every_node_the_volume_does_not_match() {
        let host = |operator| requirement("kubernetes.io/hostname", operator, &["a"]);
        let zone = |operator| requirement("zone", operator, &["z"]);
        for (volume, want) in [
            // local-path and local volumes.
            (
                vec![term(vec![host("In")])],
                Some(vec![term(vec![host("NotIn")])]),
            ),
            (
                vec![term(vec![host("In"), zone("In")])],
                Some(vec![term(vec![host("NotIn")]), term(vec![zone("NotIn")])]),
            ),
            (
                vec![term(vec![host("In")]), term(vec![zone("In")])],
                Some(vec![term(vec![host("NotIn"), zone("NotIn")])]),
            ),
            (
                vec![
                    term(vec![requirement("local", "Exists", &[])]),
                    term(vec![]),
                ],
                Some(vec![term(vec![requirement("local", "DoesNotExist", &[])])]),
            ),
            (vec![term(vec![requirement("disks", "Gt", &["1"])])], None),
            (vec![term(vec![])], None),
            (vec![], None),
        ] {
            assert_eq!(
                outside(&selector(volume.clone())),
                want.map(selector),
                "{volume:?}"
            );
        }
        let by_name = |operator| {
            selector(vec![NodeSelectorTerm {
                match_expressions: None,
                match_fields: Some(vec![requirement("metadata.name", operator, &["a"])]),
            }])
        };
        assert_eq!(outside(&by_name("In")), Some(by_name("NotIn")));
    }

    #[test]
    fn daemons_run_on_the_build_node() {
        let resources = Resources::default();
        let placement = crate::tests::build_node();
        let mut inputs = inputs(&resources);
        inputs.placement = &placement;
        let pod = daemon(&inputs)
            .stateful_set
            .spec
            .unwrap()
            .template
            .spec
            .unwrap();
        assert_eq!(pod.node_selector, Some(placement.node_selector));
        assert_eq!(pod.tolerations, Some(placement.tolerations));
    }
}
