# Composite sampling with OpenTelemetry Rust

This example shows how to configure a rule-based
[`CompositeSampler`](https://github.com/open-telemetry/opentelemetry-specification/blob/main/specification/trace/sdk.md#compositesampler)
built from composable samplers. They need the
`experimental_trace_consistent_sampling` feature of `opentelemetry_sdk`.

## What This Example Does

The sampler applies the first matching rule:

1. Health checks (matched with a closure via `predicate_fn`) are never sampled.
2. Server spans that start a new trace are sampled at 50% and annotated with a
   `sampling.rule` attribute.
3. Everything else follows its parent's decision (`parent_threshold`). Other
   root spans are sampled at 1%.

For each span it prints the sampling decision and the outgoing `tracestate`.
Sampled spans carry the consistent-probability threshold in `ot=th:...`, which
downstream services and collectors use to keep sampling decisions consistent
and to estimate adjusted counts. Sampled spans are also exported to stdout.

## Usage

```shell
cargo run
```
