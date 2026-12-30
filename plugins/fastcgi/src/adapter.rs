use gatel_cgi_http::{ExchangeError, ExchangeRequest, Protocol, ReusableRunning, Running, Sink};
use gatel_cgi_protocol::head::Head;
use gatel_plugin_runtime::{Bundle, DirectiveMeta};

use crate::exchange;

#[derive(Debug)]
struct FastCgi;
impl Protocol for FastCgi {
    fn meta(&self) -> &'static DirectiveMeta {
        static META: DirectiveMeta = DirectiveMeta::terminal("fastcgi");
        &META
    }
    fn keep_alive(&self) -> bool {
        true
    }
    fn run(&self, request: ExchangeRequest, mut output: Sink) -> Running {
        Box::pin(async move {
            let limits = exchange::Limits {
                overall: request.timeout,
                idle: request.idle_timeout,
                max_request: request.max_request,
                ..exchange::Limits::default()
            };
            exchange::run(
                request.stream,
                request.input,
                &request.environment,
                request.length,
                request.head_request,
                &mut output,
                limits,
            )
            .await
            .map(|_| ())
            .map_err(|error| {
                if matches!(error, exchange::Error::Timeout) {
                    ExchangeError::Timeout
                } else {
                    ExchangeError::Failed
                }
            })
        })
    }
    fn run_reusable(&self, request: ExchangeRequest, mut output: Sink) -> ReusableRunning {
        Box::pin(async move {
            let limits = exchange::Limits {
                overall: request.timeout,
                idle: request.idle_timeout,
                max_request: request.max_request,
                ..exchange::Limits::default()
            };
            exchange::run_keep_alive(
                request.stream,
                request.input,
                &request.environment,
                request.length,
                request.head_request,
                &mut output,
                limits,
            )
            .await
            .map(|outcome| outcome.reusable)
            .map_err(|failure| {
                if matches!(failure.error, exchange::Error::Timeout) {
                    ExchangeError::Timeout
                } else if failure.before_response && !failure.transmitted_request {
                    ExchangeError::Untransmitted
                } else if failure.before_response {
                    ExchangeError::StaleTransport
                } else {
                    ExchangeError::Failed
                }
            })
        })
    }
}
impl exchange::Output for Sink {
    async fn head(&mut self, head: Head) -> std::io::Result<()> {
        Sink::head(self, head).await
    }
    async fn body(&mut self, body: &[u8]) -> std::io::Result<()> {
        Sink::body(self, body).await
    }
    async fn finish(&mut self) -> std::io::Result<()> {
        Sink::finish(self).await
    }
}
pub fn bundle() -> Bundle {
    Bundle::new("fastcgi", "1").with(gatel_cgi_http::directive(FastCgi))
}
