use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use chrono::Utc;
use futures::StreamExt;
use k8s_openapi::api::apps::v1::{StatefulSet, StatefulSetStatus};
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::{
    ConfigMap, Namespace, PersistentVolumeClaim, Service, ServiceAccount, ServiceSpec,
};
use k8s_openapi::api::networking::v1::NetworkPolicy;
use k8s_openapi::api::policy::v1::PodDisruptionBudget;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{APIGroup, ObjectMeta};

use kube::core::PartialObjectMeta;
use kube::core::object::HasStatus;
use kube::runtime::events::Recorder;
use kube::runtime::reflector::{ObjectRef, Store};
use kube::runtime::{Predicate, WatchStreamExt, metadata_watcher, predicates, reflector, watcher};
use kube::{
    Resource,
    api::{Api, Patch, PatchParams, ResourceExt},
    client::Client,
    runtime::{
        controller::{Action, Controller},
        events::{Event, EventType},
        finalizer::{Event as Finalizer, finalizer},
        watcher::Config,
    },
};
use serde::Serialize;
use serde_json::json;
use tokio::{sync::RwLock, time::Duration};
use tracing::*;

use crate::controllers::{
    CrdWait, Diagnostics, RECONCILING_CONDITION, ReadinessGate, State, cluster_scoped_owners,
    log_suspended, owned_annotations, reconciliation_suspended, state_after_reconcile,
    suspended_message, wait_for_api_groups, wait_for_crd,
};
use crate::resources::ReconciliationState;
use crate::resources::azureidentities::{
    FederatedIdentityCredential, RoleAssignment, UserAssignedIdentity,
};
use crate::resources::iampolicymembers::IAMPolicyMember;
use crate::resources::podidentityassociations::PodIdentityAssociation;
use crate::resources::restateclusters::{
    RESTATE_CLUSTER_FINALIZER, RestateCluster, RestateClusterCondition, RestateClusterStatus,
};
use crate::resources::secretproviderclasses::SecretProviderClass;
use crate::resources::securitygrouppolicies::SecurityGroupPolicy;
use crate::{Error, Metrics, Result, telemetry};

use super::reconcilers::azure::{
    AzureWorkloadIdentityConfig, CANARY_JOB_NAME as AZURE_CANARY_JOB_NAME,
};
use super::reconcilers::compute::reconcile_compute;
use super::reconcilers::network_policies::reconcile_network_policies;
use super::reconcilers::object_meta;
use super::reconcilers::signing_key::reconcile_signing_key;

// Context for our reconciler
#[derive(Clone)]
pub(super) struct Context {
    /// Kubernetes client
    pub client: Client,
    /// Kubernetes event recorder
    pub recorder: Recorder,
    // Store for pvc metadata
    pub pvc_meta_store: Store<PartialObjectMeta<PersistentVolumeClaim>>,
    // Store for statefulsets
    pub ss_store: Store<StatefulSet>,
    // If set, watch PodIdentityAssociation resources, and if requested create them against this cluster
    pub aws_pod_identity_association_cluster: Option<String>,
    // Our namespace, needed to support the case where restate clusters need to be reached by the operator
    pub operator_namespace: String,
    // The name of a label that can select the operator, needed to support the case where restate clusters need to be reached by the operator
    pub operator_label_name: Option<String>,
    // The value of the label named operator_label_name that will select the operator, needed to support the case where restate clusters need to be reached by the operator
    pub operator_label_value: Option<String>,
    // Whether the EKS SecurityGroupPolicy CRD is installed
    pub security_group_policy_installed: bool,
    // Whether the SecretProviderClass CRD is installed
    pub secret_provider_class_installed: bool,
    // Whether GCP Workload Identity management is enabled
    pub gcp_workload_identity: bool,
    // Azure Workload Identity configuration, if the operator manages it
    pub azure_workload_identity: Option<AzureWorkloadIdentityConfig>,
    /// The cluster DNS suffix (e.g. "cluster.local")
    pub cluster_dns: String,
    /// The container image to use for canary jobs
    pub canary_image: String,
    /// Diagnostics read by the web server
    pub diagnostics: Arc<RwLock<Diagnostics>>,
    /// Prometheus metrics
    pub metrics: Metrics,
}

impl Context {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        client: Client,
        metrics: Metrics,
        state: State,
        pvc_meta_store: Store<PartialObjectMeta<PersistentVolumeClaim>>,
        ss_store: Store<StatefulSet>,
        security_group_policy_installed: bool,
        secret_provider_class_installed: bool,
    ) -> Arc<Context> {
        Arc::new(Context {
            client: client.clone(),
            recorder: Recorder::new(client, "restate-operator".into()),
            pvc_meta_store,
            ss_store,
            aws_pod_identity_association_cluster: state
                .aws_pod_identity_association_cluster
                .clone(),
            operator_namespace: state.operator_namespace.clone(),
            operator_label_name: state.operator_label_name.clone(),
            operator_label_value: state.operator_label_value.clone(),
            security_group_policy_installed,
            secret_provider_class_installed,
            gcp_workload_identity: state.gcp_workload_identity,
            azure_workload_identity: state.azure_workload_identity.clone(),
            cluster_dns: state.cluster_dns.clone(),
            canary_image: state.canary_image.clone(),
            diagnostics: state.diagnostics.clone(),
            metrics,
        })
    }
}

#[instrument(skip(ctx, rc), fields(trace_id))]
async fn reconcile(rc: Arc<RestateCluster>, ctx: Arc<Context>) -> Result<Action> {
    if let Some(trace_id) = telemetry::get_trace_id() {
        Span::current().record("trace_id", field::display(&trace_id));
    }
    let _timer = ctx.metrics.count_and_measure::<RestateCluster>();
    ctx.diagnostics.write().await.last_event = Utc::now();
    let rcs: Api<RestateCluster> = Api::all(ctx.client.clone());

    // Check this before the finalizer helper, which adds our finalizer to resources that
    // don't have one yet. That's a write, and we've been asked not to write to this one.
    if reconciliation_suspended(rc.as_ref()) {
        return rc.reconcile_suspended(&rcs).await;
    }

    info!("Reconciling RestateCluster \"{}\"", rc.name_any());
    match finalizer(&rcs, RESTATE_CLUSTER_FINALIZER, rc.clone(), |event| async {
        match event {
            Finalizer::Apply(rc) => rc.reconcile_status(ctx.clone()).await,
            Finalizer::Cleanup(rc) => rc.cleanup(ctx.clone()).await,
        }
    })
    .await
    {
        Ok(action) => Ok(action),
        Err(err) => {
            warn!("reconcile failed: {:?}", err);

            ctx.recorder
                .publish(
                    &Event {
                        type_: EventType::Warning,
                        reason: "FailedReconcile".into(),
                        note: Some(err.to_string()),
                        action: "Reconcile".into(),
                        secondary: None,
                    },
                    &rc.object_ref(&()),
                )
                .await?;

            let err = Error::FinalizerError(Box::new(err));
            ctx.metrics.reconcile_failure(rc.as_ref(), &err);
            Err(err)
        }
    }
}

fn error_policy<K, C>(_rc: Arc<K>, _error: &Error, _ctx: C) -> Action {
    Action::requeue(Duration::from_secs(30))
}

impl RestateCluster {
    // Reconcile (for non-finalizer related changes)
    async fn reconcile(&self, ctx: Arc<Context>, name: &str) -> Result<()> {
        let client = ctx.client.clone();
        let nss: Api<Namespace> = Api::all(client.clone());

        let oref = self.controller_owner_ref(&()).unwrap();

        let base_metadata = ObjectMeta {
            name: Some(name.into()),
            labels: Some(self.labels().clone()),
            annotations: Some(owned_annotations(self)),
            owner_references: Some(vec![oref.clone()]),
            ..Default::default()
        };

        // Check if namespace exists
        if let Some(existing_ns) = nss.get_metadata_opt(name).await? {
            // Check if we own the namespace
            let we_own_namespace = existing_ns
                .metadata
                .owner_references
                .map(|orefs| orefs.contains(&oref))
                .unwrap_or(false);

            if we_own_namespace {
                // We own it, apply our full metadata including ownership
                apply_namespace(
                    &nss,
                    Namespace {
                        metadata: object_meta(&base_metadata, name),
                        ..Default::default()
                    },
                )
                .await?;
            } else {
                // We don't own it, just use it without mutation
            }
        } else {
            // Namespace doesn't exist, create it with full ownership
            apply_namespace(
                &nss,
                Namespace {
                    metadata: object_meta(&base_metadata, name),
                    ..Default::default()
                },
            )
            .await?;
        }

        reconcile_network_policies(
            &ctx,
            name,
            &base_metadata,
            self.spec.security.as_ref(),
            self.spec.cluster.as_ref(),
        )
        .await?;

        let signing_key = reconcile_signing_key(
            &ctx,
            name,
            &base_metadata,
            self.spec
                .security
                .as_ref()
                .and_then(|s| s.request_signing_private_key.as_ref()),
        )
        .await?;

        reconcile_compute(
            &ctx,
            name,
            &base_metadata,
            self.annotations(),
            &self.spec,
            self.status.as_ref(),
            signing_key,
        )
        .await?;

        Ok(())
    }

    /// Note the suspension in the status, and leave everything else alone.
    ///
    /// The status is ours to write, so this doesn't disturb anything that was changed by hand.
    /// The rest of it stays as the last real reconcile left it, `observedGeneration` included:
    /// if the spec has moved on since, that's how you can tell.
    async fn reconcile_suspended(&self, rcs: &Api<RestateCluster>) -> Result<Action> {
        let name = self.name_any();
        let message = suspended_message();
        let reason = ReconciliationState::Disabled.as_str();
        let previous = self.status.as_ref().and_then(|s| s.reconciliation);

        log_suspended("RestateCluster", &name, previous);

        let existing = self
            .status
            .as_ref()
            .and_then(|s| s.conditions.as_ref())
            .and_then(|c| c.iter().find(|cond| cond.r#type == RECONCILING_CONDITION));
        let now = k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(Utc::now());

        let suspended = RestateClusterCondition {
            // Only the start of the suspension is a transition.
            last_transition_time: Some(
                match existing {
                    Some(cond) if cond.status == "False" => cond.last_transition_time.clone(),
                    _ => None,
                }
                .unwrap_or(now),
            ),
            message: Some(message),
            reason: Some(reason.into()),
            status: "False".into(),
            r#type: RECONCILING_CONDITION.into(),
        };

        // Leave the other conditions alone. A stale `Ready` is still worth having, and it
        // says when it was last true.
        let mut conditions: Vec<_> = self
            .status
            .as_ref()
            .and_then(|s| s.conditions.clone())
            .unwrap_or_default()
            .into_iter()
            .filter(|cond| cond.r#type != RECONCILING_CONDITION)
            .collect();
        conditions.push(suspended);

        let new_status = Patch::Apply(json!({
            "apiVersion": "restate.dev/v1",
            "kind": "RestateCluster",
            "status": RestateClusterStatus {
                conditions: Some(conditions),
                reconciliation: Some(ReconciliationState::Disabled),
                provisioned: self.status.as_ref().and_then(|s| s.provisioned),
            }
        }));
        let ps = PatchParams::apply("restate-operator").force();
        rcs.patch_status(&name, &ps, &new_status).await?;

        Ok(Action::await_change())
    }

    async fn reconcile_status(&self, ctx: Arc<Context>) -> Result<Action> {
        let rcs: Api<RestateCluster> = Api::all(ctx.client.clone());

        let name = self.name_any();

        // Track whether we should set provisioned = true in status
        let mut set_provisioned = false;

        let (result, message, reason, status) = match self.reconcile(ctx, &name).await {
            Ok(()) => {
                // If no events were received, check back every 5 minutes
                let action = Action::requeue(Duration::from_secs(5 * 60));

                (
                    Ok(action),
                    "Restate Cluster reconciled successfully".into(),
                    "Reconciled".into(),
                    "True".into(),
                )
            }
            Err(Error::Provisioned) => {
                // Cluster was successfully provisioned, mark it in status and requeue immediately
                set_provisioned = true;
                info!("Cluster provisioned successfully, updating status");

                (
                    // Requeue immediately to continue reconciliation
                    Ok(Action::requeue(Duration::ZERO)),
                    "Cluster provisioned, continuing reconciliation".into(),
                    "Provisioned".into(),
                    "False".into(),
                )
            }
            Err(Error::NotReady {
                message,
                reason,
                requeue_after,
            }) => {
                // default 1 minute in the NotReady case
                let requeue_after = requeue_after.unwrap_or(Duration::from_secs(60));

                info!("RestateCluster is not yet ready: {message}");

                (
                    Ok(Action::requeue(requeue_after)),
                    message,
                    reason,
                    "False".into(),
                )
            }
            Err(Error::ProvisioningFailed(ref message)) => {
                // Retry provisioning failures after 5 seconds - transient gRPC failures
                // should recover quickly once the pod's gRPC server is fully initialized
                warn!("Cluster provisioning failed, will retry: {message}");

                (
                    Ok(Action::requeue(Duration::from_secs(5))),
                    format!("Provisioning failed: {message}"),
                    "ProvisioningFailed".into(),
                    "False".into(),
                )
            }
            Err(err) => {
                let message = err.to_string();
                (
                    Err(err),
                    message,
                    "FailedReconcile".into(),
                    "Unknown".into(),
                )
            }
        };

        let existing_ready = self
            .status
            .as_ref()
            .and_then(|s| s.conditions.as_ref())
            .and_then(|c| c.iter().find(|cond| cond.r#type == "Ready"));
        let now = k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(Utc::now());

        let mut ready = RestateClusterCondition {
            last_transition_time: Some(
                existing_ready
                    .and_then(|r| r.last_transition_time.clone())
                    .unwrap_or_else(|| now.clone()),
            ),
            message: Some(message),
            reason: Some(reason),
            status,
            r#type: "Ready".into(),
        };

        if existing_ready.map(|r| &r.status) != Some(&ready.status) {
            // update transition time if the status has at all changed
            ready.last_transition_time = Some(now)
        }

        let ready_status = ready.status.clone();

        // Preserve the provisioned status from the existing status, or set it if we just provisioned
        let provisioned = if set_provisioned {
            Some(true)
        } else {
            self.status.as_ref().and_then(|s| s.provisioned)
        };
        let new_status = Patch::Apply(json!({
            "apiVersion": "restate.dev/v1",
            "kind": "RestateCluster",
            "status": RestateClusterStatus {
                // Replacing the whole list is what clears the `Reconciling` condition after
                // a suspension.
                conditions: Some(vec![ready]),
                reconciliation: Some(state_after_reconcile(
                    self.status.as_ref().and_then(|s| s.reconciliation),
                    &ready_status,
                )),
                provisioned,
            }
        }));
        let ps = PatchParams::apply("restate-operator").force();
        let _o = rcs.patch_status(&name, &ps, &new_status).await?;

        result
    }

    // Finalizer cleanup (the object was deleted, ensure nothing is orphaned)
    async fn cleanup(&self, ctx: Arc<Context>) -> Result<Action> {
        // RestateCluster doesn't have any real cleanup, so we just publish an event
        ctx.recorder
            .publish(
                &Event {
                    type_: EventType::Normal,
                    reason: "DeleteRequested".into(),
                    note: Some(format!("Delete `{}`", self.name_any())),
                    action: "Deleting".into(),
                    secondary: None,
                },
                &self.object_ref(&()),
            )
            .await?;
        Ok(Action::await_change())
    }
}

async fn apply_namespace(nss: &Api<Namespace>, ns: Namespace) -> std::result::Result<(), Error> {
    let name = ns.metadata.name.as_ref().unwrap();
    let params = PatchParams::apply("restate-operator").force();
    debug!("Applying Namespace {}", name);
    nss.patch(name, &params, &Patch::Apply(&ns)).await?;
    Ok(())
}

// Initialize the controller and shared state (given the crd is installed)
pub async fn run(client: Client, metrics: Metrics, state: State) {
    let api_groups = match wait_for_api_groups(&client).await {
        Ok(Some(list)) => list,
        Ok(None) => return,
        Err(e) => {
            error!("Could not list api groups: {e:?}");
            std::process::exit(1);
        }
    };

    let (
        security_group_policy_installed,
        pod_identity_association_installed,
        secret_provider_class_installed,
        iam_policy_member_installed,
    ) = api_groups.groups.iter().fold(
        (false, false, false, false),
        |(sgp, pia, spc, ipm), group| {
            fn group_matches<R: Resource<DynamicType = ()>>(group: &APIGroup) -> bool {
                group.name == R::group(&())
                    && group.versions.iter().any(|v| v.version == R::version(&()))
            }
            (
                sgp || group_matches::<SecurityGroupPolicy>(group),
                pia || group_matches::<PodIdentityAssociation>(group),
                spc || group_matches::<SecretProviderClass>(group),
                ipm || group_matches::<IAMPolicyMember>(group),
            )
        },
    );

    // ASO groups are installed per resource, so check the exact group and version of each kind
    let azure_identity_crds_installed = {
        fn group_has<R: Resource<DynamicType = ()>>(groups: &[APIGroup]) -> bool {
            groups.iter().any(|group| {
                group.name == R::group(&())
                    && group.versions.iter().any(|v| v.version == R::version(&()))
            })
        }
        group_has::<UserAssignedIdentity>(&api_groups.groups)
            && group_has::<FederatedIdentityCredential>(&api_groups.groups)
            && group_has::<RoleAssignment>(&api_groups.groups)
    };

    if state.azure_workload_identity.is_some() && !azure_identity_crds_installed {
        warn!(
            "Azure Workload Identity is configured, but the Azure Service Operator CRDs (managedidentity.azure.com UserAssignedIdentity and FederatedIdentityCredential, authorization.azure.com RoleAssignment) are not all available on the apiserver; clusters that ask for it stay NotReady, and the operator must be restarted after the CRDs are installed because the watches are decided at startup"
        );
    }

    let rc_api = Api::<RestateCluster>::all(client.clone());
    let ns_api = Api::<Namespace>::all(client.clone());
    let ss_api = Api::<StatefulSet>::all(client.clone());
    let pvc_api = Api::<PersistentVolumeClaim>::all(client.clone());
    let svc_api = Api::<Service>::all(client.clone());
    let svcacc_api = Api::<ServiceAccount>::all(client.clone());
    let pdb_api = Api::<PodDisruptionBudget>::all(client.clone());
    let cm_api = Api::<ConfigMap>::all(client.clone());
    let np_api = Api::<NetworkPolicy>::all(client.clone());
    let pia_api = Api::<PodIdentityAssociation>::all(client.clone());
    let ipm_api = Api::<IAMPolicyMember>::all(client.clone());
    let sgp_api = Api::<SecurityGroupPolicy>::all(client.clone());
    let spc_api = Api::<SecretProviderClass>::all(client.clone());

    if state.aws_pod_identity_association_cluster.is_some() && !pod_identity_association_installed {
        error!(
            "PodIdentityAssociation is not available on apiserver, but a pod identity association cluster was provided. Is the CRD installed?"
        );
        std::process::exit(1);
    }

    match wait_for_crd::<RestateCluster>(ReadinessGate::RestateCluster, &client, &metrics, &state)
        .await
    {
        Ok(CrdWait::Available) => {}
        Ok(CrdWait::ShuttingDown) => return,
        Err(e) => {
            error!("Could not determine whether the RestateCluster CRD is installed; {e:?}");
            std::process::exit(1);
        }
    }

    // all resources we create have this label
    let cfg = Config::default().labels("app.kubernetes.io/name=restate");
    // but restateclusters themselves dont
    let rc_cfg = Config::default();

    let (pvc_meta_store, pvc_meta_writer) = reflector::store();
    let pvc_meta_reflector = reflector(pvc_meta_writer, metadata_watcher(pvc_api, cfg.clone()))
        .touched_objects()
        .default_backoff();

    let (ss_store, ss_writer) = reflector::store();
    let ss_reflector = reflector(ss_writer, watcher(ss_api, cfg.clone()))
        .map(ensure_deletion_change)
        .touched_objects()
        .default_backoff()
        .predicate_filter(changed_predicate.combine(status_predicate_serde));

    let np_watcher = metadata_watcher(np_api, cfg.clone())
        .map(ensure_deletion_change)
        .touched_objects()
        .predicate_filter(changed_predicate);

    let ns_watcher = metadata_watcher(ns_api, cfg.clone())
        .map(ensure_deletion_change)
        .touched_objects()
        .predicate_filter(changed_predicate);

    let svcacc_watcher = metadata_watcher(svcacc_api, cfg.clone())
        .map(ensure_deletion_change)
        .touched_objects()
        .predicate_filter(changed_predicate);

    let pdb_watcher = metadata_watcher(pdb_api, cfg.clone())
        .map(ensure_deletion_change)
        .touched_objects()
        .predicate_filter(changed_predicate);

    let svc_watcher = watcher(svc_api, cfg.clone())
        .map(ensure_deletion_change)
        .touched_objects()
        // svc has no generation so we hash the spec to check for changes
        .predicate_filter(changed_predicate.combine(spec_predicate_serde));

    let cm_watcher = watcher(cm_api, cfg.clone())
        .map(ensure_deletion_change)
        .touched_objects()
        // cm has no generation so we hash the data to check for changes
        .predicate_filter(changed_predicate.combine(spec_predicate));

    // The reconciler writes the RestateCluster's status on every pass, and an unfiltered
    // watch hands that write straight back as the next trigger. Hash only what the
    // reconciler reads: spec (generation), the break-glass annotation, and the finalizer
    // the kube helper adds before its first real pass. The reflector is written before
    // the filter, so the reconciler still sees the latest status on a requeue.
    let (rc_store, rc_writer) = reflector::store();
    let rc_reflector = reflector(rc_writer, watcher(rc_api, rc_cfg.clone()))
        .touched_objects()
        .default_backoff()
        .predicate_filter(restate_cluster_predicate);

    let controller = Controller::for_stream(rc_reflector, rc_store)
        .shutdown_on_signal()
        .watches_stream(svc_watcher, cluster_scoped_owners)
        .watches_stream(cm_watcher, cluster_scoped_owners)
        .watches_stream(ns_watcher, cluster_scoped_owners)
        .watches_stream(svcacc_watcher, cluster_scoped_owners)
        .watches_stream(pdb_watcher, cluster_scoped_owners)
        .watches_stream(np_watcher, cluster_scoped_owners)
        .watches_stream(ss_reflector, cluster_scoped_owners)
        .watches_stream(
            pvc_meta_reflector,
            |pvc| -> Option<ObjectRef<RestateCluster>> {
                let name = pvc.labels().get("app.kubernetes.io/name")?.as_str();
                if name != "restate" {
                    // should have been caught by the label selector
                    return None;
                }

                let instance = pvc.labels().get("app.kubernetes.io/instance")?.as_str();

                Some(ObjectRef::new(instance))
            },
        );
    let controller = if pod_identity_association_installed {
        let pia_watcher = watcher(pia_api, cfg.clone())
            .map(ensure_deletion_change)
            .touched_objects()
            // avoid apply loops that seem to happen with crds
            .predicate_filter(changed_predicate.combine(status_predicate));

        let job_api = Api::<Job>::all(client.clone());

        let job_watcher = metadata_watcher(
            job_api,
            Config::default().labels("app.kubernetes.io/name=restate-pia-canary"),
        )
        .map(ensure_deletion_change)
        .touched_objects()
        .predicate_filter(changed_predicate);

        controller
            .watches_stream(pia_watcher, cluster_scoped_owners)
            .watches_stream(job_watcher, cluster_scoped_owners)
    } else {
        controller
    };
    let controller = if security_group_policy_installed {
        let sgp_watcher = metadata_watcher(sgp_api, cfg.clone())
            .map(ensure_deletion_change)
            .touched_objects()
            // avoid apply loops that seem to happen with crds
            .predicate_filter(changed_predicate);

        controller.watches_stream(sgp_watcher, cluster_scoped_owners)
    } else {
        controller
    };
    let controller = if secret_provider_class_installed {
        let spc_watcher = metadata_watcher(spc_api, cfg.clone())
            .map(ensure_deletion_change)
            .touched_objects()
            // avoid apply loops that seem to happen with crds
            .predicate_filter(changed_predicate);

        controller.watches_stream(spc_watcher, cluster_scoped_owners)
    } else {
        controller
    };
    let controller = if state.gcp_workload_identity && iam_policy_member_installed {
        let ipm_watcher = watcher(ipm_api, cfg.clone())
            .map(ensure_deletion_change)
            .touched_objects()
            .predicate_filter(changed_predicate.combine(status_predicate));

        let wi_job_api = Api::<Job>::all(client.clone());
        let wi_job_watcher = metadata_watcher(
            wi_job_api,
            Config::default().labels("app.kubernetes.io/name=restate-wi-canary"),
        )
        .map(ensure_deletion_change)
        .touched_objects()
        .predicate_filter(changed_predicate);

        controller
            .watches_stream(ipm_watcher, cluster_scoped_owners)
            .watches_stream(wi_job_watcher, cluster_scoped_owners)
    } else {
        controller
    };
    let controller = if state.azure_workload_identity.is_some() && azure_identity_crds_installed {
        let watch = Config::default().labels("app.kubernetes.io/name=restate");
        let uai_watcher = watcher(
            Api::<UserAssignedIdentity>::all(client.clone()),
            watch.clone(),
        )
        .map(ensure_deletion_change)
        .touched_objects()
        .predicate_filter(changed_predicate.combine(status_predicate));
        let fic_watcher = watcher(
            Api::<FederatedIdentityCredential>::all(client.clone()),
            watch.clone(),
        )
        .map(ensure_deletion_change)
        .touched_objects()
        .predicate_filter(changed_predicate.combine(status_predicate));
        let ra_watcher = watcher(Api::<RoleAssignment>::all(client.clone()), watch)
            .map(ensure_deletion_change)
            .touched_objects()
            .predicate_filter(changed_predicate.combine(status_predicate));

        let azure_job_watcher = metadata_watcher(
            Api::<Job>::all(client.clone()),
            Config::default().labels(&format!("app.kubernetes.io/name={AZURE_CANARY_JOB_NAME}")),
        )
        .map(ensure_deletion_change)
        .touched_objects()
        .predicate_filter(changed_predicate);

        controller
            .watches_stream(uai_watcher, cluster_scoped_owners)
            .watches_stream(fic_watcher, cluster_scoped_owners)
            .watches_stream(ra_watcher, cluster_scoped_owners)
            .watches_stream(azure_job_watcher, cluster_scoped_owners)
    } else {
        controller
    };
    controller
        .run(
            reconcile,
            error_policy,
            Context::new(
                client,
                metrics,
                state,
                pvc_meta_store,
                ss_store,
                security_group_policy_installed,
                secret_provider_class_installed,
            ),
        )
        .filter_map(|x| async move { Result::ok(x) })
        .for_each(|_| futures::future::ready(()))
        .await;
}

// deletion apparently doesn't lead to any change in metadata otherwise, which means the changed_predicate
// would drop them.
fn ensure_deletion_change<K: Resource, E>(
    mut event: Result<kube::runtime::watcher::Event<K>, E>,
) -> Result<kube::runtime::watcher::Event<K>, E> {
    if let Ok(kube::runtime::watcher::Event::Delete(ref mut object)) = event {
        let meta = object.meta_mut();
        meta.generation = match meta.generation {
            Some(val) => Some(val + 1),
            None => Some(0),
        }
    }
    event
}

/// What a RestateCluster change has to touch to be worth a reconcile. Status is left out
/// on purpose: it is the reconciler's own output.
fn restate_cluster_predicate(rc: &RestateCluster) -> Option<u64> {
    predicates::generation
        .combine(predicates::labels)
        .combine(predicates::annotations)
        .combine(predicates::finalizers)
        .combine(deletion_and_identity_predicate)
        .hash_property(rc)
}

/// The apiserver bumps the generation when it sets `deletionTimestamp`, and a recreated
/// object starts over at generation 1, so neither strictly needs hashing. The filter's cache
/// is keyed by name though, not uid, so hash both rather than lean on those details.
fn deletion_and_identity_predicate<K: Resource>(obj: &K) -> Option<u64> {
    let mut hasher = DefaultHasher::new();
    obj.meta().uid.hash(&mut hasher);
    obj.meta()
        .deletion_timestamp
        .as_ref()
        .map(|t| t.0.timestamp_nanos_opt())
        .hash(&mut hasher);
    Some(hasher.finish())
}

fn changed_predicate<K: Resource>(obj: &K) -> Option<u64> {
    let mut hasher = DefaultHasher::new();
    if let Some(g) = obj.meta().generation {
        // covers spec but not metadata or status
        g.hash(&mut hasher)
    }
    obj.labels().hash(&mut hasher);
    obj.annotations().hash(&mut hasher);
    // ignore status
    Some(hasher.finish())
}

fn status_predicate<K: Resource + HasStatus>(obj: &K) -> Option<u64>
where
    K::Status: Hash,
{
    let mut hasher = DefaultHasher::new();
    if let Some(s) = obj.status() {
        s.hash(&mut hasher)
    }
    Some(hasher.finish())
}

trait MyHasStatus {
    type Status;

    fn status(&self) -> Option<&Self::Status>;
}

impl MyHasStatus for StatefulSet {
    type Status = StatefulSetStatus;

    fn status(&self) -> Option<&Self::Status> {
        self.status.as_ref()
    }
}

fn status_predicate_serde<K: Resource + MyHasStatus>(obj: &K) -> Option<u64>
where
    K::Status: Serialize,
{
    let mut hasher = DefaultHasher::new();
    if let Some(s) = obj.status() {
        serde_hashkey::to_key(s)
            .expect("serde_hashkey never to return an error")
            .hash(&mut hasher);
    }
    Some(hasher.finish())
}

pub trait MyHasSpec {
    type Spec;

    fn spec(&self) -> &Self::Spec;
}

impl MyHasSpec for Service {
    type Spec = Option<ServiceSpec>;

    fn spec(&self) -> &Self::Spec {
        &self.spec
    }
}

impl MyHasSpec for ConfigMap {
    type Spec = Option<std::collections::BTreeMap<String, String>>;

    fn spec(&self) -> &Self::Spec {
        &self.data
    }
}

fn spec_predicate<K: Resource + MyHasSpec>(obj: &K) -> Option<u64>
where
    K::Spec: Hash,
{
    let mut hasher = DefaultHasher::new();
    obj.spec().hash(&mut hasher);
    Some(hasher.finish())
}

fn spec_predicate_serde<K: Resource + MyHasSpec>(obj: &K) -> Option<u64>
where
    K::Spec: Serialize,
{
    let mut hasher = DefaultHasher::new();
    serde_hashkey::to_key(obj.spec())
        .expect("serde_hashkey never to return an error")
        .hash(&mut hasher);
    Some(hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controllers::RECONCILE_ANNOTATION;
    use crate::resources::restateclusters::RestateClusterSpec;
    use futures::stream;

    fn rc(generation: i64) -> RestateCluster {
        let mut rc = RestateCluster::new("test", RestateClusterSpec::default());
        rc.metadata.generation = Some(generation);
        rc.metadata.resource_version = Some("1".into());
        rc
    }

    async fn passed(events: Vec<RestateCluster>) -> Vec<String> {
        stream::iter(events.into_iter().map(Ok))
            .predicate_filter(restate_cluster_predicate)
            .filter_map(|r| async { r.ok() })
            .map(|rc| rc.metadata.resource_version.unwrap())
            .collect()
            .await
    }

    /// Events on a namespaced owned object must schedule the same key as events on the
    /// RestateCluster itself, or the two run as separate, concurrent reconciles.
    #[test]
    fn owned_objects_map_to_the_cluster_key() {
        let mut cluster = rc(1);
        cluster.metadata.uid = Some("uid".into());
        let mut job = Job::default();
        job.metadata.name = Some("restate-wi-canary".into());
        job.metadata.namespace = Some("test".into());
        let owner = cluster.controller_owner_ref(&()).unwrap();
        let mut other = owner.clone();
        other.kind = "Deployment".into();
        other.api_version = "apps/v1".into();
        job.metadata.owner_references = Some(vec![other, owner]);

        let keys = cluster_scoped_owners(job);

        assert_eq!(keys, vec![ObjectRef::from_obj(&cluster)]);
        assert_eq!(keys[0].namespace, None);
    }

    /// The operator's own status write, and the resourceVersion bump that comes with it,
    /// must not trigger the next reconcile.
    #[tokio::test]
    async fn status_only_updates_are_filtered() {
        let first = rc(1);
        let mut status_written = rc(1);
        status_written.metadata.resource_version = Some("2".into());
        status_written.status = Some(RestateClusterStatus {
            conditions: Some(vec![RestateClusterCondition {
                r#type: "Ready".into(),
                status: "True".into(),
                ..Default::default()
            }]),
            provisioned: Some(true),
            reconciliation: None,
        });
        assert_eq!(passed(vec![first, status_written]).await, vec!["1"]);
    }

    /// Everything the reconciler reads still wakes it: spec, the break-glass annotation,
    /// labels, and the finalizer the kube helper adds before its first real pass.
    #[tokio::test]
    async fn spec_annotation_label_and_finalizer_changes_pass() {
        let first = rc(1);
        let mut spec_changed = rc(2);
        spec_changed.metadata.resource_version = Some("2".into());
        let mut suspended = rc(2);
        suspended.metadata.resource_version = Some("3".into());
        suspended
            .annotations_mut()
            .insert(RECONCILE_ANNOTATION.into(), "disabled".into());
        let mut labelled = suspended.clone();
        labelled.metadata.resource_version = Some("4".into());
        labelled.labels_mut().insert("team".into(), "a".into());
        let mut finalized = labelled.clone();
        finalized.metadata.resource_version = Some("5".into());
        finalized
            .finalizers_mut()
            .push(RESTATE_CLUSTER_FINALIZER.into());
        let mut repeated = finalized.clone();
        repeated.metadata.resource_version = Some("6".into());
        assert_eq!(
            passed(vec![
                first,
                spec_changed,
                suspended,
                labelled,
                finalized,
                repeated
            ])
            .await,
            vec!["1", "2", "3", "4", "5"]
        );
    }

    /// A delete request only sets `deletionTimestamp`; the finalizer cleanup must run on it.
    #[tokio::test]
    async fn a_deletion_timestamp_passes() {
        let first = rc(1);
        let mut deleting = rc(1);
        deleting.metadata.resource_version = Some("2".into());
        deleting.metadata.deletion_timestamp = Some(
            k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(Utc::now()),
        );
        assert_eq!(passed(vec![first, deleting]).await, vec!["1", "2"]);
    }

    /// The filter's cache is keyed by name, so a cluster recreated under the same name must
    /// not be mistaken for the one that was deleted.
    #[tokio::test]
    async fn a_recreated_cluster_passes() {
        let mut first = rc(1);
        first.metadata.uid = Some("old".into());
        let mut recreated = rc(1);
        recreated.metadata.resource_version = Some("2".into());
        recreated.metadata.uid = Some("new".into());
        assert_eq!(passed(vec![first, recreated]).await, vec!["1", "2"]);
    }
}
