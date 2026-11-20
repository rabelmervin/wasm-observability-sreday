//! app-a: renders an invoice.
//!
//!   1. next invoice number from keyvalue (atomic counter)
//!   2. POST to the PDF vendor (URL from wasi:config)
//!
//! Demo faults, picked by the caller with ?fail=...
//!   error  the vendor answers 503          -> app-a returns 502
//!   slow   the vendor takes 2 s            -> a slow request
//!   panic  a bug in app-a                  -> Wasm trap, the instance dies
//!
//! Everything marked `#[cfg(feature = "otel")]` is telemetry; the blind build
//! (`cargo build` without `--features otel`) leaves it out.

mod bindings {
    // Reads ./wit/world.wit; packages it uses are vendored in ./wit/deps/.
    wit_bindgen::generate!({ world: "app-a", generate_all });
}

use bindings::exports::demo::tenant::handler::{Guest, Invocation, Reply};
use bindings::wasi::config::store as config;
use bindings::wasi::keyvalue::{atomics, store};
use serde_json::json;
use wstd::http::{Body, Client, Request};

#[cfg(feature = "otel")]
use opentelemetry::{trace::{Status, TraceContextExt, Tracer}, KeyValue};

struct AppA;

impl Guest for AppA {
    fn handle(inv: Invocation) -> Reply {
        // wasi:otel: one span for this call, child of the router's span.
        #[cfg(feature = "otel")]
        let cx = {
            otel::init("app-a");
            otel::install_panic_hook("app-a");
            let parent = otel::extract(&inv.traceparent).unwrap_or_else(otel::host_context);
            let tracer = otel::tracer();
            let span = tracer
                .span_builder("invoice.render")
                .with_attributes([KeyValue::new("tenant.id", "app-a")])
                .start_with_context(&tracer, &parent);
            parent.with_span(span)
        };
        #[cfg(feature = "otel")]
        let _active = cx.clone().attach(); // logs below carry this trace id

        match render(&inv) {
            Ok(number) => {
                #[cfg(feature = "otel")]
                {
                    otel::log(otel::Level::Info, format!("invoice #{number} rendered"), []);
                    cx.span().set_status(Status::Ok);
                }
                reply(201, json!({ "invoice": number, "status": "rendered" }))
            }
            Err(why) => {
                #[cfg(feature = "otel")]
                {
                    otel::log(otel::Level::Error, why.clone(), []);
                    otel::fail(&cx, why.clone());
                }
                reply(502, json!({ "error": why }))
            }
        }
    }
}

fn render(inv: &Invocation) -> Result<u64, String> {
    let bucket = store::open("app-a").map_err(|e| format!("keyvalue: {e:?}"))?;
    let number = atomics::increment(&bucket, "invoice-seq", 1).map_err(|e| format!("keyvalue: {e:?}"))?;

    if inv.fail == "panic" {
        panic!("invoice #{number}: template not found");
    }

    let vendor = config::get("vendor_url")
        .ok()
        .flatten()
        .ok_or("vendor_url is not configured")?;
    let url = if inv.fail.is_empty() { vendor } else { format!("{vendor}?fail={}", inv.fail) };

    let status = wstd::runtime::block_on(async {
        let mut client = Client::new();
        client.set_first_byte_timeout(wstd::time::Duration::from_secs(5));
        let request = Request::post(url)
            .header("content-type", "application/json")
            .body(Body::from(inv.body.clone()))
            .map_err(|e| e.to_string())?;
        let response = client.send(request).await.map_err(|e| format!("vendor call failed: {e}"))?;
        Ok::<_, String>(response.status().as_u16())
    })?;

    if status >= 400 {
        return Err(format!("vendor returned {status} for invoice #{number}"));
    }
    Ok(number)
}

fn reply(status: u16, body: serde_json::Value) -> Reply {
    Reply { status, body: body.to_string().into_bytes() }
}

bindings::export!(AppA with_types_in bindings);
