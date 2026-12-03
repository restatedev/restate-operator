use std::collections::BTreeMap;
use std::time::Duration;

use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::{Api, DeleteParams, PartialObjectMetaExt, Patch, PatchParams, PropagationPolicy};
use kube::runtime::events::{Event, EventType};
use kube::runtime::reflector::ObjectRef;
use kube::{Resource, ResourceExt};
use serde_json::json;
use tracing::*;
use url::Url;

use crate::controllers::owned_annotations;
use crate::controllers::restatedeployment::cleanup::{
    BlockingVersion, CleanupMode, CleanupOutcome, DeploymentUsageMap,
    RESTATE_REMOVE_VERSION_AT_ANNOTATION, retain_for_rollback, schedule_version_removal,
    unschedule_version_removal,
};
use crate::controllers::restatedeployment::controller::{
    Context, RESTATE_DEPLOYMENT_ID_ANNOTATION, propagated_labels,
};
use crate::controllers::restatedeployment::reconcilers::replicaset::generate_pod_template_hash;
use crate::controllers::restatedeployment::registration;
use crate::resources::knative::{
    Configuration, ConfigurationTemplateMetadata, ConfigurationTemplateSpec,
    ConfigurationTemplateSpecContainers, Revision, Route, RouteSpec, RouteTraffic,
};

use crate::resources::restatedeployments::{KnativeDeploymentStatus, RestateDeployment};
use crate::{Error, Result};

const RESTATE_TAG_ANNOTATION: &str = "restate.dev/tag";
const RESTATE_REGISTERED_AT_ANNOTATION: &str = "restate.dev/registered-at";
const RESTATE_DEPLOYMENT_ANNOTATION: &str = "restate.dev/deployment";
const RESTATE_POD_TEMPLATE_ANNOTATION: &str = "restate.dev/pod-template";
const KNATIVE_INITIAL_SCALE_ANNOTATION: &str = "autoscaling.knative.dev/initial-scale";
const KNATIVE_MIN_SCALE_ANNOTATION: &str = "autoscaling.knative.dev/min-scale";
const KNATIVE_MAX_SCALE_ANNOTATION: &str = "autoscaling.knative.dev/max-scale";
const KNATIVE_CONFIGURATION_LABEL: &str = "serving.knative.dev/configuration";

/// Main Knative reconciliation function
/// Updates status in-place and returns the next_removal time for requeue logic
pub async fn reconcile_knative(
    ctx: &Context,
    rsd: &RestateDeployment,
    namespace: &str,
    status: &mut crate::resources::restatedeployments::RestateDeploymentStatus,
) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
    trace!(
        namespace = %namespace,
        name = %rsd.name_any(),
        "Reconciling Knative deployment"
    );

    // Determine new tag for this deployment and hence the Configuration and Route names
    let tag = determine_tag(rsd)?;
    trace!(tag = %tag, "Determined deployment tag");

    // Early status update based on tag change
    let config_name = format!("{}-{}", rsd.name_any(), tag);
    let route_name = format!("{}-{}", rsd.name_any(), tag);

    if status.knative.is_none() {
        status.knative = Some(KnativeDeploymentStatus::default());
    }

    let current_config_name = status
        .knative
        .as_ref()
        .and_then(|s| s.configuration_name.as_ref())
        .cloned();

    // If a new tag is detected, immediately update status fields to reflect the change
    // This prevents showing stale information from the previous generation
    if current_config_name.as_ref() != Some(&config_name) {
        info!(
            old_config_name = ?current_config_name.as_ref(),
            new_config_name = %config_name,
            "New tag detected, starting a new Restate deployment."
        );
        status.knative = Some(KnativeDeploymentStatus {
            configuration_name: Some(config_name.clone()),
            route_name: Some(route_name.clone()),
            latest_revision: None,
            url: None,
        });
        status.deployment_id = None;
        status.replicas = 0;
        status.desired_replicas = Some(0);
        status.ready_replicas = Some(0);
        status.available_replicas = Some(0);
        status.unavailable_replicas = Some(0);
    }

    // Check for hash collision before applying Configuration if tag is auto-generated
    let pod_template_annotation = pod_template_annotation(rsd)?;
    if rsd
        .spec
        .knative
        .as_ref()
        .and_then(|k| k.tag.as_ref())
        .is_none()
    {
        // Check if Configuration already exists with this name
        if let Some(existing_config) = ctx
            .configuration_store
            .get(&ObjectRef::new(&config_name).within(namespace))
        {
            // Configuration exists - verify template matches
            let existing_pod_template = existing_config
                .metadata
                .annotations
                .as_ref()
                .and_then(|a| a.get(RESTATE_POD_TEMPLATE_ANNOTATION));

            if existing_pod_template.map(|s| s.as_str()) != Some(pod_template_annotation.as_str()) {
                // Template mismatch - hash collision!
                debug!(
                    configuration_name = %config_name,
                    namespace = %namespace,
                    "Detected hash collision: Configuration exists with different template"
                );
                return Err(Error::HashCollision);
            }
        }
    }

    // Apply Configuration for current tag
    let config = reconcile_configuration(ctx, rsd, &config_name, namespace, &tag).await?;
    trace!(configuration = %config.name_any(), "Configuration reconciled");

    // Apply Route for current tag
    let route = reconcile_route(ctx, rsd, &route_name, namespace, &config).await?;
    trace!(route = %route.name_any(), "Route reconciled");

    // Check for up-to-date status information
    if config.metadata.generation.unwrap_or(0)
        != config
            .status
            .as_ref()
            .and_then(|s| s.observed_generation)
            .unwrap_or(0)
    {
        return Err(Error::ConfigurationNotReady {
            message: format!(
                "Configuration {} has out-of-date status information",
                config.name_any()
            ),
            reason: "ObservedGenerationMismatch".into(),
            requeue_after: Some(Duration::from_millis(500)),
        });
    }

    // Get the latest created revision (to observe the rollout)
    let latest_revision = config
        .status
        .as_ref()
        .and_then(|s| s.latest_created_revision_name.as_ref())
        .ok_or_else(|| Error::ConfigurationNotReady {
            message: format!(
                "Configuration {} is waiting for initial deployment",
                config.name_any()
            ),
            reason: "RevisionNotCreated".into(),
            requeue_after: Some(Duration::from_secs(5)),
        })?
        .clone();
    trace!(revision = %latest_revision, "Latest revision created");

    // Update status with latest_revision from Configuration
    if let Some(knative_status) = status.knative.as_mut() {
        knative_status.latest_revision = Some(latest_revision.clone());
    }

    // A rollback re-routes a Configuration whose revisions were lowered when it was superseded
    if let Some(scale) = latest_scale(rsd, &config) {
        set_revision_scale(ctx, namespace, &latest_revision, &scale).await?;
    }

    // Fetch the full Revision object for replica counts
    let revision = ctx
        .revision_store
        .get(&ObjectRef::new(&latest_revision).within(namespace))
        .ok_or_else(|| Error::ConfigurationNotReady {
            message: format!("Revision {} is not yet found", latest_revision),
            reason: "RevisionNotFound".into(),
            requeue_after: Some(Duration::from_secs(1)),
        })?;

    // Update status with replica counts and other revision details
    // Note: Knative's Revision.status.desiredReplicas may be unset during initial rollout.
    // Use the initial-scale annotation as the default, or 1 if not set.
    let initial_scale = get_initial_scale(&config);
    let (desired, actual, ready_replicas, available_replicas, unavailable_replicas) =
        if let Some(rev_status) = &revision.status {
            let desired = rev_status.desired_replicas.unwrap_or(initial_scale);
            let actual = rev_status.actual_replicas.unwrap_or(0);
            (
                desired,
                actual,
                Some(actual),
                Some(actual),
                Some((desired - actual).max(0)),
            )
        } else {
            // Revision has no status yet - default to initial_scale since it will scale up
            (initial_scale, 0, Some(0), Some(0), Some(initial_scale))
        };

    status.replicas = actual;
    status.desired_replicas = Some(desired);
    status.ready_replicas = ready_replicas;
    status.available_replicas = available_replicas;
    status.unavailable_replicas = unavailable_replicas;

    // Wait for Revision to be ready before registration
    check_revision_ready(&revision)?;
    trace!(revision = %revision.name_any(), "Revision is ready");

    // Wait for Route to be ready before registration
    check_route_ready(&route, &latest_revision)?;
    trace!(route = %route.name_any(), "Route is ready");

    // Update status with URL from Route
    if let Some(knative_status) = status.knative.as_mut() {
        knative_status.url = route.status.as_ref().and_then(|s| s.url.clone());
    }

    // this path only runs for a live RestateDeployment; deletion goes to `cleanup`.
    // Read before registering, because what Restate currently routes to is what decides
    // whether this version needs registering, promoting, or leaving alone.
    let deployments = rsd.list_deployments(ctx, CleanupMode::Rollout).await?;
    let rsd_uid = rsd
        .uid()
        .ok_or_else(|| Error::InvalidRestateConfig("RestateDeployment must have UID".into()))?;

    // Registers, promotes, or leaves alone as Restate's routing requires, annotating the
    // Configuration with the resulting deployment id.
    let deployment_id = register_or_promote_deployment(
        ctx,
        rsd,
        namespace,
        &rsd_uid,
        &config,
        &route,
        &deployments,
    )
    .await?;
    trace!(deployment_id = %deployment_id, "Deployment registered/looked up");

    status.deployment_id = Some(deployment_id);

    // Cleanup old Configurations (mirrors ReplicaSet cleanup pattern)
    let outcome = cleanup_old_configurations(
        namespace,
        ctx,
        &rsd_uid,
        rsd,
        CleanupMode::Rollout,
        &deployments,
        Some(&tag),
    )
    .await?;

    Ok(outcome.next_removal)
}

/// Determine the tag for this deployment
/// If tag is explicitly specified, use it (DNS-safe)
/// Otherwise, generate from template hash
fn determine_tag(rsd: &RestateDeployment) -> Result<String> {
    if let Some(tag) = rsd.spec.knative.as_ref().and_then(|k| k.tag.as_ref()) {
        // User-specified tag (enables in-place updates)
        Ok(tag.clone())
    } else {
        // Default: template hash (enables versioned updates)
        // (tunnelMode: in-process is rejected in Knative mode, so no tunnel params here)
        let pod_template = serde_json::to_string(&rsd.spec.template)?;
        Ok(generate_pod_template_hash(rsd, &pod_template, None))
    }
}

/// Serialize pod template for collision detection
fn pod_template_annotation(rsd: &RestateDeployment) -> Result<String> {
    Ok(serde_json::to_string(&rsd.spec.template)?)
}

/// Reconcile Knative Configuration resource
async fn reconcile_configuration(
    ctx: &Context,
    rsd: &RestateDeployment,
    name: &str,
    namespace: &str,
    tag: &str,
) -> Result<Configuration> {
    // Calculate pod template annotation (only needed for auto-generated tags)
    let pod_template_annotation = match rsd.spec.knative.as_ref().and_then(|k| k.tag.as_ref()) {
        None => Some(pod_template_annotation(rsd)?),
        Some(_) => None,
    };

    // Build Configuration spec
    let config_spec = build_configuration_spec(
        rsd,
        name,
        namespace,
        tag,
        pod_template_annotation.as_deref(),
    )?;

    debug!(
        configuration_name = %name,
        namespace = %namespace,
        tag = %tag,
        "Applying Knative Configuration"
    );

    // Apply Configuration using server-side apply
    let config_api: Api<Configuration> = Api::namespaced(ctx.client.clone(), namespace);
    let params = PatchParams::apply("restate-operator").force();

    let config = config_api
        .patch(name, &params, &Patch::Apply(&config_spec))
        .await?;

    // Rolling back to a tag re-adopts its Configuration, deadline included; the apply
    // above cannot prune it and cleanup skips the active tag.
    unschedule_version_removal(&config_api, &config).await?;

    Ok(config)
}

/// Build Configuration resource specification
fn build_configuration_spec(
    rsd: &RestateDeployment,
    name: &str,
    namespace: &str,
    tag: &str,
    pod_template_annotation: Option<&str>,
) -> Result<serde_json::Value> {
    let knative_spec = rsd
        .spec
        .knative
        .as_ref()
        .ok_or_else(|| Error::InvalidRestateConfig("Missing knative spec".into()))?;

    // Deserialize the PodTemplateSpec.spec into ConfigurationTemplateSpec
    // This allows users to set any field in the Knative Revision template (e.g. timeoutSeconds, serviceAccountName)
    let configuration_template_spec: ConfigurationTemplateSpec =
        if let Some(spec) = &rsd.spec.template.spec {
            serde_json::from_value(spec.clone()).map_err(|e| {
                Error::InvalidRestateConfig(format!("Failed to parse pod template spec: {}", e))
            })?
        } else {
            ConfigurationTemplateSpec::default()
        };

    // Validate for Knative compatibility - requires explicit port definition
    validate_knative_containers(&configuration_template_spec.containers)?;

    // Create owner reference
    let owner_reference = rsd.controller_owner_ref(&()).unwrap();

    // === Configuration resource metadata ===
    // Propagate RestateDeployment annotations/labels to Configuration (like Knative Service does)
    // Using copy-except pattern like Knative: exclude last-applied-configuration and rollout-duration
    let mut config_annotations = owned_annotations(rsd);
    config_annotations.remove("kubectl.kubernetes.io/last-applied-configuration");
    config_annotations.remove("serving.knative.dev/rollout-duration"); // Route-only annotation
    // the drain deadline; a copy would land under a manager the clear can't give up
    config_annotations.remove(RESTATE_REMOVE_VERSION_AT_ANNOTATION);
    // Add operator-managed annotations
    config_annotations.insert(RESTATE_DEPLOYMENT_ANNOTATION.to_string(), rsd.name_any());
    config_annotations.insert(RESTATE_TAG_ANNOTATION.to_string(), tag.to_string());

    // Only add pod-template annotation for auto-generated tags (for collision detection)
    if let Some(v) = pod_template_annotation {
        config_annotations.insert(RESTATE_POD_TEMPLATE_ANNOTATION.to_string(), v.to_string());
    }

    let mut config_labels = propagated_labels(rsd.labels());
    config_labels.insert(
        "app.kubernetes.io/managed-by".to_string(),
        "restate-operator".to_string(),
    );

    let configuration_metadata = ObjectMeta {
        name: Some(name.to_string()),
        namespace: Some(namespace.to_string()),
        owner_references: Some(vec![owner_reference]),
        annotations: Some(config_annotations),
        labels: Some(config_labels),
        ..Default::default()
    };

    // === Revision template metadata (pod-level) ===
    // Clone user's template metadata (like ReplicaSet mode does)
    let user_template_metadata = rsd.spec.template.metadata.clone().unwrap_or_default();

    // Build template labels: start with user labels, add operator-managed labels
    let mut template_labels = user_template_metadata.labels.clone().unwrap_or_default();
    template_labels.insert(
        "app.kubernetes.io/managed-by".to_string(),
        "restate-operator".to_string(),
    );
    // Add allow label so that the RestateCluster NetworkPolicy allows traffic to these pods
    if let Some(cluster) = rsd.spec.restate.register.cluster.as_deref() {
        template_labels.insert(format!("allow.restate.dev/{cluster}"), "true".to_string());
    }

    // Build template annotations: start with user annotations
    let mut template_annotations = user_template_metadata
        .annotations
        .clone()
        .unwrap_or_default();

    // Apply operator defaults for autoscaling (user can override by setting these in template.metadata.annotations)
    // Use entry().or_insert() so user annotations take precedence
    // Only the routed version is built from this spec, so it gets the latest-version floor
    // when one is set; scale-to-zero is the default
    let min_scale = knative_spec
        .min_scale_latest
        .or(knative_spec.min_scale)
        .unwrap_or(0);
    template_annotations
        .entry(KNATIVE_MIN_SCALE_ANNOTATION.to_string())
        .or_insert(min_scale.to_string());

    if let Some(max) = knative_spec.max_scale {
        template_annotations
            .entry("autoscaling.knative.dev/max-scale".to_string())
            .or_insert(max.to_string());
    }

    if let Some(target) = knative_spec.target {
        template_annotations
            .entry("autoscaling.knative.dev/target".to_string())
            .or_insert(target.to_string());
    }

    // Operator-managed tracking annotation (must be set)
    template_annotations.insert(RESTATE_DEPLOYMENT_ANNOTATION.to_string(), rsd.name_any());

    let configuration_template_metadata = ConfigurationTemplateMetadata {
        annotations: Some(template_annotations),
        labels: Some(template_labels),
        ..Default::default()
    };

    // Construct the Configuration JSON, embedding the original user spec
    // This ensures any unknown fields in rsd.spec.template.spec are preserved
    let user_spec = rsd.spec.template.spec.clone().unwrap_or(json!({}));

    Ok(json!({
        "apiVersion": "serving.knative.dev/v1",
        "kind": "Configuration",
        "metadata": configuration_metadata,
        "spec": {
            "template": {
                "metadata": configuration_template_metadata,
                "spec": user_spec
            }
        }
    }))
}

/// Validate containers for Knative compatibility
/// Knative has strict requirements that differ from standard Kubernetes
fn validate_knative_containers(containers: &[ConfigurationTemplateSpecContainers]) -> Result<()> {
    let containers_with_ports: Vec<_> = containers
        .iter()
        .filter(|c| c.ports.as_ref().is_some_and(|p| !p.is_empty()))
        .collect();

    if containers_with_ports.len() > 1 {
        return Err(Error::InvalidRestateConfig(
            "Only one container is allowed to define ports when using Knative.".to_string(),
        ));
    }

    if let Some(container) = containers_with_ports.first() {
        // Check if at least one port has a protocol hint prefix
        let has_valid_port = container.ports.as_ref().unwrap().iter().any(|port| {
            port.name
                .as_deref()
                .is_some_and(|name| name.starts_with("h2c") || name.starts_with("http1"))
        });

        if !has_valid_port {
            return Err(Error::InvalidRestateConfig(format!(
                "Container '{}' defines ports but none have a valid Knative protocol hint prefix ('h2c...' or 'http1...'). \
                 Restate requires an explicit traffic port definition.",
                container.name.as_deref().unwrap_or("unknown")
            )));
        }
    } else {
        return Err(Error::InvalidRestateConfig(
            "No container defines ports. \
             Restate requires an explicit traffic port definition with a valid Knative protocol hint prefix ('h2c...' or 'http1...')."
                .to_string(),
        ));
    }

    Ok(())
}

/// Reconcile Knative Route resource
async fn reconcile_route(
    ctx: &Context,
    rsd: &RestateDeployment,
    name: &str,
    namespace: &str,
    config: &Configuration,
) -> Result<Route> {
    let config_name = config.name_any();

    debug!(
        route_name = %name,
        namespace = %namespace,
        configuration = %config_name,
        "Applying Knative Route"
    );

    // Build Route spec
    let route_obj = build_route_spec(rsd, name, namespace, &config_name, config)?;

    // Apply Route using server-side apply
    let route_api: Api<Route> = Api::namespaced(ctx.client.clone(), namespace);
    let params = PatchParams::apply("restate-operator").force();

    let route = route_api
        .patch(name, &params, &Patch::Apply(&route_obj))
        .await?;

    Ok(route)
}

/// Build Route resource specification
fn build_route_spec(
    rsd: &RestateDeployment,
    name: &str,
    namespace: &str,
    config_name: &str,
    config: &Configuration,
) -> Result<Route> {
    // Create owner reference
    // Set Configuration as owner to ensure cascading deletion
    // If Configuration is deleted, Route will be garbage collected
    let owner_reference = config.controller_owner_ref(&()).unwrap();

    // Propagate RestateDeployment annotations to Route (like Knative Service does)
    let mut route_annotations = owned_annotations(rsd);
    route_annotations.remove("kubectl.kubernetes.io/last-applied-configuration");
    // Add operator-managed annotations
    route_annotations.insert(RESTATE_DEPLOYMENT_ANNOTATION.to_string(), rsd.name_any());

    // Propagate RestateDeployment labels to Route
    let mut route_labels = propagated_labels(rsd.labels());
    route_labels.insert(
        "app.kubernetes.io/managed-by".to_string(),
        "restate-operator".to_string(),
    );
    route_labels.insert(
        "networking.knative.dev/visibility".to_string(),
        "cluster-local".to_string(),
    );

    let route_metadata = ObjectMeta {
        name: Some(name.to_string()),
        namespace: Some(namespace.to_string()),
        owner_references: Some(vec![owner_reference]),
        annotations: Some(route_annotations),
        labels: Some(route_labels),
        ..Default::default()
    };

    let traffic_target = RouteTraffic {
        configuration_name: Some(config_name.to_string()),
        latest_revision: Some(true),
        percent: Some(100),
        ..Default::default()
    };

    let route_spec = RouteSpec {
        traffic: Some(vec![traffic_target]),
    };

    Ok(Route {
        metadata: route_metadata,
        spec: route_spec,
        status: None,
    })
}

/// Check if Route is ready to serve traffic
fn check_route_ready(route: &Route, expected_revision: &str) -> Result<()> {
    // Check if Route has Ready=True condition
    if let Some(conditions) = route.status.as_ref().and_then(|s| s.conditions.as_ref())
        && let Some(ready_condition) = conditions.iter().find(|c| c.type_ == "Ready")
        && ready_condition.status != "True"
    {
        return Err(Error::RouteNotReady {
            message: format!(
                "Route {} is not ready: {}",
                route.name_any(),
                ready_condition.message
            ),
            reason: ready_condition.reason.clone(),
            requeue_after: Some(Duration::from_secs(5)),
        });
    }

    // Check if the expected revision is in the traffic block
    let traffic_rolled_out = route
        .status
        .as_ref()
        .and_then(|s| s.traffic.as_ref())
        .map(|traffic| {
            traffic.iter().any(|t| {
                t.revision_name.as_deref() == Some(expected_revision)
                // We could also check percent here, but existence is a strong enough signal for now
                // given we only configure 100% traffic to one revision
            })
        })
        .unwrap_or(false);

    if !traffic_rolled_out {
        return Err(Error::RouteNotReady {
            message: format!(
                "Route {} is not routing traffic to revision {}",
                route.name_any(),
                expected_revision
            ),
            reason: "TrafficNotRolledOut".into(),
            requeue_after: Some(Duration::from_secs(2)),
        });
    }

    Ok(())
}

/// Check if Revision is ready to serve traffic
fn check_revision_ready(revision: &Revision) -> Result<()> {
    // Check if Revision has Ready=True condition
    if let Some(conditions) = revision.status.as_ref().and_then(|s| s.conditions.as_ref())
        && let Some(ready_condition) = conditions.iter().find(|c| c.type_ == "Ready")
    {
        if ready_condition.status == "True" {
            return Ok(());
        }

        return Err(Error::ConfigurationNotReady {
            message: format!(
                "Revision {} is not ready: {}",
                revision.name_any(),
                ready_condition.message
            ),
            reason: ready_condition.reason.clone(),
            requeue_after: Some(Duration::from_secs(5)),
        });
    }

    // No conditions found - Revision not reconciled yet
    Err(Error::ConfigurationNotReady {
        message: format!(
            "Revision {} has out-of-date status information",
            revision.name_any()
        ),
        reason: "NoConditions".into(),
        requeue_after: Some(Duration::from_secs(5)),
    })
}

/// Register this version's endpoint with Restate, promoting it if a rollback needs it.
///
/// Knative names its Configuration and Route after the same content hash the ReplicaSet path
/// uses, so `v1 -> v2 -> v1` re-adopts v1's Configuration, its Route URL and its deployment
/// id here too — and the same rollback has to move Restate's routing. This used to return on
/// the recorded annotation alone, which meant it could never promote.
#[allow(clippy::too_many_arguments)]
async fn register_or_promote_deployment(
    ctx: &Context,
    rsd: &RestateDeployment,
    namespace: &str,
    rsd_uid: &str,
    config: &Configuration,
    route: &Route,
    deployments: &DeploymentUsageMap,
) -> Result<String> {
    let recorded_id = config.annotations().get(RESTATE_DEPLOYMENT_ID_ANNOTATION);

    let action =
        registration::plan_registration(recorded_id.map(String::as_str), deployments, || {
            registration::owned_deployment_ids(&ctx.configuration_store, namespace, rsd_uid)
        });

    match &action {
        // Restate already sends new invocations here; nothing to say to it.
        registration::RegistrationAction::AlreadyLatest { deployment_id } => {
            trace!(
                deployment_id = %deployment_id,
                "Configuration's deployment is already latest"
            );
            annotate_configuration(ctx, namespace, config, deployment_id).await?;
            return Ok(deployment_id.clone());
        }
        registration::RegistrationAction::Conflict => {
            return Err(Error::DeploymentNotLatest {
                message: format!(
                    "Deployment {} is registered but superseded, and no Configuration of this \
                     RestateDeployment is serving its services. Something outside this \
                     RestateDeployment has registered them; check `GET /services` against the \
                     Restate admin API. The operator will not force a promotion here.",
                    recorded_id.map(String::as_str).unwrap_or("<unknown>"),
                ),
                reason: "ForeignDeployment".into(),
                requeue_after: None,
            });
        }
        _ => {}
    }

    // Build endpoint URL from Route default URL
    let url_str = route
        .status
        .as_ref()
        .and_then(|s| s.url.as_ref())
        .ok_or_else(|| Error::RouteNotReady {
            message: format!("Route {} is waiting for URL assignment", route.name_any()),
            reason: "RouteURLNotReady".into(),
            requeue_after: Some(Duration::from_secs(5)),
        })?;

    let url = Url::parse(url_str)?;
    let url = rsd
        .spec
        .restate
        .register
        .maybe_tunnel_url(&ctx.rce_store, url)?;

    let registered = registration::register_deployment(
        ctx,
        rsd,
        &url,
        rsd.spec.restate.use_http11.as_ref().cloned(),
        action.overwrite(),
    )
    .await?;

    // Recorded before the routing is confirmed, for the reason given in the ReplicaSet path:
    // the id is what Restate holds for this endpoint either way, and it is what lets the next
    // reconcile plan a promotion rather than repeating this same plain registration.
    annotate_configuration(ctx, namespace, config, &registered.id).await?;

    registration::confirm_latest(ctx, &rsd.spec.restate.register, &registered).await?;

    if let registration::RegistrationAction::Promote { superseded_by } = &action {
        ctx.recorder
            .publish(
                &Event {
                    type_: EventType::Normal,
                    reason: "Promoted".into(),
                    note: Some(format!(
                        "Promoted deployment {} back to latest for Configuration {}, superseding {superseded_by}",
                        registered.id,
                        config.name_any(),
                    )),
                    action: "Reconcile".into(),
                    secondary: None,
                },
                &rsd.object_ref(&()),
            )
            .await?;
    }

    Ok(registered.id)
}

/// Annotate Configuration with deployment metadata
async fn annotate_configuration(
    ctx: &Context,
    namespace: &str,
    config: &Configuration,
    deployment_id: &str,
) -> Result<()> {
    // Check if the configuration already has the correct annotations
    if let Some(annotations) = &config.metadata.annotations {
        let current_id = annotations.get(RESTATE_DEPLOYMENT_ID_ANNOTATION);

        if current_id == Some(&deployment_id.to_string()) {
            trace!("Configuration already annotated with deployment ID, skipping patch");
            return Ok(());
        }
    }

    let config_name = config.name_any();

    let config_api: Api<Configuration> = Api::namespaced(ctx.client.clone(), namespace);
    let params = PatchParams::apply("restate-operator/deployment-registration").force();

    // Use patch_metadata to update only the metadata (annotations)
    // without affecting the spec or other fields.
    config_api
        .patch_metadata(
            &config_name,
            &params,
            &Patch::Apply(
                ObjectMeta {
                    annotations: Some(
                        [
                            (
                                RESTATE_DEPLOYMENT_ID_ANNOTATION.to_string(),
                                deployment_id.to_string(),
                            ),
                            (
                                RESTATE_REGISTERED_AT_ANNOTATION.to_string(),
                                chrono::Utc::now().to_rfc3339(),
                            ),
                        ]
                        .into(),
                    ),
                    ..Default::default()
                }
                .into_request_partial::<Configuration>(),
            ),
        )
        .await?;

    debug!(
        "Configuration {} annotated with deployment ID {}",
        config_name, deployment_id
    );
    Ok(())
}

/// Delete Configurations that are no longer needed
/// Mirrors the pattern from cleanup_old_replicasets() in replicaset.rs:156-399
#[allow(clippy::too_many_arguments)]
pub async fn cleanup_old_configurations(
    namespace: &str,
    ctx: &Context,
    rsd_uid: &str,
    rsd: &RestateDeployment,
    mode: CleanupMode,
    deployments: &DeploymentUsageMap,
    active_tag: Option<&str>,
) -> Result<CleanupOutcome> {
    // Use reflector cache instead of API list() call
    let configurations_cell = std::cell::Cell::new(Vec::new());

    // Filter to Configurations owned by this RestateDeployment with tags != active_tag
    let _ = ctx.configuration_store.find(|config| {
        // Filter by namespace
        let config_namespace = match config.metadata.namespace.as_deref() {
            Some("") | None => "default",
            Some(ns) => ns,
        };
        if config_namespace != namespace {
            return false;
        }

        // Skip if no tag annotation
        let Some(tag) = get_configuration_tag(config) else {
            return false;
        };

        // Skip current version if active_tag is provided and matches
        if let Some(active) = active_tag
            && tag == active
        {
            return false;
        }

        // Skip if already being deleted
        if config.metadata.deletion_timestamp.is_some() {
            return false;
        }

        // Must be owned by this RestateDeployment
        if !config.owner_references().iter().any(|reference| {
            reference.uid == rsd_uid && reference.kind == RestateDeployment::kind(&())
        }) {
            return false;
        }

        // for some reason find only takes a Fn, not FnMut.
        let mut configurations = configurations_cell.take();
        configurations.push(config.clone());
        configurations_cell.set(configurations);
        false
    });

    let mut configurations = configurations_cell.into_inner();

    // Sort configurations by creation time (newest first)
    configurations.sort_by(|a, b| {
        b.metadata
            .creation_timestamp
            .cmp(&a.metadata.creation_timestamp)
    });

    // keep track of the configurations that are still in-use by restate (active services or invocations)
    let mut blocking = Vec::new();
    // versions a force deletion tore down with invocations still running
    let mut abandoned = Vec::new();
    // Keep track of how many zero-scaled configurations there are (for revision history limit)
    let mut historic_count = 0;
    let mut next_removal = None;

    let now = chrono::Utc::now();

    let superseded_scale = superseded_scale(rsd);

    for config in configurations {
        let config_name = config.name_any();

        // The Configuration keeps the latest-version floor in its template; lowering its
        // revisions instead leaves the template, and so the Revision, unchanged
        if let Some(scale) = &superseded_scale {
            lower_superseded_revisions(ctx, namespace, &config_name, scale).await?;
        }

        let config_deployment_id = config
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(RESTATE_DEPLOYMENT_ID_ANNOTATION));

        // Skip active deployments
        let deployment = config_deployment_id
            .and_then(|config_deployment_id| deployments.get(config_deployment_id).copied());
        let deployment_exists = deployment.is_some();

        if let Some(usage) = deployment.filter(|usage| usage.is_active(mode)) {
            blocking.push(BlockingVersion {
                deployment_id: config_deployment_id.cloned(),
                name: config_name.clone(),
                usage,
            });

            // it was scheduled for removal but looks active again, so reset the timer
            let config_api: Api<Configuration> = Api::namespaced(ctx.client.clone(), namespace);
            unschedule_version_removal(&config_api, &config).await?;

            continue;
        }

        let current_remove_at = config
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(RESTATE_REMOVE_VERSION_AT_ANNOTATION))
            .and_then(|remove_at| {
                chrono::DateTime::parse_from_rfc3339(remove_at)
                    .map(|t| t.to_utc())
                    .ok()
            });

        // a force deletion doesn't wait out the drain delay, so every version it gets
        // this far with is due for removal now
        let current_remove_at_in_past =
            current_remove_at.is_some_and(|c| c < now) || mode.skips_drain_delay();

        match (
            current_remove_at,
            current_remove_at_in_past,
            deployment_exists,
        ) {
            (_, true, _) | (_, _, false) => {
                // we are past the remove-at time, or the endpoint was removed by other means; can now delete it (subject to the history limit)
                if retain_for_rollback(mode, historic_count, rsd.spec.revision_history_limit) {
                    historic_count += 1;
                    trace!(
                        "Keeping old Configuration {} in namespace {namespace} (within revision history limit: {}/{})",
                        config_name, historic_count, rsd.spec.revision_history_limit
                    );
                    continue;
                }

                if let Some(usage) = deployment.filter(|usage| usage.in_flight_invocations() > 0) {
                    abandoned.push(BlockingVersion {
                        deployment_id: config_deployment_id.cloned(),
                        name: config_name.clone(),
                        usage,
                    });
                }

                if deployment_exists {
                    let config_deployment_id = config_deployment_id.unwrap();

                    debug!(
                        "Force-deleting Restate deployment {config_deployment_id} as its associated with old Configuration {config_name} in namespace {namespace}"
                    );
                    let resp = ctx
                        .request(
                            reqwest::Method::DELETE,
                            &rsd.spec.restate.register,
                            &format!("/deployments/{config_deployment_id}?force=true"),
                        )?
                        .send()
                        .await
                        .map_err(Error::AdminCallFailed)?;

                    // for idempotency we have to allow 404
                    if resp.status() != reqwest::StatusCode::NOT_FOUND {
                        crate::controllers::restatedeployment::controller::check_admin_response(
                            resp,
                        )
                        .await?;
                    }
                }

                debug!("Deleting old Configuration {config_name} in namespace {namespace}");
                delete_configuration(ctx, namespace, &config_name).await?;

                continue;
            }
            (Some(remove_at), false, true) => {
                // endpoint exists and remove at time is in the future, ensure we keep track of the soonest such time
                next_removal = match next_removal {
                    None => Some(remove_at),
                    Some(next_removal) if next_removal > remove_at => Some(remove_at),
                    els => els,
                };

                continue;
            }
            (None, _, true) => {
                // endpoint exists and there's no valid remove_version_at annotation, create one
                let config_api: Api<Configuration> = Api::namespaced(ctx.client.clone(), namespace);
                let remove_at = schedule_version_removal(
                    &config_api,
                    namespace,
                    &config_name,
                    rsd.spec.restate.drain_delay_seconds(),
                )
                .await?;

                // ensure we keep track of the soonest remove_at
                next_removal = match next_removal {
                    None => Some(remove_at),
                    Some(next_removal) if next_removal > remove_at => Some(remove_at),
                    els => els,
                };

                continue;
            }
        }
    }

    // If there are active old deployments still draining but no removal is yet scheduled,
    // requeue on a short poll interval to detect drain completion promptly.
    if !blocking.is_empty() && next_removal.is_none() {
        let poll_seconds = 10;
        next_removal = Some(
            chrono::Utc::now()
                .checked_add_signed(chrono::TimeDelta::seconds(poll_seconds))
                .expect("next_removal in bounds"),
        );
    }

    Ok(CleanupOutcome {
        blocking,
        next_removal,
        abandoned,
    })
}

/// Get tag from Configuration annotation
fn get_configuration_tag(config: &Configuration) -> Option<String> {
    config
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(RESTATE_TAG_ANNOTATION))
        .cloned()
}

/// Scale annotations the operator sets on a Revision; `None` leaves that annotation alone
#[derive(Debug, PartialEq)]
struct RevisionScale {
    min: Option<String>,
    max: Option<String>,
}

/// The scale a superseded version's revisions get, if `minScaleLatest` or `maxScaleSuperseded` is set
fn superseded_scale(rsd: &RestateDeployment) -> Option<RevisionScale> {
    let knative = rsd.spec.knative.as_ref()?;
    if knative.min_scale_latest.is_none() && knative.max_scale_superseded.is_none() {
        return None;
    }
    Some(RevisionScale {
        min: knative
            .min_scale_latest
            .map(|_| knative.min_scale.unwrap_or(0).to_string()),
        max: knative.max_scale_superseded.map(|max| max.to_string()),
    })
}

/// The scale that restores a re-routed (rolled back) Configuration's revisions to its template.
/// A template without `max-scale` is unbounded, which Knative spells `max-scale: 0`.
fn latest_scale(rsd: &RestateDeployment, config: &Configuration) -> Option<RevisionScale> {
    let superseded = superseded_scale(rsd)?;
    Some(RevisionScale {
        min: superseded
            .min
            .and(template_annotation(config, KNATIVE_MIN_SCALE_ANNOTATION)),
        max: superseded.max.map(|_| {
            template_annotation(config, KNATIVE_MAX_SCALE_ANNOTATION).unwrap_or("0".to_string())
        }),
    })
}

/// An annotation in a Configuration's revision template
fn template_annotation(config: &Configuration, key: &str) -> Option<String> {
    config
        .spec
        .template
        .as_ref()
        .and_then(|t| t.metadata.as_ref())
        .and_then(|m| m.annotations.as_ref())
        .and_then(|a| a.get(key))
        .cloned()
}

/// Set the scale annotations on every Revision of a superseded Configuration. Knative copies a
/// Revision's autoscaling annotations to its PodAutoscaler on every reconcile, and never
/// rewrites them on an existing Revision, so the lowered values hold.
async fn lower_superseded_revisions(
    ctx: &Context,
    namespace: &str,
    config_name: &str,
    scale: &RevisionScale,
) -> Result<()> {
    let revisions = ctx.revision_store.state();
    let revisions = revisions.iter().filter(|revision| {
        revision.namespace().as_deref().unwrap_or("default") == namespace
            && revision
                .labels()
                .get(KNATIVE_CONFIGURATION_LABEL)
                .map(String::as_str)
                == Some(config_name)
    });

    for revision in revisions {
        set_revision_scale(ctx, namespace, &revision.name_any(), scale).await?;
    }

    Ok(())
}

/// Set a Revision's scale annotations, skipping the patch when they already match
async fn set_revision_scale(
    ctx: &Context,
    namespace: &str,
    revision_name: &str,
    scale: &RevisionScale,
) -> Result<()> {
    let desired: BTreeMap<String, String> = [
        (KNATIVE_MIN_SCALE_ANNOTATION, &scale.min),
        (KNATIVE_MAX_SCALE_ANNOTATION, &scale.max),
    ]
    .into_iter()
    .filter_map(|(key, value)| value.as_ref().map(|v| (key.to_string(), v.clone())))
    .collect();
    if desired.is_empty() {
        return Ok(());
    }

    let up_to_date = ctx
        .revision_store
        .get(&ObjectRef::new(revision_name).within(namespace))
        .is_some_and(|revision| {
            let current = revision.annotations();
            desired
                .iter()
                .all(|(key, value)| current.get(key) == Some(value))
        });
    if up_to_date {
        return Ok(());
    }

    debug!("Setting {desired:?} on Revision {revision_name} in namespace {namespace}");

    let revision_api: Api<Revision> = Api::namespaced(ctx.client.clone(), namespace);
    revision_api
        .patch_metadata(
            revision_name,
            &PatchParams::apply("restate-operator/min-scale-latest").force(),
            &Patch::Apply(
                ObjectMeta {
                    annotations: Some(desired),
                    ..Default::default()
                }
                .into_request_partial::<Revision>(),
            ),
        )
        .await?;

    Ok(())
}

/// Get initial-scale from Configuration template annotations
/// Returns the value of `autoscaling.knative.dev/initial-scale` annotation, or 1 if not set
fn get_initial_scale(config: &Configuration) -> i32 {
    config
        .spec
        .template
        .as_ref()
        .and_then(|t| t.metadata.as_ref())
        .and_then(|m| m.annotations.as_ref())
        .and_then(|a| a.get(KNATIVE_INITIAL_SCALE_ANNOTATION))
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(1)
}

/// Delete Configuration using Foreground cascading deletion
/// This ensures the dependent Route is fully cleaned up before the Configuration is removed
async fn delete_configuration(ctx: &Context, namespace: &str, config_name: &str) -> Result<()> {
    let config_api: Api<Configuration> = Api::namespaced(ctx.client.clone(), namespace);

    // Use Foreground cascading deletion to ensure Route is cleaned up first
    let dp = DeleteParams {
        propagation_policy: Some(PropagationPolicy::Foreground),
        ..Default::default()
    };

    config_api.delete(config_name, &dp).await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn knative_rsd(knative: serde_json::Value) -> RestateDeployment {
        serde_json::from_value(json!({
            "apiVersion": "restate.dev/v1beta1",
            "kind": "RestateDeployment",
            "metadata": { "name": "greeter", "namespace": "apps", "uid": "uid-1" },
            "spec": {
                "replicas": 1,
                "revisionHistoryLimit": 10,
                "deploymentMode": "knative",
                "knative": knative,
                "template": {
                    "spec": {
                        "containers": [{
                            "name": "app",
                            "image": "greeter:latest",
                            "ports": [{ "name": "h2c", "containerPort": 9080 }],
                        }],
                    },
                },
                "restate": { "register": { "url": "http://restate:9070/" } },
            },
        }))
        .expect("test RestateDeployment deserializes")
    }

    fn built_min_scale(rsd: &RestateDeployment) -> serde_json::Value {
        let spec = build_configuration_spec(rsd, "greeter-v1", "apps", "v1", None)
            .expect("Configuration spec builds");
        spec["spec"]["template"]["metadata"]["annotations"][KNATIVE_MIN_SCALE_ANNOTATION].clone()
    }

    fn scale(min: Option<&str>, max: Option<&str>) -> Option<RevisionScale> {
        Some(RevisionScale {
            min: min.map(str::to_string),
            max: max.map(str::to_string),
        })
    }

    fn built_configuration(rsd: &RestateDeployment) -> Configuration {
        let spec = build_configuration_spec(rsd, "greeter-v1", "apps", "v1", None)
            .expect("Configuration spec builds");
        serde_json::from_value(json!({
            "apiVersion": "serving.knative.dev/v1",
            "kind": "Configuration",
            "metadata": { "name": "greeter-v1", "namespace": "apps" },
            "spec": spec["spec"],
        }))
        .expect("Configuration deserializes")
    }

    #[test]
    fn the_latest_version_gets_the_latest_floor() {
        let rsd = knative_rsd(json!({ "tag": "v1", "minScale": 0, "minScaleLatest": 2 }));
        assert_eq!(built_min_scale(&rsd), json!("2"));
        assert_eq!(superseded_scale(&rsd), scale(Some("0"), None));
    }

    #[test]
    fn superseded_versions_fall_back_to_min_scale() {
        let rsd = knative_rsd(json!({ "tag": "v1", "minScale": 1, "minScaleLatest": 3 }));
        assert_eq!(built_min_scale(&rsd), json!("3"));
        assert_eq!(superseded_scale(&rsd), scale(Some("1"), None));
    }

    #[test]
    fn superseded_versions_get_the_superseded_ceiling() {
        let rsd = knative_rsd(json!({
            "tag": "v1", "minScale": 0, "minScaleLatest": 2, "maxScale": 2, "maxScaleSuperseded": 1,
        }));
        assert_eq!(superseded_scale(&rsd), scale(Some("0"), Some("1")));

        let rsd = knative_rsd(json!({ "tag": "v1", "maxScale": 4, "maxScaleSuperseded": 1 }));
        assert_eq!(superseded_scale(&rsd), scale(None, Some("1")));
    }

    #[test]
    fn a_rollback_restores_the_template_scale() {
        let rsd = knative_rsd(json!({
            "tag": "v1", "minScale": 0, "minScaleLatest": 2, "maxScale": 2, "maxScaleSuperseded": 1,
        }));
        let config = built_configuration(&rsd);
        assert_eq!(latest_scale(&rsd, &config), scale(Some("2"), Some("2")));

        let rsd = knative_rsd(json!({ "tag": "v1", "maxScaleSuperseded": 1 }));
        let config = built_configuration(&rsd);
        assert_eq!(latest_scale(&rsd, &config), scale(None, Some("0")));

        let rsd = knative_rsd(json!({ "tag": "v1", "minScaleLatest": 2 }));
        let config = built_configuration(&rsd);
        assert_eq!(latest_scale(&rsd, &config), scale(Some("2"), None));
    }

    #[test]
    fn without_a_latest_floor_nothing_changes() {
        let rsd = knative_rsd(json!({ "tag": "v1", "minScale": 1 }));
        assert_eq!(built_min_scale(&rsd), json!("1"));
        assert_eq!(superseded_scale(&rsd), None);

        let rsd = knative_rsd(json!({ "tag": "v1" }));
        assert_eq!(built_min_scale(&rsd), json!("0"));
        assert_eq!(superseded_scale(&rsd), None);
    }
}
