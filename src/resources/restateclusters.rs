use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::PathBuf;

use k8s_openapi::api::core::v1::{
    Affinity, Container, EnvVar, Lifecycle, LocalObjectReference, PodDNSConfig,
    ResourceRequirements, Toleration, TopologySpreadConstraint, Volume, VolumeMount,
};
use k8s_openapi::api::networking::v1;
use k8s_openapi::api::networking::v1::{NetworkPolicyPeer, NetworkPolicyPort};

use kube::{CustomResource, KubeSchema};
use schemars::JsonSchema;
use schemars::Schema;
use serde::{Deserialize, Serialize};

pub static RESTATE_CLUSTER_FINALIZER: &str = "clusters.restate.dev";

/// Represents the configuration of a Restate Cluster
#[derive(CustomResource, KubeSchema, Deserialize, Serialize, Clone, Debug)]
#[cfg_attr(test, derive(Default))]
#[kube(
    kind = "RestateCluster",
    group = "restate.dev",
    version = "v1",
    schema = "manual",
    printcolumn = r#"{"name":"Ready", "type":"string", "jsonPath":".status.conditions[?(@.type==\"Ready\")].status"}"#,
    printcolumn = r#"{"name":"Status", "priority": 1, "type":"string", "jsonPath":".status.conditions[?(@.type==\"Ready\")].message"}"#,
    printcolumn = r#"{"name":"Age", "description": "CreationTimestamp is a timestamp representing the server time when this object was created. It is not guaranteed to be set in happens-before order across separate operations. Clients may not set this value. It is represented in RFC3339 form and is in UTC", "type":"date", "jsonPath":".metadata.creationTimestamp"}"#
)]
#[kube(status = "RestateClusterStatus", shortname = "rsc")]
#[serde(rename_all = "camelCase")]
// Provisioning passes logReplication before any node can be asked, so the rule must hold up front.
#[x_kube(validation = Rule::new(
    "!has(self.cluster) || !has(self.cluster.logReplication) || 2 * self.cluster.logReplication - 1 <= (has(self.compute.replicas) ? self.compute.replicas : 1)"
).message("spec.compute.replicas must be at least 2 * spec.cluster.logReplication - 1"))]
pub struct RestateClusterSpec {
    /// clusterName sets the RESTATE_CLUSTER_NAME environment variable. Defaults to the object name.
    pub cluster_name: Option<String>,
    /// Cluster-wide configuration options
    // Added with v2.1.0
    pub cluster: Option<Cluster>,
    pub storage: RestateClusterStorage,
    pub compute: RestateClusterCompute,
    pub security: Option<RestateClusterSecurity>,
    /// TOML-encoded Restate config file
    pub config: Option<String>,
}

/// Cluster-wide configuration options
#[derive(Deserialize, Serialize, Clone, Default, Debug, KubeSchema)]
#[serde(rename_all = "camelCase")]
pub struct Cluster {
    /// Whether the operator should automatically provision the cluster.
    /// When enabled, the operator will call the Restate gRPC ProvisionCluster API after pods are running.
    /// Defaults to false for backwards compatibility.
    #[serde(default)]
    pub auto_provision: bool,
    /// logReplication is the number of nodes each log record is copied to. The operator raises a
    /// running cluster to it once at least 2 * logReplication - 1 log-servers are ready.
    /// It cannot be decreased. If unset, log replication is left alone.
    #[schemars(range(min = 1, max = 255))]
    #[x_kube(validation = Rule::new("self >= oldSelf").message("logReplication cannot be decreased"))]
    pub log_replication: Option<i32>,
}

// Hoisted from the derived implementation so that we can restrict names to be valid namespace names
impl schemars::JsonSchema for RestateCluster {
    fn schema_name() -> Cow<'static, str> {
        "RestateCluster".into()
    }
    fn schema_id() -> Cow<'static, str> {
        "restate_operator::controller::RestateCluster".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> Schema {
        let spec_schema = generator.subschema_for::<RestateClusterSpec>();
        let status_schema = generator.subschema_for::<Option<RestateClusterStatus>>();

        schemars::json_schema!({
            "type": "object",
            "description": "RestateCluster describes the configuration and status of a Restate cluster.",
            "properties": {
                "metadata": {
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": 63,
                            "pattern": "^[a-z0-9]([-a-z0-9]*[a-z0-9])?(\\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*$"
                        }
                    }
                },
                "spec": spec_schema,
                "status": status_schema
            },
            "required": ["metadata", "spec"]
        })
    }
}

/// Storage configuration
#[derive(Deserialize, Serialize, Clone, Default, Debug, KubeSchema)]
#[serde(rename_all = "camelCase")]
pub struct RestateClusterStorage {
    /// storageClassName is the name of the StorageClass required by the claim. More info: https://kubernetes.io/docs/concepts/storage/persistent-volumes#class-1.
    /// This field is immutable
    #[schemars(default)]
    #[validate(rule = "self == oldSelf", message = "storageClassName is immutable")]
    pub storage_class_name: Option<String>,
    /// storageRequestBytes is the amount of storage to request in volume claims. It is allowed to increase but not decrease.
    #[schemars(range(min = 1))]
    #[validate(
        rule = "self >= oldSelf",
        message = "storageRequestBytes cannot be decreased"
    )]
    pub storage_request_bytes: i64,
    /// volumeAttributesClassName may be used to set the VolumeAttributesClass used by this claim.
    #[schemars(default)]
    pub volume_attributes_class_name: Option<String>,
}

/// Compute configuration
#[derive(Deserialize, Serialize, Clone, Default, Debug, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RestateClusterCompute {
    /// replicas is the desired number of Restate nodes. If unspecified, defaults to 1.
    pub replicas: Option<i32>,
    /// Annotations to set on the Restate pod template. These are merged with any annotations
    /// the operator sets internally (e.g. for workload identity, trusted CA certs).
    pub annotations: Option<BTreeMap<String, String>>,
    /// Labels to set on the Restate pod template. These are merged with the standard labels
    /// the operator sets (app.kubernetes.io/name, etc.).
    pub labels: Option<BTreeMap<String, String>>,
    /// Container image name. More info: https://kubernetes.io/docs/concepts/containers/images.
    pub image: String,
    /// Entrypoint array. Not executed within a shell. The container image's ENTRYPOINT is used if this is not provided.
    pub command: Option<Vec<String>>,
    /// Arguments to the entrypoint. The container image's CMD is used if this is not provided.
    pub args: Option<Vec<String>>,
    /// Image pull policy. One of Always, Never, IfNotPresent. Defaults to Always if :latest tag is specified, or IfNotPresent otherwise. More info: https://kubernetes.io/docs/concepts/containers/images#updating-images
    pub image_pull_policy: Option<String>,
    /// Optional list of references to secrets in the same namespace to use for pulling the image.
    /// More info:
    /// https://kubernetes.io/docs/concepts/containers/images#specifying-imagepullsecrets-on-a-pod
    pub image_pull_secrets: Option<Vec<LocalObjectReference>>,
    /// List of environment variables to set in the container; these may override defaults
    #[schemars(default, schema_with = "env_schema")]
    pub env: Option<Vec<EnvVar>>,
    /// Compute Resources for the Restate container. More info: https://kubernetes.io/docs/concepts/configuration/manage-resources-containers/
    pub resources: Option<ResourceRequirements>,
    /// Specifies the DNS parameters of the Restate pod. Parameters specified here will be merged to the generated DNS configuration based on DNSPolicy.
    pub dns_config: Option<PodDNSConfig>,
    /// Set DNS policy for the pod. Defaults to "ClusterFirst". Valid values are 'ClusterFirstWithHostNet', 'ClusterFirst', 'Default' or 'None'. DNS parameters given in DNSConfig will be merged with the policy selected with DNSPolicy.
    pub dns_policy: Option<String>,
    /// If specified, the pod's tolerations.
    pub tolerations: Option<Vec<Toleration>>,
    /// If specified, a node selector for the pod
    #[schemars(default, schema_with = "node_selector_schema")]
    pub node_selector: Option<BTreeMap<String, String>>,
    /// If specified, pod affinity
    pub affinity: Option<Affinity>,
    /// TopologySpreadConstraints describes how a group of pods ought to spread across topology domains. Scheduler will schedule pods in a way which abides by the constraints.
    pub topology_spread_constraints: Option<Vec<TopologySpreadConstraint>>,
    /// If specified, the pod's priority. PriorityClassName indicates the name of the PriorityClass that should be applied to the Restate pods.
    pub priority_class_name: Option<String>,
    /// Lifecycle hooks (postStart / preStop) for the Restate container. Note: Kubernetes runs the
    /// postStart hook concurrently with the container entrypoint and gives no ordering guarantee
    /// relative to the Restate process starting, so it is not a reliable "before Restate starts" hook.
    /// For strict pre-start ordering, wrap the entrypoint via command/args instead.
    pub lifecycle: Option<Lifecycle>,
    /// Native sidecar containers to run alongside the Restate container. Each is started before the
    /// Restate container and terminated after it. The operator forces restartPolicy to "Always" so
    /// these behave as sidecars rather than plain init containers. Native sidecars require Kubernetes
    /// 1.29+ (GA in 1.33); older clusters reject restartPolicy on init containers.
    pub sidecars: Option<Vec<Container>>,
    /// Optional duration in seconds the pod needs to terminate gracefully. Defaults to 60. A value of 0
    /// terminates immediately (SIGKILL, skipping any preStop hook).
    pub termination_grace_period_seconds: Option<i64>,
    /// Additional volumes to add to the Restate pod, on top of those the operator manages. These can be
    /// mounted into the Restate container via extraVolumeMounts or into sidecar containers. Names must
    /// not collide with operator-managed volumes: "storage", "tmp", and "config" always, plus
    /// "combined-ca-certs" and "trusted-ca-<n>" when trustedCaCerts is set, and
    /// "request-signing-private-key-secret"/"request-signing-private-key-secret-provider" when
    /// requestSigningPrivateKey is set. The operator rejects a colliding name with a clear error.
    pub extra_volumes: Option<Vec<Volume>>,
    /// Additional volume mounts for the Restate container. The referenced volumes must be declared in
    /// extraVolumes (or be operator-managed).
    pub extra_volume_mounts: Option<Vec<VolumeMount>>,
}

fn env_schema(g: &mut schemars::SchemaGenerator) -> Schema {
    let env_var_schema = g.subschema_for::<EnvVar>();
    schemars::json_schema!({
        "items": env_var_schema,
        "nullable": true,
        "type": "array",
        "x-kubernetes-list-map-keys": ["name"],
        "x-kubernetes-list-type": "map"
    })
}

fn node_selector_schema(_g: &mut schemars::SchemaGenerator) -> Schema {
    schemars::json_schema!({
        "description": "If specified, a node selector for the pod",
        "additionalProperties": {
            "type": "string"
        },
        "type": "object",
        "x-kubernetes-map-type": "atomic"
    })
}

/// Security configuration
#[derive(Deserialize, Serialize, Clone, Default, Debug, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RestateClusterSecurity {
    /// Annotations to set on the Service created for Restate
    pub service_annotations: Option<BTreeMap<String, String>>,
    /// Annotations to set on the ServiceAccount created for Restate
    pub service_account_annotations: Option<BTreeMap<String, String>>,
    /// If set, create an AWS PodIdentityAssociation using the ACK CRD in order to give the Restate pod access to this role and
    /// allow the cluster to reach the Pod Identity agent.
    pub aws_pod_identity_association_role_arn: Option<String>,
    /// If true, and the operator is configured for Azure Workload Identity, create a managed identity for this
    /// cluster through Azure Service Operator (a UserAssignedIdentity, a FederatedIdentityCredential and a
    /// RoleAssignment limited to this cluster's prefix of the snapshot container) and give the Restate pod access to it.
    /// The operator sets the `azure.workload.identity/client-id` annotation on the ServiceAccount itself.
    pub azure_workload_identity: Option<bool>,
    /// If set, create an AWS SecurityGroupPolicy CRD object to place the Restate pod into these security groups
    pub aws_pod_security_groups: Option<Vec<String>>,
    /// If set, the operator will not create any network policies for this cluster.
    /// Defaults to false.
    pub disable_network_policies: Option<bool>,
    /// If true, the deny-all network policy covers every pod in the cluster's namespace, not only the
    /// Restate pods, so no other pod there sends or receives traffic unless another policy admits it.
    /// The operator's credential canaries keep the egress the Restate pods have: DNS, the public
    /// internet, the network egress rules and the AWS Pod Identity agent. Has no effect when network
    /// policies are disabled. Defaults to false.
    pub isolate_namespace: Option<bool>,
    /// Network peers to allow inbound access to restate ports
    /// If unset, will not allow any new traffic. Set any of these to [] to allow all traffic - not recommended.
    pub network_peers: Option<RestateClusterNetworkPeers>,
    /// If set to true, add a rule to the allow-admin-access NetworkPolicy allowing traffic from this operator.
    /// This is needed when using RestateDeployments which rely on the operator calling the admin API to
    /// register your service.
    /// Defaults to true.
    pub allow_operator_access_to_admin: Option<bool>,
    /// Egress rules to allow the cluster to make outbound requests; this is in addition to the default
    /// of allowing public internet access, cluster DNS access and pods labelled with `allow.restate.dev/<cluster-name>: "true"`.
    /// Providing a single empty rule will allow all outbound traffic - not recommended
    pub network_egress_rules: Option<Vec<NetworkPolicyEgressRule>>,
    /// If set, configure the use of a private key to sign outbound requests from this cluster
    pub request_signing_private_key: Option<RequestSigningPrivateKey>,
    /// Optional list of Secrets containing trusted CA certificates.
    /// Each cert is appended to the system CA bundle via an init container.
    pub trusted_ca_certs: Option<Vec<TrustedCACert>>,
}

#[derive(Deserialize, Serialize, Clone, Debug, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TrustedCACert {
    /// Name of the Secret containing the CA certificate
    pub secret_name: String,
    /// Key within the Secret that contains the PEM-encoded certificate
    pub key: String,
}

#[derive(Deserialize, Serialize, Clone, Default, Debug, JsonSchema)]
pub struct RestateClusterNetworkPeers {
    #[schemars(default, schema_with = "network_peers_schema")]
    pub ingress: Option<Vec<NetworkPolicyPeer>>,
    #[schemars(default, schema_with = "network_peers_schema")]
    pub admin: Option<Vec<NetworkPolicyPeer>>,
    /// Network peers to allow inbound access to the node port (5122).
    /// This is used for inter-cluster communication and operator access for provisioning.
    // Added with v2.1.0
    #[schemars(default, schema_with = "network_peers_schema")]
    pub node: Option<Vec<NetworkPolicyPeer>>,
    /// Deprecated: use `node` instead. If both are set, `node` takes precedence.
    #[schemars(default, schema_with = "network_peers_schema")]
    pub metrics: Option<Vec<NetworkPolicyPeer>>,
}

impl RestateClusterNetworkPeers {
    /// Returns the node peers, falling back to metrics for backwards compatibility.
    pub fn node_peers(&self) -> Option<&[NetworkPolicyPeer]> {
        self.node.as_deref().or(self.metrics.as_deref())
    }
}

fn network_peers_schema(g: &mut schemars::SchemaGenerator) -> Schema {
    let peer_schema = g.subschema_for::<NetworkPolicyPeer>();
    schemars::json_schema!({
        "items": peer_schema,
        "nullable": true,
        "type": "array",
        "x-kubernetes-list-type": "atomic"
    })
}

/// NetworkPolicyEgressRule describes a particular set of traffic that is allowed out of pods matched by a NetworkPolicySpec's podSelector. The traffic must match both ports and to. This type is beta-level in 1.8
#[derive(Deserialize, Serialize, Clone, Default, Debug, JsonSchema)]
pub struct NetworkPolicyEgressRule {
    /// ports is a list of destination ports for outgoing traffic. Each item in this list is combined using a logical OR. If this field is empty or missing, this rule matches all ports (traffic not restricted by port). If this field is present and contains at least one item, then this rule allows traffic only if the traffic matches at least one port in the list.
    #[schemars(default, schema_with = "network_ports_schema")]
    pub ports: Option<Vec<NetworkPolicyPort>>,

    /// to is a list of destinations for outgoing traffic of pods selected for this rule. Items in this list are combined using a logical OR operation. If this field is empty or missing, this rule matches all destinations (traffic not restricted by destination). If this field is present and contains at least one item, this rule allows traffic only if the traffic matches at least one item in the to list.
    #[schemars(default, schema_with = "network_peers_schema")]
    pub to: Option<Vec<NetworkPolicyPeer>>,
}

impl From<NetworkPolicyEgressRule> for v1::NetworkPolicyEgressRule {
    fn from(value: NetworkPolicyEgressRule) -> Self {
        Self {
            ports: value.ports,
            to: value.to,
        }
    }
}

fn network_ports_schema(_: &mut schemars::SchemaGenerator) -> Schema {
    schemars::json_schema!({
        "items": {
            "description": "NetworkPolicyPort describes a port to allow traffic on",
            "properties": {
                "endPort": {
                    "description": "endPort indicates that the range of ports from port to endPort if set, inclusive, should be allowed by the policy. This field cannot be defined if the port field is not defined or if the port field is defined as a named (string) port. The endPort must be equal or greater than port.",
                    "format": "int32",
                    "type": "integer"
                },
                "port": {
                    "x-kubernetes-int-or-string": true,
                    "anyOf": [{"type": "integer"}, {"type": "string"}],
                    "description": "port represents the port on the given protocol. This can either be a numerical or named port on a pod. If this field is not provided, this matches all port names and numbers. If present, only traffic on the specified protocol AND port will be matched."
                },
                "protocol": {
                    "description": "protocol represents the protocol (TCP, UDP, or SCTP) which traffic must match. If not specified, this field defaults to TCP.",
                    "type": "string"
                }
            },
            "type": "object"
        },
        "nullable": true,
        "type": "array",
        "x-kubernetes-list-type": "atomic"
    })
}

/// Configuration for request signing private keys. Exactly one source of 'secret', 'secretProvider'
/// must be provided.
#[derive(Deserialize, Serialize, Clone, Default, Debug, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RequestSigningPrivateKey {
    /// The version of Restate request signing that the key is for; currently only "v1" accepted.
    pub version: String,
    /// A Kubernetes Secret source for the private key
    pub secret: Option<SecretSigningKeySource>,
    /// A CSI secret provider source for the private key; will create a SecretProviderClass.
    pub secret_provider: Option<SecretProviderSigningKeySource>,
}

#[derive(Deserialize, Serialize, Clone, Default, Debug, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SecretSigningKeySource {
    /// The key of the secret to select from.  Must be a valid secret key.
    pub key: String,
    /// Name of the secret.
    pub secret_name: String,
}

#[derive(Deserialize, Serialize, Clone, Default, Debug, JsonSchema)]
pub struct SecretProviderSigningKeySource {
    /// Configuration for specific provider
    pub parameters: Option<BTreeMap<String, String>>,
    /// Configuration for provider name
    pub provider: Option<String>,
    /// The path of the private key relative to the root of the mounted volume
    pub path: PathBuf,
}

/// Status of the RestateCluster.
/// This is set and managed automatically.
/// Read-only.
/// More info: https://git.k8s.io/community/contributors/devel/sig-architecture/api-conventions.md#spec-and-status
#[derive(Deserialize, Serialize, Clone, Default, Debug, JsonSchema)]
pub struct RestateClusterStatus {
    pub conditions: Option<Vec<RestateClusterCondition>>,
    /// What the operator is currently doing with this cluster.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(default, schema_with = "crate::resources::reconciliation_schema")]
    pub reconciliation: Option<crate::resources::ReconciliationState>,
    /// Whether the cluster has been provisioned by the operator.
    /// This is set to true after successful provisioning to avoid repeated provisioning attempts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provisioned: Option<bool>,
    /// Cluster configuration the operator last read from the running cluster.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed: Option<RestateClusterObserved>,
}

/// Cluster configuration as read from the running cluster.
#[derive(Deserialize, Serialize, Clone, Debug, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RestateClusterObserved {
    /// The cluster's log replication, as last read.
    pub log_replication: Option<i32>,
}

#[derive(Deserialize, Serialize, Clone, Default, Debug, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RestateClusterCondition {
    /// Last time the condition transitioned from one status to another.
    pub last_transition_time: Option<k8s_openapi::apimachinery::pkg::apis::meta::v1::Time>,

    /// Human-readable message indicating details about last transition.
    pub message: Option<String>,

    /// Unique, one-word, CamelCase reason for the condition's last transition.
    pub reason: Option<String>,

    /// Status is the status of the condition. Can be True, False, Unknown.
    pub status: String,

    /// Type of the condition, known values are (`Ready`).
    pub r#type: String,
}
