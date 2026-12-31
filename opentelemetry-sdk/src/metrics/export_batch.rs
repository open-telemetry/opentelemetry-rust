//! Splitting of collected metrics into export batches.
//!
//! The periodic readers use this to honor `maxExportBatchSize` from the
//! [metrics SDK specification][spec]: no batch handed to an exporter may hold
//! more than that many data points. A single metric can be spread over several
//! batches, in which case each batch carries a copy of its name, description,
//! unit, scope and resource.
//!
//! [spec]: https://opentelemetry.io/docs/specs/otel/metrics/sdk/#periodic-exporting-metricreader

use opentelemetry::otel_warn;

use super::data::{
    AggregatedMetrics, ExponentialHistogram, Gauge, Histogram, Metric, MetricData, ResourceMetrics,
    ScopeMetrics, Sum,
};

/// Environment variable for the maximum number of data points per export, see
/// [`OTEL_METRIC_EXPORT_MAX_BATCH_SIZE`](super::OTEL_METRIC_EXPORT_MAX_BATCH_SIZE).
///
/// Reads the variable for the periodic reader builders. Unset means no limit;
/// zero and unparsable values are ignored with a warning.
pub(crate) fn max_batch_size_from_env() -> Option<usize> {
    parse_max_batch_size(
        std::env::var(super::OTEL_METRIC_EXPORT_MAX_BATCH_SIZE)
            .ok()
            .as_deref(),
    )
}

/// Parses the value of `OTEL_METRIC_EXPORT_MAX_BATCH_SIZE`. Split from the
/// environment lookup so it can be tested without touching process state.
pub(crate) fn parse_max_batch_size(value: Option<&str>) -> Option<usize> {
    let value = value?;
    match value.trim().parse::<usize>() {
        Ok(size) if size > 0 => Some(size),
        _ => {
            otel_warn!(
                name: "PeriodicReader.InvalidMaxExportBatchSize",
                message = "OTEL_METRIC_EXPORT_MAX_BATCH_SIZE must be a positive integer. Ignoring it and exporting without a batch size limit.",
                value = value
            );
            None
        }
    }
}

/// Returns the total number of data points held by `rm`.
pub(crate) fn data_point_count(rm: &ResourceMetrics) -> usize {
    rm.scope_metrics
        .iter()
        .flat_map(|sm| sm.metrics.iter())
        .map(|m| aggregated_len(&m.data))
        .sum()
}

/// Moves the contents of `rm` into batches that each hold at most `max` data
/// points.
///
/// Data points keep their original order and every batch except the last one
/// is full. Metrics without data points are dropped. After the call `rm` no
/// longer holds any scope metrics.
pub(crate) fn split_into_batches(rm: &mut ResourceMetrics, max: usize) -> Vec<ResourceMetrics> {
    debug_assert!(max > 0, "the batch size must be positive");

    // Invariants: `current` is the batch being filled and `room` is how many
    // more data points it can take (always above zero between metrics, since a
    // full batch is pushed to `batches` right away). `scope_in_current` tells
    // whether the scope being walked already has an entry in `current`.
    let mut batches = Vec::new();
    let mut current = new_batch(rm);
    let mut room = max;

    for scope_metrics in std::mem::take(&mut rm.scope_metrics) {
        let ScopeMetrics { scope, metrics } = scope_metrics;
        // The scope is cloned once for every batch it appears in, because each
        // batch needs its own copy of it.
        let mut scope_in_current = false;

        for metric in metrics {
            let Metric {
                name,
                description,
                unit,
                data,
            } = metric;
            let total = aggregated_len(&data);
            if total == 0 {
                continue;
            }

            let mut chunks = split_aggregated(data, room, max).into_iter();
            let first = chunks.next().expect("a non-empty metric has a chunk");
            let mut chunk_len = aggregated_len(&first);
            let mut chunk = first;

            loop {
                if !scope_in_current {
                    current.scope_metrics.push(ScopeMetrics {
                        scope: scope.clone(),
                        metrics: Vec::new(),
                    });
                    scope_in_current = true;
                }
                current
                    .scope_metrics
                    .last_mut()
                    .expect("the scope was just added")
                    .metrics
                    .push(Metric {
                        name: name.clone(),
                        description: description.clone(),
                        unit: unit.clone(),
                        data: chunk,
                    });
                room -= chunk_len;

                match chunks.next() {
                    Some(next) => {
                        // More chunks follow, so the current batch is full.
                        batches.push(std::mem::replace(&mut current, new_batch(rm)));
                        room = max;
                        scope_in_current = false;
                        chunk_len = aggregated_len(&next);
                        chunk = next;
                    }
                    None => break,
                }
            }

            if room == 0 {
                batches.push(std::mem::replace(&mut current, new_batch(rm)));
                room = max;
                scope_in_current = false;
            }
        }
    }

    if !current.scope_metrics.is_empty() {
        batches.push(current);
    }
    batches
}

fn new_batch(rm: &ResourceMetrics) -> ResourceMetrics {
    ResourceMetrics {
        resource: rm.resource.clone(),
        scope_metrics: Vec::new(),
    }
}

fn aggregated_len(data: &AggregatedMetrics) -> usize {
    match data {
        AggregatedMetrics::F64(d) => metric_data_len(d),
        AggregatedMetrics::U64(d) => metric_data_len(d),
        AggregatedMetrics::I64(d) => metric_data_len(d),
    }
}

fn metric_data_len<T>(data: &MetricData<T>) -> usize {
    match data {
        MetricData::Gauge(g) => g.data_points.len(),
        MetricData::Sum(s) => s.data_points.len(),
        MetricData::Histogram(h) => h.data_points.len(),
        MetricData::ExponentialHistogram(h) => h.data_points.len(),
    }
}

fn split_aggregated(data: AggregatedMetrics, first: usize, max: usize) -> Vec<AggregatedMetrics> {
    match data {
        AggregatedMetrics::F64(d) => split_metric_data(d, first, max)
            .into_iter()
            .map(AggregatedMetrics::F64)
            .collect(),
        AggregatedMetrics::U64(d) => split_metric_data(d, first, max)
            .into_iter()
            .map(AggregatedMetrics::U64)
            .collect(),
        AggregatedMetrics::I64(d) => split_metric_data(d, first, max)
            .into_iter()
            .map(AggregatedMetrics::I64)
            .collect(),
    }
}

/// Splits `data` into pieces where the first holds at most `first` data points
/// and every following piece at most `max`.
fn split_metric_data<T>(data: MetricData<T>, first: usize, max: usize) -> Vec<MetricData<T>> {
    // Rebuilds one aggregation per chunk of data points, copying the other
    // (small, `Copy`) fields into every piece.
    macro_rules! split {
        ($variant:ident, $ty:ident { $($field:ident),* }, $agg:expr) => {{
            let $ty { data_points, $($field),* } = $agg;
            chunk(data_points, first, max)
                .into_iter()
                .map(|data_points| MetricData::$variant($ty { data_points, $($field),* }))
                .collect()
        }};
    }

    match data {
        MetricData::Gauge(g) => split!(Gauge, Gauge { start_time, time }, g),
        MetricData::Sum(s) => split!(
            Sum,
            Sum {
                start_time,
                time,
                temporality,
                is_monotonic
            },
            s
        ),
        MetricData::Histogram(h) => split!(
            Histogram,
            Histogram {
                start_time,
                time,
                temporality
            },
            h
        ),
        MetricData::ExponentialHistogram(h) => split!(
            ExponentialHistogram,
            ExponentialHistogram {
                start_time,
                time,
                temporality
            },
            h
        ),
    }
}

/// Splits `points` into consecutive pieces, the first holding at most `first`
/// items and the rest at most `max`.
fn chunk<P>(points: Vec<P>, first: usize, max: usize) -> Vec<Vec<P>> {
    // Data points that already fit are moved as they are, without copying them
    // into a new allocation.
    if points.len() <= first {
        return if points.is_empty() {
            Vec::new()
        } else {
            vec![points]
        };
    }
    let mut chunks = Vec::with_capacity(1 + points.len().saturating_sub(first) / max + 1);
    let mut iter = points.into_iter();
    let mut size = first;
    loop {
        let piece: Vec<P> = iter.by_ref().take(size).collect();
        if piece.is_empty() {
            break;
        }
        chunks.push(piece);
        size = max;
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::data::{ExponentialBucket, ExponentialHistogramDataPoint};
    use crate::metrics::data::{GaugeDataPoint, HistogramDataPoint, SumDataPoint};
    use crate::metrics::Temporality;
    use crate::Resource;
    use opentelemetry::{InstrumentationScope, KeyValue};
    use std::borrow::Cow;
    use std::time::SystemTime;

    fn sum_metric(name: &'static str, points: usize) -> Metric {
        Metric {
            name: Cow::Borrowed(name),
            description: Cow::Borrowed("description"),
            unit: Cow::Borrowed("1"),
            data: AggregatedMetrics::U64(MetricData::Sum(Sum {
                data_points: (0..points)
                    .map(|i| SumDataPoint {
                        attributes: vec![KeyValue::new("i", i as i64)],
                        value: i as u64,
                        exemplars: Vec::new(),
                    })
                    .collect(),
                start_time: SystemTime::UNIX_EPOCH,
                time: SystemTime::UNIX_EPOCH,
                temporality: Temporality::Delta,
                is_monotonic: true,
            })),
        }
    }

    fn gauge_metric(name: &'static str, points: usize) -> Metric {
        Metric {
            name: Cow::Borrowed(name),
            description: Cow::Borrowed(""),
            unit: Cow::Borrowed(""),
            data: AggregatedMetrics::F64(MetricData::Gauge(Gauge {
                data_points: (0..points)
                    .map(|i| GaugeDataPoint {
                        attributes: vec![KeyValue::new("i", i as i64)],
                        value: i as f64,
                        exemplars: Vec::new(),
                    })
                    .collect(),
                start_time: None,
                time: SystemTime::UNIX_EPOCH,
            })),
        }
    }

    fn histogram_metric(name: &'static str, points: usize) -> Metric {
        Metric {
            name: Cow::Borrowed(name),
            description: Cow::Borrowed(""),
            unit: Cow::Borrowed("ms"),
            data: AggregatedMetrics::I64(MetricData::Histogram(Histogram {
                data_points: (0..points)
                    .map(|i| HistogramDataPoint {
                        attributes: vec![KeyValue::new("i", i as i64)],
                        count: 1,
                        bounds: vec![1.0],
                        bucket_counts: vec![1, 0],
                        min: Some(i as i64),
                        max: Some(i as i64),
                        sum: i as i64,
                        exemplars: Vec::new(),
                    })
                    .collect(),
                start_time: SystemTime::UNIX_EPOCH,
                time: SystemTime::UNIX_EPOCH,
                temporality: Temporality::Cumulative,
            })),
        }
    }

    fn exp_histogram_metric(name: &'static str, points: usize) -> Metric {
        Metric {
            name: Cow::Borrowed(name),
            description: Cow::Borrowed(""),
            unit: Cow::Borrowed(""),
            data: AggregatedMetrics::F64(MetricData::ExponentialHistogram(ExponentialHistogram {
                data_points: (0..points)
                    .map(|i| ExponentialHistogramDataPoint {
                        attributes: vec![KeyValue::new("i", i as i64)],
                        count: 1,
                        min: None,
                        max: None,
                        sum: 0.0,
                        scale: 0,
                        zero_count: 0,
                        positive_bucket: ExponentialBucket {
                            offset: 0,
                            counts: vec![],
                        },
                        negative_bucket: ExponentialBucket {
                            offset: 0,
                            counts: vec![],
                        },
                        zero_threshold: 0.0,
                        exemplars: Vec::new(),
                    })
                    .collect(),
                start_time: SystemTime::UNIX_EPOCH,
                time: SystemTime::UNIX_EPOCH,
                temporality: Temporality::Delta,
            })),
        }
    }

    fn scope(name: &'static str, metrics: Vec<Metric>) -> ScopeMetrics {
        ScopeMetrics {
            scope: InstrumentationScope::builder(name).build(),
            metrics,
        }
    }

    fn resource_metrics(scopes: Vec<ScopeMetrics>) -> ResourceMetrics {
        ResourceMetrics {
            resource: Resource::builder_empty()
                .with_attribute(KeyValue::new("service.name", "test"))
                .build(),
            scope_metrics: scopes,
        }
    }

    /// Flattens batches to `(scope, metric, attribute i)` triples in order.
    fn flatten(batches: &[ResourceMetrics]) -> Vec<(String, String, i64)> {
        let mut out = Vec::new();
        for batch in batches {
            for sm in batch.scope_metrics() {
                for m in sm.metrics() {
                    let attrs: Vec<i64> = match m.data() {
                        AggregatedMetrics::U64(MetricData::Sum(s)) => s
                            .data_points()
                            .map(|p| first_attr(p.attributes()))
                            .collect(),
                        AggregatedMetrics::F64(MetricData::Gauge(g)) => g
                            .data_points()
                            .map(|p| first_attr(p.attributes()))
                            .collect(),
                        AggregatedMetrics::I64(MetricData::Histogram(h)) => h
                            .data_points()
                            .map(|p| first_attr(p.attributes()))
                            .collect(),
                        AggregatedMetrics::F64(MetricData::ExponentialHistogram(h)) => h
                            .data_points()
                            .map(|p| first_attr(p.attributes()))
                            .collect(),
                        _ => unreachable!("unexpected metric type in test"),
                    };
                    for a in attrs {
                        out.push((sm.scope().name().to_string(), m.name().to_string(), a));
                    }
                }
            }
        }
        out
    }

    fn first_attr<'a>(mut attrs: impl Iterator<Item = &'a KeyValue>) -> i64 {
        match attrs.next().expect("attribute present").value {
            opentelemetry::Value::I64(v) => v,
            ref other => panic!("unexpected value {other:?}"),
        }
    }

    fn sizes(batches: &[ResourceMetrics]) -> Vec<usize> {
        batches.iter().map(data_point_count).collect()
    }

    #[test]
    fn counts_data_points_across_scopes_and_types() {
        let rm = resource_metrics(vec![
            scope("a", vec![sum_metric("s", 3), gauge_metric("g", 2)]),
            scope(
                "b",
                vec![histogram_metric("h", 4), exp_histogram_metric("e", 1)],
            ),
        ]);
        assert_eq!(data_point_count(&rm), 10);
    }

    #[test]
    fn empty_input_produces_no_batches() {
        let mut rm = resource_metrics(vec![]);
        assert!(split_into_batches(&mut rm, 5).is_empty());

        let mut rm = resource_metrics(vec![scope("a", vec![sum_metric("s", 0)])]);
        assert!(split_into_batches(&mut rm, 5).is_empty());
    }

    #[test]
    fn single_batch_when_everything_fits() {
        let mut rm = resource_metrics(vec![scope("a", vec![sum_metric("s", 3)])]);
        let batches = split_into_batches(&mut rm, 3);
        assert_eq!(sizes(&batches), vec![3]);
        assert_eq!(batches[0].scope_metrics().count(), 1);
    }

    #[test]
    fn splits_one_metric_into_full_batches_and_a_remainder() {
        let mut rm = resource_metrics(vec![scope("a", vec![sum_metric("s", 7)])]);
        let batches = split_into_batches(&mut rm, 3);
        assert_eq!(sizes(&batches), vec![3, 3, 1]);
        let flat = flatten(&batches);
        let expected: Vec<_> = (0..7)
            .map(|i| ("a".to_string(), "s".to_string(), i))
            .collect();
        assert_eq!(flat, expected);
    }

    #[test]
    fn packs_small_metrics_together_and_keeps_order() {
        let mut rm = resource_metrics(vec![
            scope("a", vec![sum_metric("s1", 2), gauge_metric("g1", 2)]),
            scope(
                "b",
                vec![histogram_metric("h1", 3), exp_histogram_metric("e1", 2)],
            ),
        ]);
        let batches = split_into_batches(&mut rm, 4);
        assert_eq!(sizes(&batches), vec![4, 4, 1]);
        for b in &batches {
            assert!(data_point_count(b) <= 4);
        }

        let flat = flatten(&batches);
        let expected = vec![
            ("a", "s1", 0),
            ("a", "s1", 1),
            ("a", "g1", 0),
            ("a", "g1", 1),
            ("b", "h1", 0),
            ("b", "h1", 1),
            ("b", "h1", 2),
            ("b", "e1", 0),
            ("b", "e1", 1),
        ]
        .into_iter()
        .map(|(s, m, i)| (s.to_string(), m.to_string(), i))
        .collect::<Vec<_>>();
        assert_eq!(flat, expected);
    }

    #[test]
    fn metric_split_across_batches_repeats_scope_and_metadata() {
        let mut rm = resource_metrics(vec![scope("a", vec![sum_metric("s", 5)])]);
        let batches = split_into_batches(&mut rm, 2);
        assert_eq!(sizes(&batches), vec![2, 2, 1]);
        for batch in &batches {
            assert_eq!(
                batch
                    .resource()
                    .get(&"service.name".into())
                    .unwrap()
                    .as_str(),
                "test"
            );
            let scopes: Vec<_> = batch.scope_metrics().collect();
            assert_eq!(scopes.len(), 1);
            assert_eq!(scopes[0].scope().name(), "a");
            let metric = scopes[0].metrics().next().unwrap();
            assert_eq!(metric.name(), "s");
            assert_eq!(metric.description(), "description");
            assert_eq!(metric.unit(), "1");
        }
    }

    #[test]
    fn aggregation_fields_are_preserved_in_every_piece() {
        let mut rm = resource_metrics(vec![scope(
            "a",
            vec![
                sum_metric("s", 3),
                histogram_metric("h", 3),
                gauge_metric("g", 3),
            ],
        )]);
        let batches = split_into_batches(&mut rm, 2);
        let mut seen = 0;
        for batch in &batches {
            for sm in batch.scope_metrics() {
                for m in sm.metrics() {
                    seen += 1;
                    match m.data() {
                        AggregatedMetrics::U64(MetricData::Sum(s)) => {
                            assert_eq!(s.temporality(), Temporality::Delta);
                            assert!(s.is_monotonic());
                            assert_eq!(s.start_time(), SystemTime::UNIX_EPOCH);
                        }
                        AggregatedMetrics::I64(MetricData::Histogram(h)) => {
                            assert_eq!(h.temporality(), Temporality::Cumulative);
                            assert_eq!(h.data_points().next().unwrap().bounds().count(), 1);
                        }
                        AggregatedMetrics::F64(MetricData::Gauge(g)) => {
                            assert_eq!(g.start_time(), None);
                        }
                        _ => unreachable!(),
                    }
                }
            }
        }
        // 3 metrics of 3 points in batches of 2 gives 5 pieces for 9 points.
        assert_eq!(seen, 6);
        assert_eq!(sizes(&batches), vec![2, 2, 2, 2, 1]);
    }

    #[test]
    fn batch_size_of_one_emits_one_point_per_batch() {
        let mut rm = resource_metrics(vec![scope(
            "a",
            vec![sum_metric("s", 2), exp_histogram_metric("e", 2)],
        )]);
        let batches = split_into_batches(&mut rm, 1);
        assert_eq!(sizes(&batches), vec![1, 1, 1, 1]);
    }

    #[test]
    fn empty_metrics_are_skipped_without_wasting_room() {
        let mut rm = resource_metrics(vec![scope(
            "a",
            vec![
                sum_metric("empty", 0),
                sum_metric("s", 2),
                sum_metric("empty2", 0),
            ],
        )]);
        let batches = split_into_batches(&mut rm, 2);
        assert_eq!(sizes(&batches), vec![2]);
        assert_eq!(
            batches[0].scope_metrics().next().unwrap().metrics().count(),
            1
        );
    }

    #[test]
    fn exact_multiple_does_not_emit_a_trailing_empty_batch() {
        let mut rm = resource_metrics(vec![scope("a", vec![sum_metric("s", 6)])]);
        let batches = split_into_batches(&mut rm, 3);
        assert_eq!(sizes(&batches), vec![3, 3]);
    }

    #[test]
    fn metric_that_fits_is_moved_without_reallocating_its_points() {
        fn points_ptr(m: &Metric) -> *const SumDataPoint<u64> {
            let AggregatedMetrics::U64(MetricData::Sum(s)) = &m.data else {
                panic!("expected a u64 sum");
            };
            s.data_points.as_ptr()
        }

        let small = sum_metric("small", 2);
        let big = sum_metric("big", 5);
        let small_ptr = points_ptr(&small);
        let big_ptr = points_ptr(&big);
        let mut rm = resource_metrics(vec![scope("s", vec![small, big])]);

        // Batches of 3: "small" fits in the first one, "big" has to be split.
        let batches = split_into_batches(&mut rm, 3);
        let first = &batches[0].scope_metrics[0].metrics;
        assert_eq!(first[0].name, "small");
        assert_eq!(points_ptr(&first[0]), small_ptr);

        // A metric that fits exactly in an otherwise empty batch is moved too.
        let exact = sum_metric("exact", 3);
        let exact_ptr = points_ptr(&exact);
        let mut rm = resource_metrics(vec![scope("s", vec![exact])]);
        let batches = split_into_batches(&mut rm, 3);
        assert_eq!(
            points_ptr(&batches[0].scope_metrics[0].metrics[0]),
            exact_ptr
        );
        let _ = big_ptr;
    }

    #[test]
    fn source_is_drained() {
        let mut rm = resource_metrics(vec![scope("a", vec![sum_metric("s", 4)])]);
        let _ = split_into_batches(&mut rm, 2);
        assert!(rm.scope_metrics.is_empty());
    }

    #[test]
    fn max_batch_size_value_is_parsed() {
        assert_eq!(parse_max_batch_size(None), None);
        assert_eq!(parse_max_batch_size(Some("200")), Some(200));
        assert_eq!(parse_max_batch_size(Some(" 7 ")), Some(7));
        for bad in ["0", "-1", "abc", "", "1.5"] {
            assert_eq!(parse_max_batch_size(Some(bad)), None, "{bad:?} is ignored");
        }
    }
}
