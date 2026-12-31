//! Regression test for https://github.com/open-telemetry/opentelemetry-rust/issues/3820
//!
//! A validated `Stream` should be cloneable so it can be reused from a view
//! closure without rebuilding it on every invocation.

use opentelemetry::metrics::MeterProvider as _;
use opentelemetry_sdk::metrics::{
    InMemoryMetricExporter, Instrument, PeriodicReader, SdkMeterProvider, Stream,
};

#[test]
fn prebuilt_stream_can_be_cloned_for_view_closure() {
    let exporter = InMemoryMetricExporter::default();
    let reader = PeriodicReader::builder(exporter.clone()).build();

    // Build once (fallible), then clone inside the view closure.
    let prebuilt = Stream::builder()
        .with_name("my_counter_renamed")
        .build()
        .expect("valid stream configuration");

    let provider = SdkMeterProvider::builder()
        .with_reader(reader)
        .with_view(move |i: &Instrument| {
            if i.name() == "my_counter" {
                Some(prebuilt.clone())
            } else {
                None
            }
        })
        .build();

    let meter = provider.meter("test");
    let counter = meter.u64_counter("my_counter").build();
    counter.add(1, &[]);

    provider.force_flush().expect("flush should succeed");

    let metrics = exporter
        .get_finished_metrics()
        .expect("metrics should be exported");
    let names: Vec<String> = metrics
        .iter()
        .flat_map(|rm| rm.scope_metrics())
        .flat_map(|sm| sm.metrics())
        .map(|m| m.name().to_string())
        .collect();

    assert!(
        names.contains(&"my_counter_renamed".to_string()),
        "expected renamed metric from cloned prebuilt stream, got: {names:?}"
    );
    assert!(
        !names.contains(&"my_counter".to_string()),
        "original name should not be exported when view renames it, got: {names:?}"
    );
}
