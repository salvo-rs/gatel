//! Upstream Prometheus metric family rendering.

use super::{UPSTREAM, family, histogram, point};
use crate::metrics::{Attempt, Condition, Metrics};

pub(super) fn render(metrics: &Metrics, out: &mut String) {
    let series = metrics.upstreams.snapshot();

    family(
        out,
        "gatel_upstream_attempts_total",
        "Attempts against a backend, by how each ended. A retried request counts more than once.",
        "counter",
    );
    for (labels, upstream) in &series {
        for outcome in Attempt::ALL {
            point(
                out,
                "gatel_upstream_attempts_total",
                UPSTREAM,
                labels,
                &[("outcome", outcome.as_str())],
                upstream.attempts(outcome),
            );
        }
    }

    family(
        out,
        "gatel_upstream_endpoints",
        "Endpoints, by condition, as of the last probe round.",
        "gauge",
    );
    for (labels, upstream) in &series {
        for condition in Condition::ALL {
            point(
                out,
                "gatel_upstream_endpoints",
                UPSTREAM,
                labels,
                &[("condition", condition.as_str())],
                upstream.endpoints(condition),
            );
        }
    }

    family(
        out,
        "gatel_upstream_pool_connections",
        "Physical pooled backend connections, by whether one is carrying requests.",
        "gauge",
    );
    for (labels, upstream) in &series {
        let name = "gatel_upstream_pool_connections";
        point(
            out,
            name,
            UPSTREAM,
            labels,
            &[("state", "idle")],
            upstream.pool_idle.get(),
        );
        point(
            out,
            name,
            UPSTREAM,
            labels,
            &[("state", "in_use")],
            upstream.pool_in_use.get(),
        );
    }

    for (name, help) in [
        (
            "gatel_upstream_pool_streams_in_use",
            "Reserved HTTP/2 backend streams, including requests awaiting a response.",
        ),
        (
            "gatel_upstream_pool_waiting",
            "Checkouts awaiting capacity or H2 connection setup at census.",
        ),
        (
            "gatel_upstream_pool_opened",
            "Connections opened by the current pool at census.",
        ),
        (
            "gatel_upstream_pool_reused",
            "Reuses by the current pool at census.",
        ),
        (
            "gatel_upstream_pool_discarded",
            "Discards by the current pool at census.",
        ),
    ] {
        family(out, name, help, "gauge");
        for (labels, upstream) in &series {
            let value = match name {
                "gatel_upstream_pool_streams_in_use" => upstream.pool_streams_in_use.get(),
                "gatel_upstream_pool_waiting" => upstream.pool_waiting.get(),
                "gatel_upstream_pool_opened" => upstream.pool_opened.get(),
                "gatel_upstream_pool_reused" => upstream.pool_reused.get(),
                _ => upstream.pool_discarded.get(),
            };
            point(out, name, UPSTREAM, labels, &[], value);
        }
    }

    for (name, help) in [
        (
            "gatel_upstream_queue_full_total",
            "Checkouts refused at waiter capacity.",
        ),
        (
            "gatel_upstream_queue_timeout_total",
            "Checkouts reaching their queue deadline.",
        ),
        (
            "gatel_upstream_retries_total",
            "Additional attempts started with retry budget.",
        ),
    ] {
        family(out, name, help, "counter");
        for (labels, upstream) in &series {
            let value = match name {
                "gatel_upstream_queue_full_total" => upstream.queue_full.get(),
                "gatel_upstream_queue_timeout_total" => upstream.queue_timeout.get(),
                _ => upstream.retries.get(),
            };
            point(out, name, UPSTREAM, labels, &[], value);
        }
    }

    for (name, help) in [
        (
            "gatel_upstream_queue_time_seconds",
            "Time spent in capacity admission excluding H2 dials.",
        ),
        (
            "gatel_upstream_lease_time_seconds",
            "Time from checkout to proxy lease drop.",
        ),
        (
            "gatel_upstream_head_time_seconds",
            "Time from send to receipt of response headers.",
        ),
        (
            "gatel_upstream_duration_seconds",
            "Time from dialling a backend to its response head.",
        ),
    ] {
        family(out, name, help, "histogram");
        for (labels, upstream) in &series {
            let values = match name {
                "gatel_upstream_queue_time_seconds" => &upstream.queue_time,
                "gatel_upstream_lease_time_seconds" => &upstream.lease_time,
                "gatel_upstream_head_time_seconds" => &upstream.head_time,
                _ => &upstream.duration,
            };
            histogram(out, name, UPSTREAM, labels, values);
        }
    }
}
