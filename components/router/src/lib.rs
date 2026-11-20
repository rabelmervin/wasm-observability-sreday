//! Router: the only component exposed over HTTP.
//!
//!   POST /invoice[?fail=error|slow|panic]  ->  in-process call into app-a
//!   GET  /healthz
//!
//! Everything marked `#[cfg(feature = "otel")]` is telemetry; the blind build
//! (`cargo build` without `--features otel`) leaves it out.

mod bindings {
    // Reads ./wit/world.wit; packages it uses are vendored in ./wit/deps/.
    wit_bindgen::generate!({ world: "router", generate_all });
}

use bindings::app_a::{handle, Invocation};
use wstd::http::{Body, Request, Response, StatusCode};

#[cfg(feature = "otel")]
use opentelemetry::{trace::{Status, TraceContextExt, Tracer}, KeyValue};

#[wstd::http_server]
async fn main(request: Request<Body>) -> Result<Response<Body>, wstd::http::Error> {
    match request.uri().path() {
        "/healthz" => return respond(StatusCode::OK, b"ok".to_vec()),
        "/invoice" => {}
        _ => return respond(StatusCode::NOT_FOUND, br#"{"error":"use POST /invoice"}"#.to_vec()),
    }
    let fail = request
        .uri()
        .query()
        .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("fail=")))
        .unwrap_or_default()
        .to_string();
    let body = request.into_body().contents().await?.to_vec();

    // wasi:otel: a span under the host's HTTP span, passed on to app-a as traceparent.
    #[cfg(feature = "otel")]
    let cx = {
        otel::init("router");
        let parent = otel::host_context();
        let tracer = otel::tracer();
        let span = tracer
            .span_builder("router.dispatch")
            .with_attributes([KeyValue::new("tenant.id", "app-a")])
            .start_with_context(&tracer, &parent);
        parent.with_span(span)
    };
    #[cfg(feature = "otel")]
    let traceparent = otel::traceparent(&cx);
    #[cfg(not(feature = "otel"))]
    let traceparent = String::new();

    // If app-a traps (?fail=panic), this call never returns: the trap unwinds
    // through the router too. The host still records the failed request.
    let reply = handle(&Invocation { body, fail, traceparent });

    // wasi:otel: status on the span; trace id back to the caller.
    #[cfg(feature = "otel")]
    {
        cx.span().set_attribute(KeyValue::new("http.response.status_code", reply.status as i64));
        if reply.status >= 500 {
            otel::fail(&cx, format!("app-a returned {}", reply.status));
        } else {
            cx.span().set_status(Status::Ok);
        }
    }
    let response = Response::builder().status(reply.status).header("content-type", "application/json");
    #[cfg(feature = "otel")]
    let response = response.header("x-trace-id", cx.span().span_context().trace_id().to_string());
    response.body(Body::from(reply.body)).map_err(Into::into)
}

fn respond(status: StatusCode, body: Vec<u8>) -> Result<Response<Body>, wstd::http::Error> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .map_err(Into::into)
}
