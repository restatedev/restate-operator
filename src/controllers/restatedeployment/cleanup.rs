//! Policy decisions shared by the ReplicaSet and Knative cleanup reconcilers: what
//! Restate still needs a registered deployment for, how we ask it, how long we keep a
//! drained version around, and the drain deadline that records it.

use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use kube::api::{Api, Patch, PatchParams};
use kube::{Resource, ResourceExt};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tracing::{debug, info};

use crate::Result;
use crate::controllers::restatedeployment::registration::Overwrite;
use crate::controllers::restatedeployment::retry::{admin_retry_after, backoff, jitter};

use crate::resources::restatedeployments::{DeletePolicy, OnTimeout, RestateDeployment};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CleanupMode {
    Rollout,
    Deleting,
    /// Deleting without waiting: `deletePolicy: force`, or a drain with
    /// `onTimeout: force` whose timeout has run out.
    ForceDeleting,
}

impl CleanupMode {
    pub(crate) fn for_rsd(rsd: &RestateDeployment) -> Self {
        if rsd.metadata.deletion_timestamp.is_none() {
            return Self::Rollout;
        }

        match rsd.spec.restate.delete_policy() {
            DeletePolicy::Force => Self::ForceDeleting,
            DeletePolicy::Drain => match rsd.spec.restate.drain_on_timeout() {
                OnTimeout::Hold => Self::Deleting,
                OnTimeout::Force => match drain_deadline(rsd) {
                    Some(deadline) if deadline <= chrono::Utc::now() => Self::ForceDeleting,
                    _ => Self::Deleting,
                },
            },
        }
    }

    pub(crate) fn is_deleting(self) -> bool {
        !matches!(self, Self::Rollout)
    }

    /// Whether a version is due for removal the moment it stops being needed, rather
    /// than after `drainDelaySeconds`.
    pub(crate) fn skips_drain_delay(self) -> bool {
        matches!(self, Self::ForceDeleting)
    }

    /// Whether the usage query has to attribute unpinned invocations. Only a drain
    /// blocks on them; see [`deployment_usage_query`].
    fn needs_unpinned_count(self) -> bool {
        matches!(self, Self::Deleting)
    }
}

/// When a drain stops waiting: under `onTimeout: force` it force-deregisters, under
/// `onTimeout: hold` it keeps waiting but reports itself overdue.
pub(crate) fn drain_deadline(rsd: &RestateDeployment) -> Option<chrono::DateTime<chrono::Utc>> {
    let deleted_at = rsd.metadata.deletion_timestamp.as_ref()?;
    deleted_at.0.checked_add_signed(chrono::TimeDelta::seconds(
        rsd.spec.restate.drain_timeout_seconds(),
    ))
}

/// What Restate believes about one registered deployment. Kept as separate facts
/// because cleanup weighs them differently during a rollout and during a deletion.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DeploymentUsage {
    /// At least one service still points here.
    pub latest_for_service: bool,
    /// Unfinished invocations already bound to this deployment.
    pub pinned_invocations: u64,
    /// Unfinished invocations not yet bound to any deployment, but expected to run on this
    /// one: through a deployment affinity, or because it serves their service.
    pub unpinned_invocations: u64,
}

pub(crate) type DeploymentUsageMap = HashMap<String, DeploymentUsage>;

impl DeploymentUsage {
    /// Keep whichever value argues more strongly for holding on to the deployment.
    pub(crate) fn merge(&mut self, other: Self) {
        self.latest_for_service |= other.latest_for_service;
        self.pinned_invocations = self.pinned_invocations.max(other.pinned_invocations);
        self.unpinned_invocations = self.unpinned_invocations.max(other.unpinned_invocations);
    }

    /// Work that would be stranded by removing this deployment. Unlike being a service's
    /// endpoint, this falls to zero on its own, so it is safe to wait on.
    pub(crate) fn in_flight_invocations(&self) -> u64 {
        self.pinned_invocations + self.unpinned_invocations
    }

    /// Whether Restate still needs this deployment.
    pub(crate) fn is_active(&self, mode: CleanupMode) -> bool {
        match mode {
            CleanupMode::ForceDeleting => false,
            CleanupMode::Deleting => self.in_flight_invocations() > 0,
            CleanupMode::Rollout => self.latest_for_service || self.in_flight_invocations() > 0,
        }
    }
}

/// Counts 1 if the Restate server records deployment affinities, 0 if it predates them. It
/// only reads schema metadata, so it is cheap next to [`deployment_usage_query`].
///
/// This asks for the column rather than the server version because the same version is
/// reported by servers with and without it.
pub(crate) const AFFINITY_SUPPORT_QUERY: &str = "SELECT COUNT(*) AS n \
     FROM information_schema.columns \
     WHERE table_name = 'sys_invocation_status' AND column_name = 'affinity_deployment_id'";

/// The one row of [`AFFINITY_SUPPORT_QUERY`].
#[derive(Debug, Deserialize)]
pub(crate) struct CountRow {
    pub n: i64,
}

/// What Restate's `/query` endpoint returns.
#[derive(Debug, Deserialize)]
pub(crate) struct QueryRows<T> {
    pub rows: Vec<T>,
}

/// Whether the answer to [`AFFINITY_SUPPORT_QUERY`] says affinities are recorded.
pub(crate) fn supports_affinity(answer: &QueryRows<CountRow>) -> bool {
    answer.rows.iter().any(|row| row.n > 0)
}

/// The Restate SQL behind [`DeploymentUsageMap`]: one row per registered deployment.
///
/// An invocation needs the deployment it is pinned to or, until it is pinned, the one it has
/// an affinity to. The affinity stays set after pinning, so the pinned deployment goes first
/// and each invocation is counted once. Both come out of the same single scan of
/// `sys_invocation_status`. `has_affinity` is false for servers without the affinity columns,
/// where naming them would fail the query; see [`AFFINITY_SUPPORT_QUERY`].
///
/// Attributing the unpinned invocations without an affinity is the expensive half. It needs
/// `target_service_name`, which is nested inside the encoded
/// invocation target and so costs a decode per scanned row, plus a join against
/// `sys_service` — on top of a second pass over `sys_invocation_status` across every
/// partition. Only a drain needs the answer -- a force deletion blocks on nothing, and
/// this work is attributed through
/// `sys_service.deployment_id`, the same column that sets `latest_for_service`, so during a
/// rollout a non-zero count could only ever name a deployment that flag is already holding.
/// The rollout query therefore doesn't ask.
///
/// A `preferred` affinity falls back to the service's latest deployment when the preferred
/// one can't run the handler, which SQL can't tell. A drain therefore counts such an
/// invocation for both deployments, so that neither is removed from under it. A `required`
/// one never falls back.
///
/// DataFusion does fold a shared query guarded by `WHERE 1 = 0` down to the same plan
/// (checked with `EXPLAIN` against Restate 1.7.2 — the `unpinned` scan disappears
/// entirely), but building the two strings here says what we mean rather than leaving the
/// cost of the reconcile path resting on an optimiser pass across server versions we don't
/// pin.
pub(crate) fn deployment_usage_query(mode: CleanupMode, has_affinity: bool) -> String {
    let (needed_deployment, runs_on_latest) = if has_affinity {
        (
            "COALESCE(pinned_deployment_id, affinity_deployment_id)",
            r#"
                  AND (i.affinity_deployment_id IS NULL
                       OR (i.affinity_policy = 'preferred'
                           AND i.affinity_deployment_id != s.deployment_id))"#,
        )
    } else {
        ("pinned_deployment_id", "")
    };

    let (unpinned_cte, unpinned_count, unpinned_join) = if mode.needs_unpinned_count() {
        (
            format!(
                r#",
            unpinned AS (
                SELECT s.deployment_id AS id, COUNT(*) AS n
                FROM sys_invocation_status i
                JOIN sys_service s ON s.name = i.target_service_name
                WHERE i.pinned_deployment_id IS NULL
                  AND i.status != 'completed'{runs_on_latest}
                GROUP BY s.deployment_id
            )"#
            ),
            " + COALESCE(u.n, 0)",
            "\n            LEFT JOIN unpinned u ON d.id = u.id",
        )
    } else {
        (String::new(), "", "")
    };

    // The counts are LEFT JOINed onto `sys_deployment` so that a deployment with no
    // matching row still appears; COALESCE turns that missing row back into a zero count
    // rather than a NULL the row struct can't hold.
    format!(
        r#"
            WITH latest AS (
                SELECT DISTINCT deployment_id AS id
                FROM sys_service
                WHERE deployment_id IS NOT NULL
            ),
            needed AS (
                SELECT {needed_deployment} AS id,
                       COUNT(pinned_deployment_id) AS pinned,
                       COUNT(*) - COUNT(pinned_deployment_id) AS affine
                FROM sys_invocation_status
                WHERE {needed_deployment} IS NOT NULL AND status != 'completed'
                GROUP BY {needed_deployment}
            ){unpinned_cte}
            SELECT d.id AS deployment_id,
                   l.id IS NOT NULL AS latest_for_service,
                   COALESCE(n.pinned, 0) AS pinned_invocations,
                   COALESCE(n.affine, 0){unpinned_count} AS unpinned_invocations
            FROM sys_deployment d
            LEFT JOIN latest l ON d.id = l.id
            LEFT JOIN needed n ON d.id = n.id{unpinned_join}
        "#
    )
}

/// One row of [`deployment_usage_query`], as Restate's `/query` endpoint returns it.
#[derive(Debug, Deserialize)]
pub(crate) struct DeploymentUsageRow {
    pub deployment_id: String,
    pub latest_for_service: bool,
    // DataFusion counts are signed; the domain isn't, so these are clamped on the way in.
    pub pinned_invocations: i64,
    pub unpinned_invocations: i64,
}

pub(crate) type DeploymentUsageRows = QueryRows<DeploymentUsageRow>;

impl DeploymentUsageRows {
    pub(crate) fn into_map(self) -> DeploymentUsageMap {
        let mut usage_by_deployment: DeploymentUsageMap = HashMap::with_capacity(self.rows.len());

        for row in self.rows {
            let usage = DeploymentUsage {
                latest_for_service: row.latest_for_service,
                pinned_invocations: row.pinned_invocations.max(0) as u64,
                unpinned_invocations: row.unpinned_invocations.max(0) as u64,
            };

            usage_by_deployment
                .entry(row.deployment_id)
                // two rows for one deployment id shouldnt happen: `latest` is DISTINCT,
                // `needed`/`unpinned` are grouped, sys_deployment holds one row per id, and
                // all three are LEFT JOINed. we take the most conservative view of each
                // fact if a future query shape ever does produce duplicates.
                .and_modify(|existing| existing.merge(usage))
                .or_insert(usage);
        }

        usage_by_deployment
    }
}

/// How long to wait before re-checking a deletion that in-flight invocations are holding.
///
/// Every retry re-runs [`deployment_usage_query`] in its deleting flavour, so a deletion
/// parked behind a scheduled invocation days out would otherwise pay that query's two
/// all-partition scans every 30 seconds for as long as it waits. Most drains finish in the
/// first minutes, so poll at the floor early and stretch towards a cap the longer the wait
/// has already run.
/// The backoff is capped by `until_deadline` where there is one, so a drain that has
/// already settled on the ceiling doesn't sleep through its own timeout.
pub(crate) fn blocked_deletion_requeue(
    blocked_for: Duration,
    until_deadline: Option<Duration>,
) -> Duration {
    let interval = backoff(blocked_for);

    match until_deadline {
        Some(until_deadline) => interval.min(until_deadline.max(Duration::from_secs(1))),
        None => interval,
    }
}

/// What one pass of cleanup did and did not manage to remove.
#[derive(Debug, Default)]
pub(crate) struct CleanupOutcome {
    /// Versions Restate still needs, which cleanup therefore left alone.
    pub blocking: Vec<BlockingVersion>,
    /// When the soonest drained-but-not-yet-due version comes up for removal (or the short
    /// active-drain poll interval when blocking versions exist).
    pub next_removal: Option<chrono::DateTime<chrono::Utc>>,
    /// Soonest prompt re-check for a registered version omitted from `/query`. Kept separate
    /// from `next_removal` so `DeploymentNotReady` can honor unlisted re-checks without
    /// tightening stuck rollouts from 60s down to the 10s active-blocking poll.
    pub unlisted_recheck: Option<chrono::DateTime<chrono::Utc>>,
    /// Versions torn down while invocations were still in flight. Only a force deletion
    /// produces these.
    pub abandoned: Vec<BlockingVersion>,
    /// A teardown deferred because `/query` omitted a registered version whose absence is not
    /// yet confirmed: the message and the soonest re-check. The rest of the outcome is still
    /// complete, so deletion can report the versions that block it while the hold lasts.
    pub held: Option<(String, Duration)>,
}

impl CleanupOutcome {
    /// The outcome, or the `StaleDeploymentUsage` error of its held teardown.
    pub(crate) fn held_as_error(self) -> Result<Self> {
        match self.held {
            Some((message, requeue_after)) => Err(crate::Error::StaleDeploymentUsage {
                message,
                requeue_after,
                identity_changed: false,
            }),
            None => Ok(self),
        }
    }
}

/// A version that cleanup could not remove because Restate still needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockingVersion {
    /// The ReplicaSet or Configuration name.
    pub name: String,
    /// The Restate deployment it is registered as.
    pub deployment_id: Option<String>,
    pub usage: DeploymentUsage,
}

/// Render blocking versions for the `DeploymentInUse` error, so a stuck deletion says
/// which version is holding it and what kind of work to go looking for.
pub(crate) fn describe_blocking_versions(blocking: &[BlockingVersion]) -> String {
    blocking
        .iter()
        .map(|BlockingVersion { name, usage, .. }| {
            format!(
                "{name} ({} pinned, {} unpinned invocations)",
                usage.pinned_invocations, usage.unpinned_invocations
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Render the versions a force deletion tore down with work still in flight.
///
/// The query a force deletion runs only attributes unpinned work that has a deployment
/// affinity -- so without any, the count is labelled "pinned" rather than "unfinished", which
/// would read as a total it isn't. A pass whose `onTimeout: force` deadline expired after the
/// query ran has the whole unpinned count, and reports it.
pub(crate) fn describe_abandoned_versions(abandoned: &[BlockingVersion]) -> String {
    abandoned
        .iter()
        .map(|BlockingVersion { name, usage, .. }| {
            if usage.unpinned_invocations > 0 {
                format!(
                    "{name} ({} pinned, {} unpinned invocations)",
                    usage.pinned_invocations, usage.unpinned_invocations
                )
            } else {
                format!("{name} ({} pinned invocations)", usage.pinned_invocations)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether a drained, zero-scaled version should be kept for rollback.
pub(crate) fn retain_for_rollback(
    mode: CleanupMode,
    historic_count: i32,
    revision_history_limit: i32,
) -> bool {
    !mode.is_deleting() && historic_count < revision_history_limit
}

/// Minimum drain delay (in seconds) applied when scheduling removal of a registered version
/// that Restate's `/query` answer omitted. Leaves the default `drainDelaySeconds` (300s)
/// unchanged while ensuring `drainDelaySeconds: 0` cannot schedule and scale down a version
/// inside the same node-startup window (restate#6063).
pub(crate) const MIN_UNLISTED_DRAIN_DELAY_SECONDS: i64 = 30;

/// Base requeue interval for the initial prompt retries after a stale usage answer.
pub(crate) const STALE_USAGE_REQUEUE_BASE: Duration = Duration::from_secs(10);

/// How long persistent stale responses stay on the prompt 10s cadence before backing off
/// onto the admin retry curve (30s..300s) to bound cluster query load.
pub(crate) const STALE_USAGE_BACKOFF_AFTER: Duration = Duration::from_secs(30);

/// Bounds for re-checking an unlisted registered version while waiting out its drain delay.
const UNLISTED_RECHECK_MIN: Duration = Duration::from_secs(15);
const UNLISTED_RECHECK_MAX: Duration = Duration::from_secs(300);

/// Minimum elapsed time across distinct `/query` responses before allowing destructive
/// teardown of an unlisted registered version whose drain deadline has already passed.
pub(crate) const MISSING_CONFIRM_MIN: Duration = Duration::from_secs(10);

/// Maximum age of a missing-deployment observation before it expires. Exceeds both the
/// 5-minute admin retry ceiling and the 120-second HTTP timeout so a flapping genuinely-empty
/// cluster still confirms, while an older unrelated restart cannot confirm a later incident.
pub(crate) const MISSING_CONFIRM_MAX: Duration = Duration::from_secs(600);

/// Minimum interval between amortized expiry sweeps in [`AbsenceTracker`].
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

static NEXT_QUERY_ID: AtomicU64 = AtomicU64::new(1);

/// When to next re-check a registered version that `/query` omitted while its drain deadline
/// is still ahead.
///
/// The first re-check runs promptly (~15–18s) so a transient absence clears its
/// `remove-version-at` annotation quickly. Subsequent checks halve the remaining wait
/// (clamped to `[15s, 300s]` with jitter) so long drains poll at most ~every 5 minutes.
pub(crate) fn unlisted_recheck_at(
    now: chrono::DateTime<chrono::Utc>,
    remove_at: chrono::DateTime<chrono::Utc>,
    just_scheduled: bool,
) -> chrono::DateTime<chrono::Utc> {
    let Ok(remaining) = (remove_at - now).to_std() else {
        return remove_at;
    };
    let base = if just_scheduled {
        UNLISTED_RECHECK_MIN
    } else {
        (remaining / 2).clamp(UNLISTED_RECHECK_MIN, UNLISTED_RECHECK_MAX)
    };
    let delay = jitter(base).min(remaining);
    let delta = chrono::TimeDelta::from_std(delay).unwrap_or_else(|_| remove_at - now);
    now.checked_add_signed(delta)
        .unwrap_or(remove_at)
        .min(remove_at)
}

/// Result of querying Restate's `/query` usage endpoint, tagged with a monotonically unique
/// `query_id` so one snapshot can never satisfy its own multi-pass absence confirmation.
#[derive(Debug, Clone)]
pub(crate) struct DeploymentUsageSnapshot {
    pub map: DeploymentUsageMap,
    pub query_id: u64,
}

impl DeploymentUsageSnapshot {
    pub(crate) fn from_map(map: DeploymentUsageMap) -> Self {
        Self {
            map,
            query_id: NEXT_QUERY_ID.fetch_add(1, Ordering::Relaxed),
        }
    }
}

/// Whether a deployment id's absence from `/query` has been confirmed across distinct
/// snapshots over [`MISSING_CONFIRM_MIN`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AbsenceConfirmation {
    Hold { requeue_after: Duration },
    Confirmed,
}

#[derive(Debug, Clone, Copy)]
struct FirstMissing {
    observed_at: Instant,
    query_id: u64,
}

#[derive(Debug, Clone, Copy)]
struct StaleBackoff {
    first_seen: Instant,
    last_seen: Instant,
}

#[derive(Default)]
struct AbsenceTrackerState {
    /// Per `rsd_uid`, maps omitted `deployment_id` -> when/which query first saw it absent.
    missing_by_uid: HashMap<String, HashMap<String, FirstMissing>>,
    /// Per `rsd_uid`, when consecutive stale-usage holds began and last fired (for bounded backoff).
    stale_since_by_uid: HashMap<String, StaleBackoff>,
    last_sweep: Option<Instant>,
}

/// Per-`RestateDeployment` confirmation and stale-backoff tracker.
///
/// Tracks omitted deployment ids across distinct `/query` snapshots (handling both empty and
/// partial stale answers) and bounds retry load if Restate stays stale for an extended time.
/// Cleared on healthy reconciles, fast-path hits, stale-registration proofs, and deletion
/// completion.
#[derive(Default)]
pub(crate) struct AbsenceTracker {
    state: Mutex<AbsenceTrackerState>,
}

impl AbsenceTracker {
    /// Clear all missing-deployment observations for `rsd_uid` (for example when registration
    /// proves a snapshot was stale, or on a healthy fast-path hit). Leaves `stale_since`
    /// untouched so persistent stale-registration retries still back off.
    pub(crate) fn clear_missing(&self, rsd_uid: &str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.missing_by_uid.remove(rsd_uid);
    }

    /// Clear missing observations for every deployment id present in `deployments`.
    /// Called once per snapshot before the cleanup loop so an early `StaleDeploymentUsage`
    /// return on one version cannot prevent clearing later versions that were present.
    pub(crate) fn clear_present_in(&self, rsd_uid: &str, deployments: &DeploymentUsageMap) {
        if deployments.is_empty() {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entries) = state.missing_by_uid.get_mut(rsd_uid) {
            entries.retain(|id, _| !deployments.contains_key(id));
            if entries.is_empty() {
                state.missing_by_uid.remove(rsd_uid);
            }
        }
    }

    /// Clear the persistent-stale backoff timer on a healthy reconcile.
    pub(crate) fn clear_stale(&self, rsd_uid: &str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.stale_since_by_uid.remove(rsd_uid);
    }

    /// Clear all state for `rsd_uid` (used when deletion finishes or on a healthy fast path).
    pub(crate) fn clear_all(&self, rsd_uid: &str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.missing_by_uid.remove(rsd_uid);
        state.stale_since_by_uid.remove(rsd_uid);
    }

    /// Record a stale-usage retry for `rsd_uid` and return `(requeue_after, persisted)`.
    ///
    /// Prompt (~10–12s, `persisted = false`) for brief restarts (< [`STALE_USAGE_BACKOFF_AFTER`]),
    /// transitioning onto `admin_retry_after` (30s..300s, `persisted = true`) once staleness
    /// persists so large clusters do not hammer `/query` indefinitely and `confirm_latest` can
    /// escalate a genuinely missing service to `NotLatest`.
    pub(crate) fn stale_requeue_after(&self, rsd_uid: &str, now: Instant) -> (Duration, bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::maybe_sweep(&mut state, now);

        let entry = state
            .stale_since_by_uid
            .entry(rsd_uid.to_owned())
            .and_modify(|entry| entry.last_seen = now)
            .or_insert(StaleBackoff {
                first_seen: now,
                last_seen: now,
            });
        let stale_for = now.saturating_duration_since(entry.first_seen);

        if stale_for < STALE_USAGE_BACKOFF_AFTER {
            (jitter(STALE_USAGE_REQUEUE_BASE), false)
        } else {
            (admin_retry_after(stale_for), true)
        }
    }

    /// Observe that `deployment_id` was absent from query `query_id` at `now`.
    ///
    /// Confirmation requires a **different** `query_id` at least [`MISSING_CONFIRM_MIN`]
    /// later (and within [`MISSING_CONFIRM_MAX`]), so a single slow reconcile pass can never
    /// confirm its own snapshot.
    pub(crate) fn observe_missing(
        &self,
        rsd_uid: &str,
        deployment_id: &str,
        query_id: u64,
        now: Instant,
    ) -> AbsenceConfirmation {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::maybe_sweep(&mut state, now);

        let entries = state.missing_by_uid.entry(rsd_uid.to_owned()).or_default();
        match entries.get(deployment_id).copied() {
            Some(first)
                if now.saturating_duration_since(first.observed_at) <= MISSING_CONFIRM_MAX =>
            {
                if first.query_id == query_id {
                    return AbsenceConfirmation::Hold {
                        requeue_after: jitter(MISSING_CONFIRM_MIN),
                    };
                }
                let elapsed = now.saturating_duration_since(first.observed_at);
                if elapsed < MISSING_CONFIRM_MIN {
                    let remaining = (MISSING_CONFIRM_MIN - elapsed).max(Duration::from_secs(1));
                    AbsenceConfirmation::Hold {
                        requeue_after: jitter(remaining),
                    }
                } else {
                    AbsenceConfirmation::Confirmed
                }
            }
            _ => {
                entries.insert(
                    deployment_id.to_owned(),
                    FirstMissing {
                        observed_at: now,
                        query_id,
                    },
                );
                AbsenceConfirmation::Hold {
                    requeue_after: jitter(MISSING_CONFIRM_MIN),
                }
            }
        }
    }

    fn maybe_sweep(state: &mut AbsenceTrackerState, now: Instant) {
        if state
            .last_sweep
            .is_some_and(|last| now.saturating_duration_since(last) < SWEEP_INTERVAL)
        {
            return;
        }
        state.last_sweep = Some(now);
        state.missing_by_uid.retain(|_, entries| {
            entries.retain(|_, first| {
                now.saturating_duration_since(first.observed_at) <= MISSING_CONFIRM_MAX
            });
            !entries.is_empty()
        });
        state.stale_since_by_uid.retain(|_, entry| {
            now.saturating_duration_since(entry.last_seen) <= MISSING_CONFIRM_MAX
        });
    }
}

/// Whether registering the current version proved that the `/query` usage map was stale.
///
/// Registration goes through Restate's metadata store: returning the same deployment id we
/// already had recorded, or returning HTTP 200 (`Unchanged`) on a non-overwriting request,
/// both prove Restate held that deployment before the call. If the `/query` map omitted it,
/// the `/query` answer came from a stale schema (e.g. a restarting node, restate#6063).
pub(super) fn answer_was_stale(
    recorded_id: Option<&str>,
    registered_id: &str,
    already_existed: bool,
    overwrite: Overwrite,
    deployments: &DeploymentUsageMap,
) -> bool {
    !deployments.contains_key(registered_id)
        && (recorded_id == Some(registered_id) || (already_existed && overwrite == Overwrite::No))
}

/// Shared cleanup decision for a single old version (ReplicaSet or Knative Configuration).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VersionCleanupDecision {
    /// Restate still needs this version: keep it running and drop any removal deadline.
    Keep(DeploymentUsage),
    /// Nothing needs it and no deadline is stamped: stamp `remove-version-at` for
    /// `delay_seconds` from now. `unlisted` is true when Restate's answer omitted its id.
    Schedule { delay_seconds: i64, unlisted: bool },
    /// Deadline is already stamped and still ahead.
    Wait {
        remove_at: chrono::DateTime<chrono::Utc>,
        unlisted: bool,
    },
    /// Ready to scale down / retain for rollback / delete.
    /// `deregister` is true when Restate should receive `DELETE /deployments/{id}?force=true`.
    TearDown {
        deregister: bool,
        usage: Option<DeploymentUsage>,
    },
}

/// Decide what cleanup should do with one owned version.
///
/// Unlike v3.2/v3.3, a registered version (`recorded_id.is_some()`) omitted from `/query` no
/// longer bypasses `drainDelaySeconds`: it enters the normal `Schedule -> Wait -> TearDown`
/// lifecycle with at least [`MIN_UNLISTED_DRAIN_DELAY_SECONDS`]. Only never-registered
/// versions (`recorded_id.is_none()`) and `ForceDeleting` tear down immediately. In
/// `ForceDeleting`, any version with a recorded id is always deregistered from Restate (404
/// is ignored) so a stale empty `/query` cannot leak registrations.
pub(crate) fn plan_version_cleanup(
    recorded_id: Option<&str>,
    usage: Option<DeploymentUsage>,
    remove_at: Option<chrono::DateTime<chrono::Utc>>,
    mode: CleanupMode,
    drain_delay_seconds: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> VersionCleanupDecision {
    if mode.skips_drain_delay() {
        return VersionCleanupDecision::TearDown {
            deregister: recorded_id.is_some(),
            usage,
        };
    }

    if let Some(usage) = usage.filter(|u| u.is_active(mode)) {
        return VersionCleanupDecision::Keep(usage);
    }

    if recorded_id.is_none() {
        return VersionCleanupDecision::TearDown {
            deregister: false,
            usage: None,
        };
    }

    let unlisted = usage.is_none();
    match remove_at {
        Some(remove_at) if remove_at < now => VersionCleanupDecision::TearDown {
            deregister: !unlisted,
            usage,
        },
        Some(remove_at) => VersionCleanupDecision::Wait {
            remove_at,
            unlisted,
        },
        None => VersionCleanupDecision::Schedule {
            delay_seconds: if unlisted {
                drain_delay_seconds.max(MIN_UNLISTED_DRAIN_DELAY_SECONDS)
            } else {
                drain_delay_seconds
            },
            unlisted,
        },
    }
}

/// When a superseded version may be torn down.
pub(crate) const RESTATE_REMOVE_VERSION_AT_ANNOTATION: &str = "restate.dev/remove-version-at";

/// Every write to the deadline goes out under this one manager.
const REMOVE_VERSION_AT_FIELD_MANAGER: &str = "restate-operator/remove-version-at";

fn stamp_patch<K>(
    remove_at: chrono::DateTime<chrono::Utc>,
) -> (PatchParams, Patch<serde_json::Value>)
where
    K: Resource<DynamicType = ()>,
{
    let patch = json!({
        "apiVersion": K::api_version(&()),
        "kind": K::kind(&()),
        "metadata": { "annotations": {
            RESTATE_REMOVE_VERSION_AT_ANNOTATION: remove_at.to_rfc3339(),
        } },
    });

    (
        PatchParams::apply(REMOVE_VERSION_AT_FIELD_MANAGER).force(),
        Patch::Apply(patch),
    )
}

/// Giving up the claim is what removes the annotation; setting it to `null` leaves an
/// empty string behind. Only a deadline this manager owns can go this way, so a hand-set
/// one survives.
fn clear_patch<K>() -> (PatchParams, Patch<serde_json::Value>)
where
    K: Resource<DynamicType = ()>,
{
    let patch = json!({
        "apiVersion": K::api_version(&()),
        "kind": K::kind(&()),
        "metadata": { "annotations": {} },
    });

    (
        PatchParams::apply(REMOVE_VERSION_AT_FIELD_MANAGER).force(),
        Patch::Apply(patch),
    )
}

pub(crate) async fn schedule_version_removal<K>(
    api: &Api<K>,
    namespace: &str,
    name: &str,
    drain_delay_seconds: i64,
) -> Result<chrono::DateTime<chrono::Utc>>
where
    K: Resource<DynamicType = ()> + Clone + DeserializeOwned + Debug,
{
    let remove_at = chrono::Utc::now()
        .checked_add_signed(chrono::TimeDelta::seconds(drain_delay_seconds))
        .expect("remove_version_at in bounds");

    info!(
        kind = %K::kind(&()),
        version = %name,
        namespace = %namespace,
        drain_delay_seconds,
        remove_at = %remove_at.to_rfc3339(),
        "Scheduling removal of old version (after drain delay)"
    );

    let (params, patch) = stamp_patch::<K>(remove_at);
    api.patch_metadata(name, &params, &patch).await?;

    Ok(remove_at)
}

/// For a version that is staying. A leftover deadline would tear it down with no drain
/// delay the next time it is superseded. No API call if nothing is scheduled.
pub(crate) async fn unschedule_version_removal<K>(api: &Api<K>, version: &K) -> Result<()>
where
    K: Resource<DynamicType = ()> + Clone + DeserializeOwned + Debug,
{
    if !version
        .annotations()
        .contains_key(RESTATE_REMOVE_VERSION_AT_ANNOTATION)
    {
        return Ok(());
    }

    let name = version.name_any();
    debug!(
        kind = %K::kind(&()),
        version = %name,
        namespace = %version.namespace().unwrap_or_default(),
        "Unscheduling removal of version that is staying"
    );

    let (params, patch) = clear_patch::<K>();
    api.patch_metadata(&name, &params, &patch).await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::knative::Configuration;
    use k8s_openapi::api::apps::v1::ReplicaSet;

    /// Both deployment modes write the same annotation under the same field manager.
    #[test]
    fn the_deadline_is_stamped_and_cleared_under_one_field_manager() {
        let remove_at = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")
            .expect("test deadline parses")
            .to_utc();

        let (params, patch) = stamp_patch::<ReplicaSet>(remove_at);
        assert_eq!(
            params.field_manager.as_deref(),
            Some("restate-operator/remove-version-at"),
        );
        assert_eq!(
            patch,
            Patch::Apply(json!({
                "apiVersion": "apps/v1",
                "kind": "ReplicaSet",
                "metadata": { "annotations": {
                    "restate.dev/remove-version-at": "2026-01-01T00:00:00+00:00",
                } },
            })),
        );

        assert_eq!(
            stamp_patch::<Configuration>(remove_at).1,
            Patch::Apply(json!({
                "apiVersion": "serving.knative.dev/v1",
                "kind": "Configuration",
                "metadata": { "annotations": {
                    "restate.dev/remove-version-at": "2026-01-01T00:00:00+00:00",
                } },
            })),
        );

        let (params, patch) = clear_patch::<ReplicaSet>();
        assert_eq!(
            params.field_manager.as_deref(),
            Some("restate-operator/remove-version-at"),
        );
        assert_eq!(
            patch,
            Patch::Apply(json!({
                "apiVersion": "apps/v1",
                "kind": "ReplicaSet",
                "metadata": { "annotations": {} },
            })),
        );

        assert_eq!(
            clear_patch::<Configuration>().1,
            Patch::Apply(json!({
                "apiVersion": "serving.knative.dev/v1",
                "kind": "Configuration",
                "metadata": { "annotations": {} },
            })),
        );
    }

    /// Stamp, clear, stamp again, as a rollback does it. Only a real apiserver can say
    /// whether the clear removes the annotation and the next stamp lands.
    ///
    /// Creates and deletes the namespace `restate-operator-drain-deadline` in the current
    /// kube context.
    ///
    ///     cargo test --lib -- --ignored the_cleared_deadline
    mod live {
        use super::*;
        use k8s_openapi::api::apps::v1::ReplicaSet;
        use k8s_openapi::api::core::v1::Namespace;
        use kube::Client;
        use kube::api::{DeleteParams, PostParams};

        const NAMESPACE: &str = "restate-operator-drain-deadline";
        const VERSION: &str = "greeter-abc123";

        /// The deadline annotation, and every manager claiming it.
        async fn deadline(rs_api: &Api<ReplicaSet>) -> (Option<String>, Vec<String>) {
            let rs = rs_api
                .get(VERSION)
                .await
                .expect("the ReplicaSet is readable");

            let claimants = rs
                .managed_fields()
                .iter()
                .filter(|entry| {
                    let claimed = serde_json::to_string(&entry.fields_v1).unwrap_or_default();
                    claimed.contains(RESTATE_REMOVE_VERSION_AT_ANNOTATION)
                })
                .map(|entry| entry.manager.clone().unwrap_or_default())
                .collect();

            (
                rs.annotations()
                    .get(RESTATE_REMOVE_VERSION_AT_ANNOTATION)
                    .cloned(),
                claimants,
            )
        }

        #[tokio::test]
        #[ignore = "needs a Kubernetes apiserver; run with --ignored"]
        async fn the_cleared_deadline_can_be_stamped_again() {
            let client = Client::try_default()
                .await
                .expect("a kube context to run against");

            let ns_api: Api<Namespace> = Api::all(client.clone());
            let _ = ns_api
                .create(
                    &PostParams::default(),
                    &serde_json::from_value(json!({
                        "apiVersion": "v1",
                        "kind": "Namespace",
                        "metadata": { "name": NAMESPACE },
                    }))
                    .expect("the scratch namespace deserializes"),
                )
                .await;

            let rs_api: Api<ReplicaSet> = Api::namespaced(client, NAMESPACE);
            let _ = rs_api.delete(VERSION, &DeleteParams::default()).await;

            // as the operator creates it
            rs_api
                .create(
                    &PostParams {
                        dry_run: false,
                        field_manager: Some("restate-operator".to_owned()),
                    },
                    &serde_json::from_value(json!({
                        "apiVersion": "apps/v1",
                        "kind": "ReplicaSet",
                        "metadata": {
                            "name": VERSION,
                            "annotations": { "restate.dev/pod-template": "{}" },
                        },
                        "spec": {
                            "replicas": 0,
                            "selector": { "matchLabels": { "pod-template-hash": "abc123" } },
                            "template": {
                                "metadata": { "labels": { "pod-template-hash": "abc123" } },
                                "spec": { "containers": [
                                    { "name": "app", "image": "registry.k8s.io/pause:3.9" },
                                ] },
                            },
                        },
                    }))
                    .expect("the test ReplicaSet deserializes"),
                )
                .await
                .expect("the ReplicaSet is created");

            let first = schedule_version_removal(&rs_api, NAMESPACE, VERSION, 300)
                .await
                .expect("the deadline is stamped");
            assert_eq!(
                deadline(&rs_api).await,
                (
                    Some(first.to_rfc3339()),
                    vec![REMOVE_VERSION_AT_FIELD_MANAGER.to_owned()],
                ),
            );

            let stamped = rs_api
                .get(VERSION)
                .await
                .expect("the ReplicaSet is readable");
            unschedule_version_removal(&rs_api, &stamped)
                .await
                .expect("the deadline is cleared");
            assert_eq!(
                deadline(&rs_api).await,
                (None, vec![]),
                "the annotation is gone, and nothing is left claiming it",
            );

            let second = schedule_version_removal(&rs_api, NAMESPACE, VERSION, 300)
                .await
                .expect("the cleared deadline is stamped again");
            assert_ne!(second.to_rfc3339(), first.to_rfc3339());
            assert_eq!(
                deadline(&rs_api).await,
                (
                    Some(second.to_rfc3339()),
                    vec![REMOVE_VERSION_AT_FIELD_MANAGER.to_owned()],
                ),
                "the re-stamped deadline landed, under the one manager",
            );

            let no_deadline = rs_api
                .get(VERSION)
                .await
                .expect("the ReplicaSet is readable");
            unschedule_version_removal(&rs_api, &no_deadline)
                .await
                .expect("clearing an unscheduled version is a no-op");

            // a deadline this manager never owned survives the clear
            rs_api
                .patch_metadata(
                    VERSION,
                    &PatchParams::apply("someone-else").force(),
                    &Patch::Apply(json!({
                        "apiVersion": "apps/v1",
                        "kind": "ReplicaSet",
                        "metadata": { "annotations": {
                            RESTATE_REMOVE_VERSION_AT_ANNOTATION: "2026-01-01T00:00:00+00:00",
                        } },
                    })),
                )
                .await
                .expect("the foreign deadline is set");
            let foreign = rs_api
                .get(VERSION)
                .await
                .expect("the ReplicaSet is readable");
            unschedule_version_removal(&rs_api, &foreign)
                .await
                .expect("the clear is applied");
            assert_eq!(
                deadline(&rs_api).await.0,
                Some("2026-01-01T00:00:00+00:00".to_owned()),
                "a deadline this manager never owned survives the clear",
            );

            let _ = ns_api.delete(NAMESPACE, &DeleteParams::default()).await;
        }
    }

    fn blocking(name: &str, usage: DeploymentUsage) -> BlockingVersion {
        BlockingVersion {
            name: name.into(),
            deployment_id: None,
            usage,
        }
    }

    fn usage(latest: bool, pinned: u64, unpinned: u64) -> DeploymentUsage {
        DeploymentUsage {
            latest_for_service: latest,
            pinned_invocations: pinned,
            unpinned_invocations: unpinned,
        }
    }

    /// `on_timeout` of `None` leaves the drain block off entirely, so the defaults apply.
    fn deleting_rsd(
        policy: &str,
        on_timeout: Option<&str>,
        timeout_seconds: i64,
        deleted_secs_ago: i64,
    ) -> RestateDeployment {
        let spec = serde_json::from_value(serde_json::json!({
            "replicas": 1,
            "revisionHistoryLimit": 10,
            "template": { "metadata": null, "spec": {} },
            "restate": {
                "register": { "url": "http://restate:9070/" },
                "deletePolicy": policy,
                "drain": on_timeout.map(|on_timeout| serde_json::json!({
                    "timeoutSeconds": timeout_seconds,
                    "onTimeout": on_timeout,
                })),
            },
        }))
        .expect("test RestateDeploymentSpec deserializes");

        let mut rsd = RestateDeployment::new("greeter", spec);
        rsd.metadata.deletion_timestamp =
            Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                chrono::Utc::now() - chrono::TimeDelta::seconds(deleted_secs_ago),
            ));
        rsd
    }

    #[test]
    fn force_deletion_waits_for_nothing() {
        for u in [usage(true, 0, 0), usage(true, 3, 9), usage(false, 1, 0)] {
            assert!(!u.is_active(CleanupMode::ForceDeleting));
        }
    }

    #[test]
    fn mode_follows_the_delete_policy() {
        let mut not_deleting = deleting_rsd("force", None, 3600, 0);
        not_deleting.metadata.deletion_timestamp = None;
        assert_eq!(CleanupMode::for_rsd(&not_deleting), CleanupMode::Rollout);

        assert_eq!(
            CleanupMode::for_rsd(&deleting_rsd("force", None, 3600, 0)),
            CleanupMode::ForceDeleting
        );

        // a drain waits past its deadline; only the status changes there
        assert_eq!(
            CleanupMode::for_rsd(&deleting_rsd("drain", Some("hold"), 3600, 0)),
            CleanupMode::Deleting
        );
        assert_eq!(
            CleanupMode::for_rsd(&deleting_rsd("drain", Some("hold"), 3600, 7200)),
            CleanupMode::Deleting
        );

        assert_eq!(
            CleanupMode::for_rsd(&deleting_rsd("drain", Some("force"), 3600, 60)),
            CleanupMode::Deleting
        );
        assert_eq!(
            CleanupMode::for_rsd(&deleting_rsd("drain", Some("force"), 3600, 3601)),
            CleanupMode::ForceDeleting
        );

        // no drain block at all is a `hold`, so it holds however far past the deadline
        // it is -- the one case that must not start forcing by omission
        assert_eq!(
            CleanupMode::for_rsd(&deleting_rsd("drain", None, 3600, 7200)),
            CleanupMode::Deleting
        );
    }

    #[test]
    fn default_delete_policy_is_a_one_hour_drain_that_holds() {
        let mut rsd = deleting_rsd("drain", Some("force"), 3600, 0);
        rsd.spec.restate.delete_policy = None;
        rsd.spec.restate.drain = None;

        assert_eq!(CleanupMode::for_rsd(&rsd), CleanupMode::Deleting);
        assert_eq!(rsd.spec.restate.drain_timeout_seconds(), 3600);
        assert_eq!(rsd.spec.restate.drain_on_timeout(), OnTimeout::Hold);
        assert_eq!(
            drain_deadline(&rsd),
            Some(rsd.metadata.deletion_timestamp.as_ref().unwrap().0 + chrono::TimeDelta::hours(1))
        );
    }

    #[test]
    fn latest_endpoint_is_active_during_rollout_but_not_during_deletion() {
        let u = usage(true, 0, 0);
        assert!(u.is_active(CleanupMode::Rollout));
        assert!(!u.is_active(CleanupMode::Deleting));
    }

    #[test]
    fn pinned_invocations_block_deletion() {
        let u = usage(true, 3, 0);
        assert!(u.is_active(CleanupMode::Rollout));
        assert!(u.is_active(CleanupMode::Deleting));
    }

    #[test]
    fn unpinned_invocations_block_deletion() {
        // a pinned-only count reads paused/queued work as zero and deletes out from under it
        let u = usage(true, 0, 80);
        assert!(u.is_active(CleanupMode::Rollout));
        assert!(u.is_active(CleanupMode::Deleting));
    }

    #[test]
    fn fully_drained_version_is_inactive_either_way() {
        let u = usage(false, 0, 0);
        assert!(!u.is_active(CleanupMode::Rollout));
        assert!(!u.is_active(CleanupMode::Deleting));
    }

    #[test]
    fn superseded_version_with_in_flight_work_stays_active() {
        let u = usage(false, 1, 0);
        assert!(u.is_active(CleanupMode::Rollout));
        assert!(u.is_active(CleanupMode::Deleting));
    }

    #[test]
    fn merge_takes_the_conservative_view() {
        let mut u = usage(false, 1, 0);
        u.merge(usage(true, 0, 5));
        assert_eq!(u, usage(true, 1, 5));
    }

    #[test]
    fn rollback_retention_applies_during_normal_reconcile() {
        assert!(retain_for_rollback(CleanupMode::Rollout, 0, 10));
        assert!(retain_for_rollback(CleanupMode::Rollout, 9, 10));
        assert!(!retain_for_rollback(CleanupMode::Rollout, 10, 10));
    }

    #[test]
    fn rollback_retention_is_disabled_while_deleting() {
        // retaining here would skip the deregistration below it and leak the registration
        assert!(!retain_for_rollback(CleanupMode::Deleting, 0, 10));
        assert!(!retain_for_rollback(CleanupMode::Deleting, 9, 10));
    }

    #[test]
    fn plan_version_cleanup_follows_the_decision_table() {
        let now = chrono::Utc::now();
        let later = now + chrono::TimeDelta::seconds(300);
        let earlier = now - chrono::TimeDelta::seconds(60);
        let drained = usage(false, 0, 0);
        let active = usage(true, 0, 0);

        let cases = [
            (
                "never registered removes immediately without deregistering",
                None,
                None,
                None,
                CleanupMode::Rollout,
                300,
                VersionCleanupDecision::TearDown {
                    deregister: false,
                    usage: None,
                },
            ),
            (
                "active version is kept even with a past deadline",
                Some("dp_v1"),
                Some(active),
                Some(earlier),
                CleanupMode::Rollout,
                300,
                VersionCleanupDecision::Keep(active),
            ),
            (
                "listed drained version schedules with configured drain delay",
                Some("dp_v1"),
                Some(drained),
                None,
                CleanupMode::Rollout,
                0,
                VersionCleanupDecision::Schedule {
                    delay_seconds: 0,
                    unlisted: false,
                },
            ),
            (
                "unlisted registered version schedules with at least the minimum unlisted floor",
                Some("dp_v1"),
                None,
                None,
                CleanupMode::Rollout,
                0,
                VersionCleanupDecision::Schedule {
                    delay_seconds: MIN_UNLISTED_DRAIN_DELAY_SECONDS,
                    unlisted: true,
                },
            ),
            (
                "unlisted registered version keeps a larger configured drain delay",
                Some("dp_v1"),
                None,
                None,
                CleanupMode::Rollout,
                300,
                VersionCleanupDecision::Schedule {
                    delay_seconds: 300,
                    unlisted: true,
                },
            ),
            (
                "unlisted registered version waits until its deadline",
                Some("dp_v1"),
                None,
                Some(later),
                CleanupMode::Rollout,
                300,
                VersionCleanupDecision::Wait {
                    remove_at: later,
                    unlisted: true,
                },
            ),
            (
                "unlisted registered version tears down after deadline without deregistering",
                Some("dp_v1"),
                None,
                Some(earlier),
                CleanupMode::Rollout,
                300,
                VersionCleanupDecision::TearDown {
                    deregister: false,
                    usage: None,
                },
            ),
            (
                "listed drained version tears down after deadline with deregistration",
                Some("dp_v1"),
                Some(drained),
                Some(earlier),
                CleanupMode::Rollout,
                300,
                VersionCleanupDecision::TearDown {
                    deregister: true,
                    usage: Some(drained),
                },
            ),
            (
                "force deletion still deregisters a recorded id even when omitted from /query",
                Some("dp_v1"),
                None,
                Some(later),
                CleanupMode::ForceDeleting,
                300,
                VersionCleanupDecision::TearDown {
                    deregister: true,
                    usage: None,
                },
            ),
            (
                "force deletion does not deregister a never-registered version",
                None,
                None,
                None,
                CleanupMode::ForceDeleting,
                300,
                VersionCleanupDecision::TearDown {
                    deregister: false,
                    usage: None,
                },
            ),
        ];

        for (case, recorded_id, u, remove_at, mode, delay, expected) in cases {
            assert_eq!(
                plan_version_cleanup(recorded_id, u, remove_at, mode, delay, now),
                expected,
                "{case}"
            );
        }
    }

    #[test]
    fn unlisted_recheck_runs_promptly_first_then_backs_off_toward_deadline() {
        let now = chrono::Utc::now();
        let remove_at = now + chrono::TimeDelta::seconds(300);

        let first = unlisted_recheck_at(now, remove_at, true);
        let first_wait = (first - now).to_std().expect("future recheck");
        assert!(
            first_wait >= UNLISTED_RECHECK_MIN && first_wait <= UNLISTED_RECHECK_MIN.mul_f64(1.2),
            "initial re-check should be ~15-18s, got {first_wait:?}"
        );

        let later = unlisted_recheck_at(now, remove_at, false);
        let later_wait = (later - now).to_std().expect("future recheck");
        assert!(
            later_wait >= Duration::from_secs(150) && later_wait <= Duration::from_secs(180),
            "subsequent re-check halves remaining time with jitter, got {later_wait:?}"
        );

        let near_deadline = now + chrono::TimeDelta::seconds(5);
        assert_eq!(
            unlisted_recheck_at(now, near_deadline, true),
            near_deadline,
            "never overshoots remove_at"
        );
    }

    #[test]
    fn absence_tracker_requires_distinct_query_id_and_backs_off_persistent_staleness() {
        let tracker = AbsenceTracker::default();
        let t0 = Instant::now();

        // First observation holds.
        assert!(matches!(
            tracker.observe_missing("uid-1", "dp_a", 1, t0),
            AbsenceConfirmation::Hold { requeue_after }
                if requeue_after >= MISSING_CONFIRM_MIN
        ));
        // The SAME query_id must NEVER confirm itself, even if K8s operations took > 10s.
        assert!(matches!(
            tracker.observe_missing("uid-1", "dp_a", 1, t0 + Duration::from_secs(30)),
            AbsenceConfirmation::Hold { .. }
        ));
        // A distinct query_id before MISSING_CONFIRM_MIN still holds.
        assert!(matches!(
            tracker.observe_missing("uid-1", "dp_a", 2, t0 + Duration::from_secs(4)),
            AbsenceConfirmation::Hold { requeue_after }
                if requeue_after >= Duration::from_secs(6)
        ));
        // A distinct query_id at/after MISSING_CONFIRM_MIN confirms dp_a, while unrelated dp_b
        // still holds on its own first observation.
        assert_eq!(
            tracker.observe_missing("uid-1", "dp_a", 3, t0 + MISSING_CONFIRM_MIN),
            AbsenceConfirmation::Confirmed,
        );
        assert!(matches!(
            tracker.observe_missing("uid-1", "dp_b", 3, t0 + MISSING_CONFIRM_MIN),
            AbsenceConfirmation::Hold { .. }
        ));
        // Stays confirmed across admin backoff delays within MISSING_CONFIRM_MAX.
        assert_eq!(
            tracker.observe_missing("uid-1", "dp_a", 4, t0 + Duration::from_secs(420)),
            AbsenceConfirmation::Confirmed,
        );
        // Seeing dp_a listed again clears only dp_a, forcing re-confirmation if it vanishes later.
        let listed_a = DeploymentUsageMap::from([("dp_a".into(), usage(true, 0, 0))]);
        tracker.clear_present_in("uid-1", &listed_a);
        assert!(matches!(
            tracker.observe_missing("uid-1", "dp_a", 5, t0 + Duration::from_secs(425)),
            AbsenceConfirmation::Hold { .. }
        ));
        // clear_missing (e.g. stale registration proof) invalidates all missing ids for uid-1.
        tracker.clear_missing("uid-1");
        assert!(matches!(
            tracker.observe_missing("uid-1", "dp_b", 6, t0 + Duration::from_secs(430)),
            AbsenceConfirmation::Hold { .. }
        ));
        // An observation older than MISSING_CONFIRM_MAX expires and must re-confirm.
        assert!(matches!(
            tracker.observe_missing(
                "uid-1",
                "dp_b",
                7,
                t0 + Duration::from_secs(430) + MISSING_CONFIRM_MAX + Duration::from_secs(1),
            ),
            AbsenceConfirmation::Hold { .. }
        ));

        // Persistent stale retries start prompt (~10s), reach the 300s ceiling without
        // resetting at 600s, and reset only on a healthy reconcile.
        let (prompt, persisted) = tracker.stale_requeue_after("uid-1", t0);
        assert!(!persisted);
        assert!(
            prompt >= STALE_USAGE_REQUEUE_BASE && prompt <= STALE_USAGE_REQUEUE_BASE.mul_f64(1.2),
            "initial stale retry should be ~10-12s, got {prompt:?}"
        );
        let (backed_off, persisted) =
            tracker.stale_requeue_after("uid-1", t0 + STALE_USAGE_BACKOFF_AFTER);
        assert!(persisted);
        assert!(
            backed_off >= Duration::from_secs(30),
            "persistent stale retry should back off to >=30s, got {backed_off:?}"
        );
        let _ = tracker.stale_requeue_after("uid-1", t0 + Duration::from_secs(500));
        let _ = tracker.stale_requeue_after("uid-1", t0 + Duration::from_secs(900));
        let (at_ceiling, persisted) =
            tracker.stale_requeue_after("uid-1", t0 + Duration::from_secs(1300));
        assert!(persisted);
        assert!(
            at_ceiling >= Duration::from_secs(300),
            "persistent stale retries must reach 300s ceiling without expiring, got {at_ceiling:?}"
        );
        tracker.clear_stale("uid-1");
        let (reset, persisted) =
            tracker.stale_requeue_after("uid-1", t0 + Duration::from_secs(1310));
        assert!(!persisted);
        assert!(
            reset >= STALE_USAGE_REQUEUE_BASE && reset <= STALE_USAGE_REQUEUE_BASE.mul_f64(1.2),
            "healthy reconcile resets stale backoff, got {reset:?}"
        );
    }

    #[test]
    fn answer_was_stale_catches_both_matching_id_and_http_200_unchanged() {
        let empty = DeploymentUsageMap::new();
        let listed = DeploymentUsageMap::from([("dp_v1".into(), usage(false, 0, 0))]);

        assert!(answer_was_stale(
            Some("dp_v1"),
            "dp_v1",
            false,
            Overwrite::No,
            &empty
        ));
        // HTTP 200 on force=false catches staleness even when recorded_id was missing
        assert!(answer_was_stale(None, "dp_v1", true, Overwrite::No, &empty));
        // genuinely new deployment (201 Created) is not stale
        assert!(!answer_was_stale(
            None,
            "dp_v1",
            false,
            Overwrite::No,
            &empty
        ));
        // listed in /query is not stale
        assert!(!answer_was_stale(
            Some("dp_v1"),
            "dp_v1",
            true,
            Overwrite::No,
            &listed
        ));
        // promote (force=true) returning HTTP 200 for a different id is not stale
        assert!(!answer_was_stale(
            Some("dp_v0"),
            "dp_v1",
            true,
            Overwrite::Yes,
            &empty
        ));
    }

    #[test]
    fn only_a_drain_pays_for_a_second_scan() {
        for has_affinity in [false, true] {
            // nothing blocks a force deletion, so there is nothing to attribute there either
            for mode in [CleanupMode::Rollout, CleanupMode::ForceDeleting] {
                let query = deployment_usage_query(mode, has_affinity);

                // no second scan of sys_invocation_status, and no decode of the nested
                // target_service_name to join it against sys_service
                assert_eq!(query.matches("sys_invocation_status").count(), 1);
                assert!(!query.contains("target_service_name"));
                assert!(!query.contains("unpinned AS"));

                // ...but the column is still projected, so one row struct parses all modes
                assert!(query.contains("AS unpinned_invocations"));
                assert!(query.contains("AS pinned_invocations"));
                assert!(query.contains("AS latest_for_service"));
            }

            let query = deployment_usage_query(CleanupMode::Deleting, has_affinity);
            assert_eq!(query.matches("sys_invocation_status").count(), 2);
        }
    }

    #[test]
    fn affinity_columns_are_only_named_on_servers_that_have_them() {
        for mode in [
            CleanupMode::Rollout,
            CleanupMode::Deleting,
            CleanupMode::ForceDeleting,
        ] {
            assert!(!deployment_usage_query(mode, false).contains("affinity"));
            assert!(
                deployment_usage_query(mode, true)
                    .contains("COALESCE(pinned_deployment_id, affinity_deployment_id)")
            );
        }

        let answer = |n| QueryRows {
            rows: vec![CountRow { n }],
        };
        assert!(supports_affinity(&answer(1)));
        assert!(!supports_affinity(&answer(0)));
    }

    #[test]
    fn force_deletion_still_removes_drained_versions_immediately() {
        assert!(CleanupMode::ForceDeleting.skips_drain_delay());
        assert!(!CleanupMode::Deleting.skips_drain_delay());
        assert!(!CleanupMode::Rollout.skips_drain_delay());

        // the revision history limit must not hold a version back from either deletion
        assert!(!retain_for_rollback(CleanupMode::ForceDeleting, 0, 10));
    }

    #[test]
    fn abandoned_versions_report_what_was_walked_over() {
        // the force query only attributes unpinned work with an affinity, so the count says "pinned"
        // rather than claiming to be every unfinished invocation
        assert_eq!(
            describe_abandoned_versions(&[blocking("greeter-abc123", usage(false, 4, 0))]),
            "greeter-abc123 (4 pinned invocations)"
        );

        // ...but an `onTimeout: force` drain that crossed its deadline after the query ran
        // does have the unpinned count, and must not drop it
        assert_eq!(
            describe_abandoned_versions(&[blocking("greeter-abc123", usage(false, 4, 7))]),
            "greeter-abc123 (4 pinned, 7 unpinned invocations)"
        );
    }

    #[test]
    fn blocked_deletion_does_not_sleep_through_the_deadline() {
        let requeue = |secs, until| {
            blocked_deletion_requeue(Duration::from_secs(secs), Some(Duration::from_secs(until)))
        };

        // an `onTimeout: force` drain waiting an hour is on the 300s ceiling, but
        // its deadline is 45s away
        assert_eq!(requeue(3600, 45), Duration::from_secs(45));
        assert_eq!(requeue(3600, 600), Duration::from_secs(300));

        // never zero, or the reconciler spins on the deadline
        assert_eq!(requeue(3600, 0), Duration::from_secs(1));
    }

    #[test]
    fn deleting_query_counts_unpinned_work_through_the_service() {
        let query = deployment_usage_query(CleanupMode::Deleting, false);

        assert!(query.contains("JOIN sys_service s ON s.name = i.target_service_name"));
        assert!(query.contains(" + COALESCE(u.n, 0) AS unpinned_invocations"));
        assert!(query.contains("LEFT JOIN unpinned u ON d.id = u.id"));
    }

    #[test]
    fn both_query_flavours_exclude_completed_invocations() {
        // completed invocations linger in sys_invocation_status for the retention window;
        // counting them would hold a deletion open for a full day of drained history
        for mode in [CleanupMode::Rollout, CleanupMode::Deleting] {
            let query = deployment_usage_query(mode, true);
            assert_eq!(
                query.matches("status != 'completed'").count(),
                query.matches("sys_invocation_status").count(),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn blocked_deletion_polls_hard_early_and_backs_off_later() {
        let requeue = |secs| blocked_deletion_requeue(Duration::from_secs(secs), None);

        // the common case -- a drain that finishes in the first minutes -- keeps the
        // 30s cadence it had before the backoff
        assert_eq!(requeue(0), Duration::from_secs(30));
        assert_eq!(requeue(120), Duration::from_secs(30));

        assert_eq!(requeue(240), Duration::from_secs(60));

        // a deletion held by a scheduled invocation days out settles on the cap
        assert_eq!(requeue(1200), Duration::from_secs(300));
        assert_eq!(requeue(86_400), Duration::from_secs(300));
    }

    #[test]
    fn blocking_versions_name_the_work_holding_the_deletion() {
        let described = describe_blocking_versions(&[
            blocking("greeter-abc123", usage(true, 2, 0)),
            blocking("greeter-def456", usage(false, 0, 7)),
        ]);

        assert_eq!(
            described,
            "greeter-abc123 (2 pinned, 0 unpinned invocations), \
             greeter-def456 (0 pinned, 7 unpinned invocations)"
        );
    }
}
