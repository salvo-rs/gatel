//! Strict decoding of the upstream configuration nodes.
use super::*;

impl gatel_model::FromNode for EndpointNode {
    fn from_node(node: &gatel_model::Node, diagnostics: &mut gatel_model::Diagnostics) -> Option<Self> {
        crate::read_fields(node, diagnostics, |r| {
            let address = r.arg("address");
            let id = r.opt_prop("id");
            let weight = r.opt_prop("weight").unwrap_or(1);
            let priority = r.opt_prop("priority").unwrap_or(0);
            Some(Self {
                id,
                weight,
                priority,
                address: address?,
            })
        })
    }
}

impl gatel_model::FromNode for TimeoutsNode {
    fn from_node(node: &gatel_model::Node, diagnostics: &mut gatel_model::Diagnostics) -> Option<Self> {
        crate::read_fields(node, diagnostics, |r| {
            Some(Self {
                queue: r.opt_prop("queue"),
                connect: r.opt_prop("connect"),
                response_head: r.opt_prop("response-head"),
                body_idle: r.opt_prop("body-idle"),
                overall: r.opt_prop("overall"),
                upgrade_idle: r.opt_prop("upgrade-idle"),
                upgrade_duration: r.opt_prop("upgrade-duration"),
            })
        })
    }
}

impl gatel_model::FromNode for PoolNode {
    fn from_node(node: &gatel_model::Node, diagnostics: &mut gatel_model::Diagnostics) -> Option<Self> {
        crate::read_fields(node, diagnostics, |r| {
            Some(Self {
                max_per_endpoint: r.opt_prop("max-per-endpoint"),
                max_idle_per_endpoint: r.opt_prop("max-idle-per-endpoint"),
                idle_timeout: r.opt_prop("idle-timeout"),
                max_lifetime: r.opt_prop("max-lifetime"),
                max_waiters: r.opt_prop("max-waiters"),
                max_h2_streams_per_connection: r.opt_prop("max-h2-streams-per-connection"),
                max_h2_streams_per_endpoint: r.opt_prop("max-h2-streams-per-endpoint"),
            })
        })
    }
}

impl gatel_model::FromNode for RetryNode {
    fn from_node(node: &gatel_model::Node, diagnostics: &mut gatel_model::Diagnostics) -> Option<Self> {
        crate::read_fields(node, diagnostics, |r| {
            Some(Self {
                mode: r.opt_prop("mode").unwrap_or_else(|| String::from("safe")),
                attempts: r.opt_prop("attempts").unwrap_or(2),
                per_try: r.opt_prop("per-try").unwrap_or(Duration::from_secs(5)),
                buffer: r.opt_prop("buffer"),
                budget_percent: r.opt_prop("budget-percent").unwrap_or(20),
            })
        })
    }
}

impl gatel_model::FromNode for HealthNode {
    fn from_node(node: &gatel_model::Node, diagnostics: &mut gatel_model::Diagnostics) -> Option<Self> {
        crate::read_fields(node, diagnostics, |r| {
            let kind = r.arg("kind");
            let path = r.opt_prop("path");
            let status = r.opt_prop("status");
            let host = r.opt_prop("host");
            let interval = r.opt_prop("interval").unwrap_or(Duration::from_secs(5));
            let timeout = r.opt_prop("timeout").unwrap_or(Duration::from_secs(2));
            let healthy_threshold = r.opt_prop("healthy-threshold").unwrap_or(1);
            let unhealthy_threshold = r.opt_prop("unhealthy-threshold").unwrap_or(2);
            let jitter = r.opt_prop("jitter");
            Some(Self {
                path,
                status,
                host,
                interval,
                timeout,
                healthy_threshold,
                unhealthy_threshold,
                jitter,
                kind: kind?,
            })
        })
    }
}

impl gatel_model::FromNode for PassiveHealthNode {
    fn from_node(node: &gatel_model::Node, diagnostics: &mut gatel_model::Diagnostics) -> Option<Self> {
        crate::read_fields(node, diagnostics, |r| {
            Some(Self {
                max_fails: r.opt_prop("max-fails").unwrap_or(5),
                window: r.opt_prop("window").unwrap_or(Duration::from_secs(30)),
                cooldown: r.opt_prop("cooldown").unwrap_or(Duration::from_secs(60)),
                unhealthy_status: r.opt_prop("unhealthy-status"),
            })
        })
    }
}
