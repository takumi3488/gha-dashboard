//! OpenTelemetry tracing.
//!
//! Spans are built with the OpenTelemetry API directly instead of bridging
//! `tracing`: the existing spans and events carry repository names and error
//! messages, which must not be exported.

use axum::extract::{MatchedPath, Request};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use opentelemetry::trace::{FutureExt, SpanKind, Status, TraceContextExt, Tracer};
use opentelemetry::{Context, KeyValue, global};
use opentelemetry_otlp::SpanExporter;
use opentelemetry_sdk::trace::SdkTracerProvider;
use std::env;
use std::time::Duration;
use tokio::signal::unix::{SignalKind, signal};

/// Upper bound for sending the remaining spans before the process exits.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Starts exporting spans over OTLP/gRPC.
///
/// Returns `None`, leaving tracing disabled, when `OTEL_EXPORTER_OTLP_ENDPOINT`
/// is unset or the exporter cannot be built. The SDK itself reads the endpoint,
/// headers and service name from the environment.
///
/// Must be called from within a Tokio runtime.
#[must_use]
pub fn init() -> Option<SdkTracerProvider> {
    if env::var_os("OTEL_EXPORTER_OTLP_ENDPOINT").is_none_or(|v| v.is_empty()) {
        return None;
    }

    // The error is not logged: it can quote the configured endpoint.
    let Ok(exporter) = SpanExporter::builder().with_tonic().build() else {
        tracing::warn!("Invalid OTLP exporter configuration, tracing is disabled");
        return None;
    };

    let provider = SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .build();
    global::set_tracer_provider(provider.clone());
    Some(provider)
}

/// Sends the remaining spans when the process is asked to stop.
///
/// As PID 1 (the container case) `SIGTERM` and `SIGINT` were ignored before a
/// handler was installed, so the process keeps running. Otherwise they ended
/// the process, so it exits after the flush.
///
/// # Errors
///
/// Returns an error if the signal handlers cannot be installed.
pub fn flush_on_signal(provider: SdkTracerProvider) -> std::io::Result<()> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;

    tokio::spawn(async move {
        loop {
            let kind = tokio::select! {
                _ = terminate.recv() => SignalKind::terminate(),
                _ = interrupt.recv() => SignalKind::interrupt(),
            };
            let provider = provider.clone();
            let flush = tokio::task::spawn_blocking(move || provider.force_flush());
            // Failures are reported by the SDK's own logs.
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, flush).await;
            if std::process::id() != 1 {
                std::process::exit(128 + kind.as_raw_value());
            }
        }
    });
    Ok(())
}

/// Sends the remaining spans and stops the exporter.
pub async fn shutdown(provider: SdkTracerProvider) {
    let task =
        tokio::task::spawn_blocking(move || provider.shutdown_with_timeout(SHUTDOWN_TIMEOUT));
    // Failures are reported by the SDK's own logs.
    let _ = task.await;
}

/// Records one server span per HTTP request.
///
/// Only the method, the route template and the status code are recorded. The
/// URI, headers and bodies are never read. The span ends when the response head
/// is ready, so it does not cover SSE or WebSocket streams.
pub async fn http_span(request: Request, next: Next) -> Response {
    let method = known_method(request.method());
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_owned());

    let mut name = if method == "_OTHER" { "HTTP" } else { method }.to_owned();
    let mut attributes = vec![KeyValue::new("http.request.method", method)];
    if let Some(route) = route {
        name = format!("{name} {route}");
        attributes.push(KeyValue::new("http.route", route));
    }

    let tracer = global::tracer(env!("CARGO_PKG_NAME"));
    let span = tracer
        .span_builder(name)
        .with_kind(SpanKind::Server)
        .with_attributes(attributes)
        .start(&tracer);
    let cx = Context::current_with_span(span);

    let response = next.run(request).with_context(cx.clone()).await;

    let status = response.status();
    let span = cx.span();
    span.set_attribute(KeyValue::new(
        "http.response.status_code",
        i64::from(status.as_u16()),
    ));
    if status.is_server_error() {
        span.set_attribute(KeyValue::new("error.type", status.as_str().to_owned()));
        span.set_status(Status::error(""));
    }
    response
}

/// Clients can send any token as the method, so unknown ones are not recorded.
fn known_method(method: &Method) -> &'static str {
    match method.as_str() {
        "CONNECT" => "CONNECT",
        "DELETE" => "DELETE",
        "GET" => "GET",
        "HEAD" => "HEAD",
        "OPTIONS" => "OPTIONS",
        "PATCH" => "PATCH",
        "POST" => "POST",
        "PUT" => "PUT",
        "TRACE" => "TRACE",
        _ => "_OTHER",
    }
}
