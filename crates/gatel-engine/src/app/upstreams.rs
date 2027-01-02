//! Read-only upstream inspection and runtime endpoint drain controls.
//!
//! Endpoint drain state lives in `EndpointSet` outside configuration
//! generations: draining a backend neither mutates configuration sources nor
//! consumes a generation number, and survives compatible reloads.

use std::fmt;
use std::time::Instant;

use gatel_model::{ResourceId, ResourceKind};
use gatel_state::Health;

use super::App;

/// Point-in-time administrative view of one configured upstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamAdminSummary {
    pub name: String,
    pub ready: bool,
    pub in_flight: u64,
    pub active_health: bool,
    pub passive_health: bool,
    pub endpoints: Vec<EndpointAdminSummary>,
}

/// Point-in-time administrative view of one upstream endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointAdminSummary {
    pub id: String,
    pub health: &'static str,
    pub eligible: bool,
    pub ejected: bool,
    pub in_flight: u64,
    pub weight: u32,
}

/// Result of an idempotent [`App::drain_endpoint`] or [`App::undrain_endpoint`] operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointDrainStatus {
    pub upstream: String,
    pub endpoint: String,
    pub health: &'static str,
    pub changed: bool,
    pub in_flight: u64,
}

/// Why an endpoint drain or undrain request could not be applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainError {
    UpstreamNotFound,
    EndpointNotFound,
    Closed,
}

impl fmt::Display for DrainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UpstreamNotFound => f.write_str("upstream not found"),
            Self::EndpointNotFound => f.write_str("endpoint not found"),
            Self::Closed => f.write_str("host is closed"),
        }
    }
}

impl std::error::Error for DrainError {}

impl App {
    /// Inspect every upstream in the currently published generation, sorted
    /// deterministically by upstream name.
    pub fn upstreams_status(&self) -> Vec<UpstreamAdminSummary> {
        let Some(committed) = self.store.current() else {
            return Vec::new();
        };
        let now = Instant::now();
        let mut summaries: Vec<UpstreamAdminSummary> = committed
            .runtime
            .upstreams
            .iter()
            .map(|runtime| {
                let endpoints: Vec<EndpointAdminSummary> = runtime
                    .endpoints
                    .all()
                    .iter()
                    .map(|endpoint| {
                        let ejected = endpoint.is_ejected(now);
                        let health = endpoint.health();
                        let eligible = matches!(health, Health::Healthy | Health::Unknown) && !ejected;
                        EndpointAdminSummary {
                            id: endpoint.id.clone(),
                            health: health.as_str(),
                            eligible,
                            ejected,
                            in_flight: endpoint.in_flight(),
                            weight: endpoint.weight,
                        }
                    })
                    .collect();
                let ready = endpoints.iter().any(|endpoint| endpoint.eligible);
                let in_flight = endpoints.iter().map(|endpoint| endpoint.in_flight).sum();
                UpstreamAdminSummary {
                    name: runtime.spec.id.name().to_owned(),
                    ready,
                    in_flight,
                    active_health: runtime.endpoints.active_policy().is_some(),
                    passive_health: runtime.endpoints.has_passive_health(),
                    endpoints,
                }
            })
            .collect();
        summaries.sort_by(|left, right| left.name.cmp(&right.name));
        summaries
    }

    /// Place an upstream endpoint into `Health::Draining` and immediately
    /// publish updated census readiness and metrics.
    pub fn drain_endpoint(
        &self,
        upstream: &str,
        endpoint_id: &str,
    ) -> Result<EndpointDrainStatus, DrainError> {
        self.mutate_endpoint_drain(upstream, endpoint_id, true)
    }

    /// Restore a drained upstream endpoint to traffic/probe eligibility and
    /// immediately publish updated census readiness and metrics.
    pub fn undrain_endpoint(
        &self,
        upstream: &str,
        endpoint_id: &str,
    ) -> Result<EndpointDrainStatus, DrainError> {
        self.mutate_endpoint_drain(upstream, endpoint_id, false)
    }

    fn mutate_endpoint_drain(
        &self,
        upstream: &str,
        endpoint_id: &str,
        drain: bool,
    ) -> Result<EndpointDrainStatus, DrainError> {
        if self.store.is_sealed() {
            return Err(DrainError::Closed);
        }
        let committed = self.store.current().ok_or(DrainError::UpstreamNotFound)?;
        let id = ResourceId::new(ResourceKind::Upstream, upstream);
        let runtime = committed
            .runtime
            .upstreams
            .get(&id)
            .ok_or(DrainError::UpstreamNotFound)?;
        let transition = if drain {
            runtime.endpoints.drain_endpoint(endpoint_id)
        } else {
            runtime.endpoints.undrain_endpoint(endpoint_id)
        }
        .ok_or(DrainError::EndpointNotFound)?;
        gatel_state::census::publish_one(runtime, &self.telemetry);
        Ok(EndpointDrainStatus {
            upstream: runtime.spec.id.name().to_owned(),
            endpoint: endpoint_id.to_owned(),
            health: transition.health.as_str(),
            changed: transition.changed,
            in_flight: transition.in_flight,
        })
    }
}
