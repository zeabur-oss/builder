//! The rights the controller needs in a namespace that builds, which the chart's
//! `<release>-zeabur-builder-namespace` `ClusterRole` holds. With `rbac.clusterWide=false` an
//! administrator binds it in each such namespace (docs/operations/controller-permissions.mdx).

use k8s_openapi::api::authorization::v1::{
    ResourceAttributes, SelfSubjectAccessReview, SelfSubjectAccessReviewSpec,
};
use kube::Client;
use kube::api::{Api, PostParams};

/// One rule of the namespace role: API group, resource and verb.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Right {
    group: &'static str,
    resource: &'static str,
    verb: &'static str,
}

/// The rules of the namespace role, in `deploy/chart/templates/rbac.yaml`.
const NAMESPACE_ROLE: [Right; 6] = [
    Right {
        group: "",
        resource: "secrets",
        verb: "get",
    },
    Right {
        group: "",
        resource: "secrets",
        verb: "create",
    },
    Right {
        group: "",
        resource: "secrets",
        verb: "patch",
    },
    Right {
        group: "batch",
        resource: "jobs",
        verb: "create",
    },
    Right {
        group: "batch",
        resource: "jobs",
        verb: "delete",
    },
    Right {
        group: "batch",
        resource: "jobs",
        verb: "patch",
    },
];

/// The rules of the namespace role that kube-apiserver does not allow the controller in
/// `namespace`, from one `SelfSubjectAccessReview` each.
#[expect(
    clippy::disallowed_methods,
    reason = "kube-apiserver answers a SelfSubjectAccessReview and does not store it"
)]
pub(crate) async fn missing(client: &Client, namespace: &str) -> Result<Vec<Right>, kube::Error> {
    let reviews: Api<SelfSubjectAccessReview> = Api::all(client.clone());
    let mut missing = Vec::new();
    for right in NAMESPACE_ROLE {
        let review = SelfSubjectAccessReview {
            spec: SelfSubjectAccessReviewSpec {
                resource_attributes: Some(ResourceAttributes {
                    namespace: Some(namespace.to_owned()),
                    group: Some(right.group.to_owned()),
                    resource: Some(right.resource.to_owned()),
                    verb: Some(right.verb.to_owned()),
                    ..ResourceAttributes::default()
                }),
                ..SelfSubjectAccessReviewSpec::default()
            },
            ..SelfSubjectAccessReview::default()
        };
        let answer = reviews.create(&PostParams::default(), &review).await?;
        if !answer.status.is_some_and(|s| s.allowed) {
            missing.push(right);
        }
    }
    Ok(missing)
}

/// Why a run in `namespace` fails when the controller lacks `missing` there: `refusal` is
/// kube-apiserver's message, and `role` the `ClusterRole` to bind, when the controller knows it.
pub(crate) fn unbound(
    namespace: &str,
    missing: &[Right],
    refusal: &str,
    role: Option<&str>,
) -> String {
    let rights = missing
        .iter()
        .map(|r| format!("{} {}", r.verb, r.resource))
        .collect::<Vec<_>>()
        .join(", ");
    let role = role.map_or_else(
        || "the controller's namespace ClusterRole".to_owned(),
        |role| format!("the ClusterRole {role}"),
    );
    let refusal: String = refusal.chars().take(REFUSAL).collect();
    format!(
        "the controller may not {rights} in {namespace} ({refusal}): bind {role} to the \
         controller's ServiceAccount in {namespace} with a RoleBinding"
    )
}

/// The most characters of kube-apiserver's message a run's message repeats.
const REFUSAL: usize = 512;

#[cfg(test)]
mod tests {
    use super::*;

    const REFUSED: &str = "secrets \"run-1-buildkit-client\" is forbidden: User \
        \"system:serviceaccount:builder-system:zeabur-builder\" cannot create resource \"secrets\" \
        in API group \"\" in the namespace \"team-c\"";

    #[test]
    fn the_message_names_the_rights_and_the_role_to_bind() {
        let message = unbound(
            "team-c",
            &NAMESPACE_ROLE[1..4],
            REFUSED,
            Some("builder-zeabur-builder-namespace"),
        );
        assert_eq!(
            message,
            format!(
                "the controller may not create secrets, patch secrets, create jobs in team-c \
                 ({REFUSED}): bind the ClusterRole builder-zeabur-builder-namespace to the \
                 controller's ServiceAccount in team-c with a RoleBinding"
            )
        );
    }

    #[test]
    fn without_a_role_name_the_message_still_says_what_to_bind() {
        let message = unbound("team-c", &NAMESPACE_ROLE[..1], "forbidden", None);
        assert!(
            message.ends_with(
                "bind the controller's namespace ClusterRole to the controller's \
                 ServiceAccount in team-c with a RoleBinding"
            ),
            "{message}"
        );
    }

    #[test]
    fn a_long_refusal_is_cut() {
        let message = unbound("team-c", &NAMESPACE_ROLE[..1], &"x".repeat(4096), None);
        assert!(message.len() < 1024, "{}", message.len());
    }
}
