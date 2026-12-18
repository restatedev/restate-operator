use tonic::transport::Channel;
use tracing::{info, warn};

// The generated cluster_ctrl code refers to its sibling package as super::node_ctl_svc
use super::provisioning::{node_channel, node_ctl_svc, node_endpoint};
use node_ctl_svc::{
    IdentResponse, LogServerStatus, NodeStatus, ReplicationProperty,
    node_ctl_svc_client::NodeCtlSvcClient,
};

mod cluster_ctrl {
    tonic::include_proto!("restate.cluster_ctrl");
}

use cluster_ctrl::{
    GetClusterConfigurationRequest, SetClusterConfigurationRequest,
    cluster_ctrl_svc_client::ClusterCtrlSvcClient,
};

const LOG_SERVER_ROLE: &str = "log-server";
const READ_WRITE: &str = "read-write";

async fn connect_node(endpoint: &str) -> Result<Channel, String> {
    node_channel(endpoint)
        .map_err(|e| e.to_string())?
        .connect()
        .await
        .map_err(|e| format!("{endpoint}: {e}"))
}

/// Reads the live log replication and, if `desired` is higher, raises it when safe. Returns the
/// value for `status.observed.logReplication`: None if it is not a node count, Err if unreadable.
/// Pass `desired` only once every pod is ready.
///
/// A raise waits for at least 2R-1 log-servers, all alive, ready and read-write (reported from
/// v1.8.2), so logs keep R copies with R-1 nodes down. SetClusterConfiguration stores any value
/// unchecked, and a log moved to a value too few log-servers can meet stays sealed.
pub async fn reconcile_log_replication(
    namespace: &str,
    cluster_dns: &str,
    replicas: i32,
    desired: Option<i32>,
) -> Result<Option<i32>, String> {
    let channel = connect_node(&node_endpoint(namespace, cluster_dns, 0)).await?;
    let mut cluster_ctrl = ClusterCtrlSvcClient::new(channel);
    let mut config = cluster_ctrl
        .get_cluster_configuration(GetClusterConfigurationRequest {})
        .await
        .map_err(|status| status.to_string())?
        .into_inner()
        .cluster_configuration
        .ok_or("no cluster configuration")?;
    let provider = config
        .bifrost_provider
        .as_mut()
        .ok_or("no Bifrost provider configured")?;
    let Some(current) = provider
        .replication_property
        .as_ref()
        .and_then(|r| node_replication(&r.replication_property))
    else {
        return Ok(None);
    };

    let Some(desired) = desired.filter(|&desired| desired > current) else {
        return Ok(Some(current));
    };

    let mut idents = Vec::new();
    for i in 0..replicas {
        let endpoint = node_endpoint(namespace, cluster_dns, i);
        let ident = NodeCtlSvcClient::new(connect_node(&endpoint).await?)
            .get_ident(())
            .await
            .map_err(|status| format!("GetIdent on {endpoint}: {status}"))?;
        idents.push(ident.into_inner());
    }
    if let Err(reason) = check_raise_safe(&idents, desired) {
        warn!(from = current, to = desired, %reason, "Holding log replication raise");
        return Ok(Some(current));
    }

    provider.replication_property = Some(ReplicationProperty {
        replication_property: desired.to_string(),
    });
    // Unset leaves partition replication unchanged; sending back the value read would pin it.
    config.partition_replication = None;
    cluster_ctrl
        .set_cluster_configuration(SetClusterConfigurationRequest {
            cluster_configuration: Some(config),
        })
        .await
        .map_err(|status| status.to_string())?;
    info!(from = current, to = desired, "Raised log replication");
    Ok(Some(desired))
}

/// Returns why raising log replication to `desired` is unsafe, given every node's GetIdent.
fn check_raise_safe(idents: &[IdentResponse], desired: i32) -> Result<(), String> {
    let mut log_servers = 0;
    for (i, ident) in idents.iter().enumerate() {
        if ident.status() != NodeStatus::Alive {
            return Err(format!("restate-{i} is {:?}", ident.status()));
        }
        if !ident.roles.iter().any(|r| r == LOG_SERVER_ROLE) {
            continue;
        }
        if ident.log_server_status() != LogServerStatus::Ready {
            return Err(format!(
                "log-server restate-{i} is {:?}",
                ident.log_server_status()
            ));
        }
        // storage_state is reported from v1.8.2, which also reports restate_version
        if !ident.restate_version.is_empty() && ident.storage_state.as_deref() != Some(READ_WRITE) {
            return Err(format!(
                "log-server restate-{i} storage state is {:?}, not {READ_WRITE}",
                ident.storage_state
            ));
        }
        log_servers += 1;
    }
    let needed = 2 * desired - 1;
    if log_servers < needed {
        return Err(format!(
            "{log_servers} log-servers; log replication {desired} needs at least {needed}"
        ));
    }
    Ok(())
}

/// Parses a replication property as Restate prints it, e.g. `{node: 2}`, into its node count.
/// Returns None if it has another scope, such as `{node: 3, zone: 2}`.
fn node_replication(property: &str) -> Option<i32> {
    property
        .strip_prefix('{')?
        .strip_suffix('}')?
        .strip_prefix("node:")?
        .trim()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(version: &str, log_server: bool, storage_state: Option<&str>) -> IdentResponse {
        IdentResponse {
            status: NodeStatus::Alive.into(),
            roles: if log_server {
                vec!["admin".into(), LOG_SERVER_ROLE.into()]
            } else {
                vec!["admin".into()]
            },
            log_server_status: LogServerStatus::Ready.into(),
            restate_version: version.into(),
            storage_state: storage_state.map(Into::into),
        }
    }

    #[test]
    fn node_replication_reads_node_scope_only() {
        assert_eq!(node_replication("{node: 2}"), Some(2));
        assert_eq!(node_replication("{node: 3, zone: 2}"), None);
        assert_eq!(node_replication("{zone: 2}"), None);
        assert_eq!(node_replication(""), None);
    }

    #[test]
    fn raise_needs_2r_minus_1_log_servers() {
        let three = vec![node("1.8.2", true, Some(READ_WRITE)); 3];
        assert!(check_raise_safe(&three, 2).is_ok());
        assert!(
            check_raise_safe(&three, 3)
                .unwrap_err()
                .contains("needs at least 5")
        );

        // nodes without the log-server role don't count
        let mut mixed = three.clone();
        mixed[2] = node("1.8.2", false, None);
        assert!(
            check_raise_safe(&mixed, 2)
                .unwrap_err()
                .contains("2 log-servers")
        );
    }

    #[test]
    fn raise_needs_every_log_server_read_write_where_reported() {
        let mut nodes = vec![node("1.8.2", true, Some(READ_WRITE)); 3];
        nodes[1].storage_state = Some("read-only".into());
        assert!(
            check_raise_safe(&nodes, 2)
                .unwrap_err()
                .contains("read-only")
        );
        nodes[1].storage_state = None;
        assert!(check_raise_safe(&nodes, 2).is_err());
    }

    #[test]
    fn older_servers_fall_back_to_readiness() {
        let mut nodes = vec![node("", true, None); 3];
        assert!(check_raise_safe(&nodes, 2).is_ok());
        nodes[0].log_server_status = LogServerStatus::StartingUp.into();
        assert!(
            check_raise_safe(&nodes, 2)
                .unwrap_err()
                .contains("StartingUp")
        );
        nodes[0].log_server_status = LogServerStatus::Ready.into();
        nodes[2].status = NodeStatus::StartingUp.into();
        assert!(
            check_raise_safe(&nodes, 2)
                .unwrap_err()
                .contains("restate-2")
        );
    }
}
