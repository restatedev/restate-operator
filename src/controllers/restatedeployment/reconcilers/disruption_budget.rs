use std::collections::BTreeMap;

use k8s_openapi::api::policy::v1::PodDisruptionBudget;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;
use kube::ResourceExt;
use kube::api::{Api, Patch, PatchParams};
use serde_json::{Value, json};
use tracing::*;

use crate::controllers::restatedeployment::controller::{APP_MANAGED_BY_LABEL, OWNED_BY_LABEL};
use crate::resources::restatedeployments::RestateDeployment;
use crate::{Error, Result};

/// Field manager used for server-side applies of operator-managed PDBs.
const FIELD_MANAGER: &str = "restate-operator/disruption-budget";

/// The label Knative puts on every pod of a Configuration's Revisions.
pub(crate) const CONFIGURATION_POD_LABEL: &str = "serving.knative.dev/configuration";

/// Build the PodDisruptionBudget for a single version.
///
/// `template` is the user-supplied pass-through PDB `.spec` (without `selector`).
/// The operator injects `selector` as labels only this version's pods carry (the
/// ReplicaSet selector with its pod-template-hash, or the Knative Configuration
/// label), so healthy pods of other versions can't make room for evicting this one's.
///
/// The PDB shares the version's name (its ReplicaSet or Configuration, 1:1) and is
/// owned by that object, so it is garbage-collected when the version is removed.
pub(crate) fn build_version_pdb(
    rsd: &RestateDeployment,
    owner_ref: OwnerReference,
    namespace: &str,
    versioned_name: &str,
    match_labels: &BTreeMap<String, String>,
    template: &Value,
) -> Value {
    let mut spec = template.clone();
    if !spec.is_object() {
        spec = json!({});
    }
    let spec_obj = spec.as_object_mut().expect("spec is a JSON object");

    if spec_obj.contains_key("selector") {
        warn!(
            "podDisruptionBudget template for {versioned_name} sets selector; the operator manages it per version and is overriding the provided value (it should be omitted)"
        );
    }
    spec_obj.insert(
        "selector".to_string(),
        json!({ "matchLabels": match_labels }),
    );

    json!({
        "apiVersion": "policy/v1",
        "kind": "PodDisruptionBudget",
        "metadata": {
            "name": versioned_name,
            "namespace": namespace,
            "labels": {
                APP_MANAGED_BY_LABEL: "restate-operator",
                OWNED_BY_LABEL: rsd.name_any(),
            },
            "ownerReferences": [owner_ref],
        },
        "spec": spec,
    })
}

/// Create or update the PDB for a version (server-side apply).
pub(crate) async fn reconcile_version_pdb(
    client: &kube::Client,
    rsd: &RestateDeployment,
    owner_ref: OwnerReference,
    namespace: &str,
    versioned_name: &str,
    match_labels: &BTreeMap<String, String>,
    template: &Value,
) -> Result<()> {
    let pdb = build_version_pdb(
        rsd,
        owner_ref,
        namespace,
        versioned_name,
        match_labels,
        template,
    );
    let api: Api<PodDisruptionBudget> = Api::namespaced(client.clone(), namespace);

    debug!("Applying PDB {versioned_name} in namespace {namespace}");
    api.patch(
        versioned_name,
        &PatchParams::apply(FIELD_MANAGER).force(),
        &Patch::Apply(&pdb),
    )
    .await?;

    Ok(())
}

/// Delete the PDB for a version if it exists. Idempotent: a missing PDB is not an error.
pub(crate) async fn delete_version_pdb(
    client: &kube::Client,
    namespace: &str,
    versioned_name: &str,
) -> Result<()> {
    let api: Api<PodDisruptionBudget> = Api::namespaced(client.clone(), namespace);
    match api.delete(versioned_name, &Default::default()).await {
        Ok(_) => {
            debug!("Deleted PDB {versioned_name} in namespace {namespace}");
            Ok(())
        }
        Err(kube::Error::Api(err)) if err.code == 404 => Ok(()),
        Err(err) => Err(Error::KubeError(err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::api::apps::v1::ReplicaSet;
    use kube::Resource;

    fn make_rsd() -> RestateDeployment {
        let spec = serde_json::from_value(json!({
            "replicas": 2,
            "revisionHistoryLimit": 10,
            "template": {
                "metadata": null,
                "spec": { "containers": [{ "name": "main", "image": "greeter:v1" }] }
            },
            "restate": {
                "register": { "cluster": null, "cloud": null, "service": null, "url": "http://localhost:9070/" },
                "servicePath": null,
                "useHttp11": null,
                "drainDelaySeconds": null
            }
        }))
        .expect("test RestateDeploymentSpec deserializes");

        let mut rsd = RestateDeployment::new("greeter", spec);
        rsd.metadata.uid = Some("uid-123".to_string());
        rsd
    }

    fn make_replicaset() -> ReplicaSet {
        serde_json::from_value(json!({
            "apiVersion": "apps/v1",
            "kind": "ReplicaSet",
            "metadata": { "name": "greeter-abc", "namespace": "ns", "uid": "rs-uid-456" },
        }))
        .expect("test ReplicaSet deserializes")
    }

    fn match_labels() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("app".to_string(), "greeter".to_string()),
            ("pod-template-hash".to_string(), "abc".to_string()),
        ])
    }

    fn build(template: Value) -> Value {
        build_version_pdb(
            &make_rsd(),
            make_replicaset()
                .owner_ref(&())
                .expect("ReplicaSet to have a uid"),
            "ns",
            "greeter-abc",
            &match_labels(),
            &template,
        )
    }

    #[test]
    fn selects_only_this_versions_pods() {
        let pdb = build(json!({ "maxUnavailable": 1 }));
        assert_eq!(
            pdb["spec"]["selector"],
            json!({ "matchLabels": { "app": "greeter", "pod-template-hash": "abc" } })
        );
    }

    #[test]
    fn overrides_a_user_supplied_selector() {
        let pdb = build(json!({
            "maxUnavailable": 1,
            "selector": { "matchLabels": { "app": "greeter" } }
        }));
        assert_eq!(
            pdb["spec"]["selector"]["matchLabels"]["pod-template-hash"],
            "abc"
        );
    }

    #[test]
    fn passes_the_budget_through() {
        let pdb = build(json!({
            "maxUnavailable": "50%",
            "unhealthyPodEvictionPolicy": "AlwaysAllow"
        }));
        assert_eq!(pdb["spec"]["maxUnavailable"], "50%");
        assert_eq!(pdb["spec"]["unhealthyPodEvictionPolicy"], "AlwaysAllow");
    }

    #[test]
    fn is_owned_by_the_versions_replicaset() {
        let pdb = build(json!({ "maxUnavailable": 1 }));
        assert_eq!(pdb["metadata"]["name"], "greeter-abc");
        let owner = &pdb["metadata"]["ownerReferences"][0];
        assert_eq!(owner["kind"], "ReplicaSet");
        assert_eq!(owner["name"], "greeter-abc");
        assert_eq!(owner["uid"], "rs-uid-456");
        assert_eq!(pdb["metadata"]["labels"][OWNED_BY_LABEL], "greeter");
    }
}
