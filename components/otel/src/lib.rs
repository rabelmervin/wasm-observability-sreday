//! Shared OpenTelemetry for all components: the official OpenTelemetry Rust SDK,
//! bridged to the host through `wasi:otel`.
//!
//! App code uses the standard `opentelemetry` API (tracer, spans, `Context`).
//! The SDK does sampling, IDs, timing and attributes. The only custom piece is
//! where finished telemetry goes: instead of an OTLP exporter (needs sockets and
//! an async runtime), two processors hand each span/log to the host through
//! `wasi:otel`, and the host batches and exports OTLP.
//!
//! Compiled into each component at build time (static linking): every `.wasm`
//! gets its own copy of the parts it uses, plus this crate's `wasi:otel` imports.

mod bindings {
    // Reads ./wit/world.wit (world `bridge`: the three wasi:otel imports).
    wit_bindgen::generate!({ world: "bridge", generate_all });
}

use std::collections::HashMap;
use std::sync::{Once, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use opentelemetry::logs::{AnyValue, LogRecord as _, Logger as _, LoggerProvider as _, Severity};
use opentelemetry::propagation::TextMapPropagator;
use opentelemetry::trace::{
    self as api, SpanContext, SpanId, Status, TraceContextExt, TraceFlags, TraceId, TraceState, Tracer as _,
};
use opentelemetry::{global, Context, InstrumentationScope, KeyValue};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::logs::{LogProcessor, SdkLogRecord, SdkLogger, SdkLoggerProvider};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{SdkTracerProvider, Span, SpanData, SpanProcessor};
use opentelemetry_sdk::Resource;

use bindings::wasi::clocks::wall_clock::Datetime;
use bindings::wasi::otel::{logs as wlogs, tracing as wt, types as wtypes};

pub use opentelemetry::logs::Severity as Level;

/// Instrumentation scope name for every span and log the demo emits.
pub const SCOPE: &str = "sreday-demo";

static LOGGER: OnceLock<SdkLogger> = OnceLock::new();

/// Register the SDK providers once per component instance.
pub fn init(service: &'static str) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let resource = Resource::builder().with_service_name(service).build();
        global::set_tracer_provider(
            SdkTracerProvider::builder()
                .with_resource(resource.clone())
                .with_span_processor(WasiSpanProcessor)
                .build(),
        );
        let logs = SdkLoggerProvider::builder()
            .with_resource(resource)
            .with_log_processor(WasiLogProcessor::default())
            .build();
        let _ = LOGGER.set(logs.logger(SCOPE));
    });
}

pub fn tracer() -> global::BoxedTracer {
    global::tracer(SCOPE)
}

// ---------------------------------------------------------------------------
// Context: host parent, W3C propagation
// ---------------------------------------------------------------------------

/// The host's current span (e.g. its HTTP server span) as a remote parent.
/// Empty when the host has none: the next span then starts a new trace.
pub fn host_context() -> Context {
    let h = wt::outer_span_context();
    let (Ok(trace_id), Ok(span_id)) = (TraceId::from_hex(&h.trace_id), SpanId::from_hex(&h.span_id)) else {
        return Context::new();
    };
    let flags = if h.trace_flags.contains(wt::TraceFlags::SAMPLED) { TraceFlags::SAMPLED } else { TraceFlags::default() };
    let state = TraceState::from_key_value(h.trace_state.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .unwrap_or_default();
    let sc = SpanContext::new(trace_id, span_id, flags, true, state);
    if sc.is_valid() { Context::new().with_remote_span_context(sc) } else { Context::new() }
}

/// Parent context from a W3C `traceparent` string (None if absent/invalid).
pub fn extract(traceparent: &str) -> Option<Context> {
    let carrier = HashMap::from([("traceparent".to_string(), traceparent.to_string())]);
    let cx = TraceContextPropagator::new().extract(&carrier);
    cx.span().span_context().is_valid().then_some(cx)
}

/// W3C `traceparent` for the span in `cx`.
pub fn traceparent(cx: &Context) -> String {
    let mut carrier = HashMap::new();
    TraceContextPropagator::new().inject_context(cx, &mut carrier);
    carrier.remove("traceparent").unwrap_or_default()
}

/// Mark the span in `cx` failed: `exception` event + error status.
pub fn fail(cx: &Context, msg: impl Into<String>) {
    let msg = msg.into();
    let span = cx.span();
    span.add_event("exception", vec![KeyValue::new("exception.message", msg.clone())]);
    span.set_status(Status::error(msg));
}

// ---------------------------------------------------------------------------
// Logs (trace/span IDs come from the active Context automatically)
// ---------------------------------------------------------------------------

pub fn log(level: Severity, body: impl Into<String>, attributes: impl IntoIterator<Item = KeyValue>) {
    let Some(logger) = LOGGER.get() else { return };
    let mut record = logger.create_log_record();
    record.set_timestamp(SystemTime::now());
    record.set_severity_number(level);
    record.set_severity_text(level.name());
    record.set_body(AnyValue::from(body.into()));
    record.add_attributes(attributes.into_iter().map(|kv| (kv.key, AnyValue::from(kv.value.to_string()))));
    logger.emit(record);
}

// ---------------------------------------------------------------------------
// Panic hook
// ---------------------------------------------------------------------------

/// A panic in a Wasm guest becomes a trap: the instance dies and in-flight spans
/// are never ended (their `Drop` never runs). This hook runs *before* the trap
/// and gets one last ERROR log and a `guest.panic` span out of the sandbox, tied
/// to the current trace via the attached `Context`.
pub fn install_panic_hook(tenant: &'static str) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(move |info| {
            let msg = info.to_string();
            eprintln!("{msg}");
            log(Severity::Error, format!("guest panic -> wasm trap: {msg}"), [
                KeyValue::new("tenant.id", tenant),
                KeyValue::new("exception.type", "panic"),
                KeyValue::new("exception.message", msg.clone()),
            ]);
            let cx = Context::current_with_span(tracer().start("guest.panic"));
            cx.span().set_attribute(KeyValue::new("tenant.id", tenant));
            fail(&cx, msg);
            cx.span().end();
        }));
    });
}

// ---------------------------------------------------------------------------
// The bridge: SDK processors -> wasi:otel
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct WasiSpanProcessor;

impl SpanProcessor for WasiSpanProcessor {
    fn on_start(&self, span: &mut Span, _cx: &Context) {
        use opentelemetry::trace::Span as _;
        wt::on_start(&wasi_ctx(span.span_context()));
    }

    fn on_end(&self, s: SpanData) {
        wt::on_end(&wt::SpanData {
            span_context: wasi_ctx(&s.span_context),
            parent_span_id: if s.parent_span_id == SpanId::INVALID { String::new() } else { s.parent_span_id.to_string() },
            span_kind: match s.span_kind {
                api::SpanKind::Client => wt::SpanKind::Client,
                api::SpanKind::Server => wt::SpanKind::Server,
                api::SpanKind::Producer => wt::SpanKind::Producer,
                api::SpanKind::Consumer => wt::SpanKind::Consumer,
                api::SpanKind::Internal => wt::SpanKind::Internal,
            },
            name: s.name.into_owned(),
            start_time: dt(s.start_time),
            end_time: dt(s.end_time),
            attributes: kvs(&s.attributes),
            events: s.events.events.iter()
                .map(|e| wt::Event { name: e.name.to_string(), time: dt(e.timestamp), attributes: kvs(&e.attributes) })
                .collect(),
            links: s.links.links.iter()
                .map(|l| wt::Link { span_context: wasi_ctx(&l.span_context), attributes: kvs(&l.attributes) })
                .collect(),
            status: match s.status {
                Status::Unset => wt::Status::Unset,
                Status::Ok => wt::Status::Ok,
                Status::Error { description } => wt::Status::Error(description.into_owned()),
            },
            instrumentation_scope: scope(&s.instrumentation_scope),
            dropped_attributes: s.dropped_attributes_count,
            dropped_events: s.events.dropped_count,
            dropped_links: s.links.dropped_count,
        });
    }

    fn force_flush(&self) -> OTelSdkResult { Ok(()) }
    fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult { Ok(()) }
}

#[derive(Debug, Default)]
struct WasiLogProcessor {
    resource: Vec<wtypes::KeyValue>,
}

impl LogProcessor for WasiLogProcessor {
    fn emit(&self, r: &mut SdkLogRecord, scope_: &InstrumentationScope) {
        let tc = r.trace_context();
        wlogs::on_emit(&wlogs::LogRecord {
            timestamp: r.timestamp().map(dt),
            observed_timestamp: r.observed_timestamp().map(dt),
            severity_text: r.severity_text().map(Into::into),
            severity_number: r.severity_number().map(|s| s as u8),
            body: r.body().map(any_to_string),
            attributes: Some(r.attributes_iter().map(|(k, v)| kv(k.as_str(), any_to_string(v))).collect()),
            event_name: r.event_name().map(Into::into),
            resource: Some(wtypes::Resource { attributes: self.resource.clone(), schema_url: None }),
            instrumentation_scope: Some(scope(scope_)),
            trace_id: tc.map(|t| t.trace_id.to_string()),
            span_id: tc.map(|t| t.span_id.to_string()),
            trace_flags: tc.and_then(|t| t.trace_flags).map(flags),
        });
    }

    fn force_flush(&self) -> OTelSdkResult { Ok(()) }

    fn set_resource(&mut self, resource: &Resource) {
        self.resource = resource.iter().map(|(k, v)| kv(k.as_str(), v.to_string())).collect();
    }
}

fn wasi_ctx(sc: &SpanContext) -> wt::SpanContext {
    wt::SpanContext {
        trace_id: sc.trace_id().to_string(),
        span_id: sc.span_id().to_string(),
        trace_flags: flags(sc.trace_flags()),
        is_remote: sc.is_remote(),
        trace_state: sc.trace_state().header().split(',').filter_map(|e| e.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string())).collect(),
    }
}

fn flags(f: TraceFlags) -> wt::TraceFlags {
    if f.is_sampled() { wt::TraceFlags::SAMPLED } else { wt::TraceFlags::empty() }
}

fn scope(s: &InstrumentationScope) -> wtypes::InstrumentationScope {
    wtypes::InstrumentationScope {
        name: s.name().to_string(),
        version: s.version().map(Into::into),
        schema_url: s.schema_url().map(Into::into),
        attributes: kvs(s.attributes()),
    }
}

/// wasmCloud 2.12 forwards attribute values as raw strings (not JSON).
fn kv(key: &str, value: String) -> wtypes::KeyValue {
    wtypes::KeyValue { key: key.into(), value }
}

fn kvs<'a>(attrs: impl IntoIterator<Item = &'a KeyValue>) -> Vec<wtypes::KeyValue> {
    attrs.into_iter().map(|a| kv(a.key.as_str(), a.value.to_string())).collect()
}

fn any_to_string(v: &AnyValue) -> String {
    match v {
        AnyValue::String(s) => s.to_string(),
        AnyValue::Int(i) => i.to_string(),
        AnyValue::Double(d) => d.to_string(),
        AnyValue::Boolean(b) => b.to_string(),
        other => format!("{other:?}"),
    }
}

fn dt(t: SystemTime) -> Datetime {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    Datetime { seconds: d.as_secs(), nanoseconds: d.subsec_nanos() }
}
