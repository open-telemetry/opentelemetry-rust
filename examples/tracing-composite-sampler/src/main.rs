//! Configures a rule-based composite sampler and shows the decision it makes for a few spans.

use opentelemetry::{
    trace::{
        Span, SpanContext, SpanId, SpanKind, TraceContextExt, TraceFlags, TraceId, TraceState,
        Tracer, TracerProvider as _,
    },
    Context, KeyValue,
};
use opentelemetry_sdk::trace::{
    predicate_fn, AllPredicate, AlwaysMatchPredicate, ComposableSampler, CompositeSampler,
    ParentKind, ParentPredicate, SamplingPredicate, SamplingRule, SdkTracerProvider,
    SpanKindPredicate,
};
use opentelemetry_stdout::SpanExporter;

fn sampler() -> CompositeSampler {
    CompositeSampler::new(ComposableSampler::rule_based([
        // 1. Never sample health checks, whatever the parent decided.
        SamplingRule::new(
            predicate_fn("is_health_check", |params| {
                params.name().starts_with("GET /health")
            }),
            ComposableSampler::AlwaysOff,
        ),
        // 2. Sample half of the server requests that start a new trace in this service, and
        //    tag them so the rule that sampled them is visible in the exported span.
        SamplingRule::new(
            AllPredicate::new([
                Box::new(ParentPredicate::new([ParentKind::Root])) as Box<dyn SamplingPredicate>,
                Box::new(SpanKindPredicate::new([SpanKind::Server])),
            ]),
            ComposableSampler::annotating(
                [KeyValue::new("sampling.rule", "root-server-50pct")],
                ComposableSampler::probability(0.5),
            ),
        ),
        // 3. Everything else follows its parent. Other root spans are sampled at 1%.
        SamplingRule::new(
            AlwaysMatchPredicate,
            ComposableSampler::parent_threshold(ComposableSampler::probability(0.01)),
        ),
    ]))
}

fn report(span: &impl Span) {
    let sc = span.span_context();
    println!(
        "  sampled={:<5} tracestate={:?}",
        sc.is_sampled(),
        sc.trace_state().header()
    );
}

fn main() {
    let provider = SdkTracerProvider::builder()
        .with_sampler(sampler())
        .with_simple_exporter(SpanExporter::default())
        .build();
    let tracer = provider.tracer("composite-sampler-example");

    println!("Health check (rule 1):");
    let span = tracer
        .span_builder("GET /health")
        .with_kind(SpanKind::Server)
        .start(&tracer);
    report(&span);
    drop(span);

    println!("Root server spans (rule 2, about half are sampled):");
    for _ in 0..4 {
        let span = tracer
            .span_builder("GET /orders")
            .with_kind(SpanKind::Server)
            .start(&tracer);
        report(&span);
    }

    println!("Server span with a sampled remote parent at 25% (rule 3 propagates th):");
    let remote_parent = Context::new().with_remote_span_context(SpanContext::new(
        TraceId::from(0x5bd9_0000_0000_0000_00ff_ffff_ffff_ffff),
        SpanId::from(1),
        TraceFlags::SAMPLED | TraceFlags::RANDOM,
        true,
        TraceState::from_key_value([("ot", "th:c")]).unwrap(),
    ));
    let span = tracer
        .span_builder("GET /orders/42")
        .with_kind(SpanKind::Server)
        .start_with_context(&tracer, &remote_parent);
    report(&span);
    drop(span);

    provider
        .shutdown()
        .expect("TracerProvider should shutdown successfully");
}
