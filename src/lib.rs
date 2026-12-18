use controllers::restatecluster::InvalidSigningKeyError;
use k8s_openapi::api::apps::v1::ReplicaSetStatus;
use std::time::Duration;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum Error {
    #[error("SerializationError: {0}")]
    SerializationError(#[from] serde_json::Error),

    #[error("Kube Error: {0}")]
    KubeError(#[from] kube::Error),

    #[error("Finalizer Error: {0}")]
    // NB: awkward type because finalizer::Error embeds the reconciler error (which is this)
    // so boxing this error to break cycles
    FinalizerError(#[from] Box<kube::runtime::finalizer::Error<Error>>),

    #[error("Cluster is not yet Ready: {message}")]
    NotReady {
        message: String,
        reason: String,
        requeue_after: Option<Duration>,
    },

    #[error("RestateDeployment is not yet Ready: {message}")]
    DeploymentNotReady {
        message: String,
        reason: String,
        requeue_after: Option<Duration>,
        replica_set_status: Option<Box<ReplicaSetStatus>>,
    },

    #[error("Invalid Restate configuration: {0}")]
    InvalidRestateConfig(String),

    #[error("Cluster provisioning failed: {0}")]
    ProvisioningFailed(String),

    #[error("Cluster was successfully provisioned")]
    Provisioned,

    #[error("The RestateCloudEnvironment {0} does not exist")]
    RestateCloudEnvironmentNotFound(String),

    #[error("The Secret {0} does not exist")]
    SecretNotFound(String),
    #[error("The Secret key {0} in {1} does not exist")]
    SecretKeyNotFound(String, String),

    #[error("The bearer token is invalid")]
    InvalidBearerToken,

    #[error(transparent)]
    InvalidSigningKeyError(#[from] InvalidSigningKeyError),

    #[error("Failed to make Restate admin API call: {0}")]
    AdminCallFailed(reqwest::Error),

    #[error("Restate admin API call failed ({status}): {body}")]
    AdminCallRejected {
        status: reqwest::StatusCode,
        url: String,
        body: String,
    },

    #[error("Encountered a hash collision, will retry with a new template hash")]
    HashCollision,

    /// The desired version is registered but Restate still routes new invocations somewhere
    /// else. Kept distinct from `DeploymentNotReady`: the pods are fine, it is the routing
    /// that has not caught up, and `Ready=True` must not be reported until it has.
    #[error("RestateDeployment version is not latest in Restate: {message}")]
    DeploymentNotLatest {
        message: String,
        reason: String,
        requeue_after: Option<Duration>,
    },

    #[error(
        "This RestateDeployment is backing active versions in Restate: {blocked_by}. If you want to delete the RestateDeployment, either register new endpoints for the relevant services or cancel/complete the outstanding invocations."
    )]
    DeploymentInUse {
        blocked_by: String,
        requeue_after: Option<Duration>,
    },

    #[error(
        "This RestateDeployment is still backing active versions in Restate after the {timeout_seconds}s drain timeout: {blocked_by}. Cancel/complete the outstanding invocations, raise `spec.restate.drain.timeoutSeconds`, or set `spec.restate.drain.onTimeout: force` (or `spec.restate.deletePolicy: force`) to delete without waiting for them."
    )]
    DeletionDrainOverdue {
        blocked_by: String,
        timeout_seconds: i64,
        requeue_after: Option<Duration>,
    },

    #[error(
        "This RestateDeployment is backing recently-active versions in Restate. It will be removed after the drain delay period."
    )]
    DeploymentDraining { requeue_after: Option<Duration> },

    /// Restate returned a stale/incomplete view of registered deployments or services
    /// (for example while a restarting node has not yet loaded its schema, restate#6063).
    /// Cleanup is held and retried rather than acting on the missing entries.
    #[error("Restate admin API returned stale deployment usage: {message}")]
    StaleDeploymentUsage {
        message: String,
        requeue_after: Duration,
        /// True when this pass changed the deployment identity (e.g. re-registered under a
        /// new id), so `reconcile_status` must not preserve an earlier `Ready=True`.
        identity_changed: bool,
    },

    #[error("Knative Configuration is not ready: {message}")]
    ConfigurationNotReady {
        message: String,
        reason: String,
        requeue_after: Option<Duration>,
    },

    #[error("Knative Route is not ready: {message}")]
    RouteNotReady {
        message: String,
        reason: String,
        requeue_after: Option<Duration>,
    },

    #[error(transparent)]
    InvalidUrl(#[from] url::ParseError),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub fn metric_label(&self) -> &'static str {
        match self {
            Error::SerializationError(_) => "SerializationError",
            Error::KubeError(_) => "KubeError",
            Error::FinalizerError(_) => "FinalizerError",
            Error::NotReady { .. } => "NotReady",
            Error::DeploymentNotReady { .. } => "ServiceNotReady",
            Error::InvalidRestateConfig(_) => "InvalidRestateConfig",
            Error::RestateCloudEnvironmentNotFound(_) => "RestateCloudEnvironmentNotFound",
            Error::SecretNotFound(_) => "SecretNotFound",
            Error::SecretKeyNotFound(_, _) => "SecretKeyNotFound",
            Error::InvalidBearerToken => "InvalidBearerToken",
            Error::InvalidSigningKeyError(_) => "InvalidSigningKeyError",
            Error::AdminCallFailed(_) => "AdminCallFailed",
            Error::AdminCallRejected { .. } => "AdminCallRejected",
            Error::HashCollision => "HashCollision",
            Error::DeploymentNotLatest { .. } => "DeploymentNotLatest",
            Error::DeploymentInUse { .. } => "DeploymentInUse",
            Error::DeletionDrainOverdue { .. } => "DeletionDrainOverdue",
            Error::DeploymentDraining { .. } => "DeploymentDraining",
            Error::StaleDeploymentUsage { .. } => "StaleDeploymentUsage",
            Error::ConfigurationNotReady { .. } => "ConfigurationNotReady",
            Error::RouteNotReady { .. } => "RouteNotReady",
            Error::InvalidUrl { .. } => "InvalidUrl",
            Error::ProvisioningFailed(_) => "ProvisioningFailed",
            Error::Provisioned => "Provisioned",
        }
    }
}

pub mod controllers;

/// Log and trace integrations
pub mod telemetry;

/// Metrics
mod metrics;

pub use metrics::Metrics;

/// External CRDs
pub mod resources;
