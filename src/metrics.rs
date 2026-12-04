//! `/__runtime/metrics` on the admin socket, in Prometheus text format.

use crate::{
    engine::{plain, HttpResponse},
    host::net,
    pool::{Metrics, Registry},
};
use std::{fmt::Write, sync::atomic::Ordering::Relaxed};

pub fn serve<B>(request: &hyper::Request<B>, registry: &Registry) -> HttpResponse {
    if request.uri().path() != "/__runtime/metrics" || request.method() != hyper::Method::GET {
        return plain(404, "Not Found");
    }
    let mut response = hyper::Response::new(net::full(render(registry)));
    response.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("text/plain; version=0.0.4"),
    );
    response
}

fn render(registry: &Registry) -> String {
    let mut out = String::new();
    if let Some(memory) = memory_stats::memory_stats() {
        let _ = writeln!(
            out,
            "# TYPE runtime_rss_bytes gauge\nruntime_rss_bytes {}",
            memory.physical_mem
        );
    }
    let pools = registry.all();
    let label = |name: &str| name.replace('\\', "\\\\").replace('"', "\\\"");

    type Counter = (&'static str, &'static str, fn(&Metrics) -> u64);
    let counters: [Counter; 5] = [
        ("runtime_requests_total", "counter", |m| {
            m.requests.load(Relaxed)
        }),
        ("runtime_rejected_total", "counter", |m| {
            m.rejected.load(Relaxed)
        }),
        ("runtime_errors_total", "counter", |m| {
            m.errors.load(Relaxed)
        }),
        ("runtime_recycles_total", "counter", |m| {
            m.recycles.load(Relaxed)
        }),
        ("runtime_active_requests", "gauge", |m| {
            m.active.load(Relaxed) as u64
        }),
    ];
    for (metric, kind, value) in counters {
        let _ = writeln!(out, "# TYPE {metric} {kind}");
        for pool in &pools {
            let _ = writeln!(
                out,
                "{metric}{{service=\"{}\"}} {}",
                label(&pool.name),
                value(&pool.metrics)
            );
        }
    }
    let _ = writeln!(out, "# TYPE runtime_queue_depth gauge");
    for pool in &pools {
        let _ = writeln!(
            out,
            "runtime_queue_depth{{service=\"{}\"}} {}",
            label(&pool.name),
            pool.queue_depth()
        );
    }
    let _ = writeln!(out, "# TYPE runtime_instances gauge");
    for pool in &pools {
        let _ = writeln!(
            out,
            "runtime_instances{{service=\"{}\"}} {}",
            label(&pool.name),
            pool.heaps().len()
        );
    }
    let _ = writeln!(out, "# TYPE runtime_heap_bytes gauge");
    for pool in &pools {
        for (instance, heap) in pool.heaps() {
            let _ = writeln!(
                out,
                "runtime_heap_bytes{{service=\"{}\",instance=\"{instance}\"}} {}",
                label(&pool.name),
                heap.used.load(Relaxed)
            );
        }
    }
    out
}
