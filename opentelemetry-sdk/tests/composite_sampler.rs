#![cfg(all(
    feature = "experimental_trace_consistent_sampling",
    feature = "testing"
))]

use opentelemetry::{
    trace::{
        Span, SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState, Tracer,
        TracerProvider,
    },
    Context, KeyValue,
};
use opentelemetry_sdk::trace::{
    ComposableSampler, CompositeSampler, IdGenerator, InMemorySpanExporter, SdkTracerProvider,
};

#[derive(Debug)]
struct FixedIdGenerator(TraceId);

impl IdGenerator for FixedIdGenerator {
    fn new_trace_id(&self) -> TraceId {
        self.0
    }
    fn new_span_id(&self) -> SpanId {
        SpanId::from(1)
    }
    fn is_random(&self) -> bool {
        true
    }
}

fn parent_threshold_sampler() -> CompositeSampler {
    CompositeSampler::new(ComposableSampler::parent_threshold(
        ComposableSampler::annotating(
            [KeyValue::new("sampling.rule", "root")],
            ComposableSampler::probability(0.5),
        ),
    ))
}

#[test]
fn root_threshold_propagates_to_local_and_remote_children() {
    for (randomness, sampled) in [(0x80000000000000_u128, true), (0x7fffffffffffff, false)] {
        let provider = SdkTracerProvider::builder()
            .with_id_generator(FixedIdGenerator(TraceId::from(randomness)))
            .with_sampler(parent_threshold_sampler())
            .build();
        let tracer = provider.tracer("composite-test");

        let root = tracer.start_with_context("root", &Context::new());
        assert_eq!(root.span_context().is_sampled(), sampled);
        assert_eq!(
            root.span_context().trace_state().get("ot"),
            sampled.then_some("th:8")
        );
        let parent = root.span_context().clone();

        let cx = Context::new().with_span(root);
        let child = tracer.start_with_context("child", &cx);
        assert_eq!(child.span_context().is_sampled(), sampled);
        assert_eq!(child.span_context().trace_state(), parent.trace_state());

        let remote_parent = Context::new().with_remote_span_context(SpanContext::new(
            parent.trace_id(),
            parent.span_id(),
            parent.trace_flags(),
            true,
            parent.trace_state().clone(),
        ));
        let remote_child = tracer.start_with_context("remote-child", &remote_parent);
        assert_eq!(remote_child.span_context().is_sampled(), sampled);
        assert_eq!(
            remote_child.span_context().trace_state(),
            parent.trace_state()
        );
    }
}

#[test]
fn sampled_parent_without_threshold_is_followed_without_th() {
    let provider = SdkTracerProvider::builder()
        .with_sampler(parent_threshold_sampler())
        .build();
    let cx = Context::new().with_remote_span_context(SpanContext::new(
        TraceId::from(1),
        SpanId::from(2),
        TraceFlags::SAMPLED | TraceFlags::RANDOM,
        true,
        TraceState::from_key_value([("ot", "rv:00000000000000"), ("vendor", "value")]).unwrap(),
    ));
    let span = provider
        .tracer("composite-test")
        .start_with_context("child", &cx);
    assert!(span.span_context().is_sampled());
    assert_eq!(
        span.span_context().trace_state().get("ot"),
        Some("rv:00000000000000")
    );
    assert_eq!(
        span.span_context().trace_state().get("vendor"),
        Some("value")
    );
}

#[test]
fn annotating_attributes_reach_exported_root_spans() {
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_id_generator(FixedIdGenerator(TraceId::from(0x80000000000000_u128)))
        .with_sampler(parent_threshold_sampler())
        .with_simple_exporter(exporter.clone())
        .build();
    let tracer = provider.tracer("composite-test");
    let root = tracer.start_with_context("root", &Context::new());
    let cx = Context::new().with_span(root);
    tracer.start_with_context("child", &cx).end();
    cx.span().end();

    let spans = exporter.get_finished_spans().unwrap();
    let rule = |name: &str| {
        spans
            .iter()
            .find(|s| s.name == name)
            .unwrap()
            .attributes
            .iter()
            .any(|kv| kv.key.as_str() == "sampling.rule")
    };
    assert!(rule("root"), "root sampler annotates root spans");
    assert!(!rule("child"), "children follow the parent threshold only");
}
