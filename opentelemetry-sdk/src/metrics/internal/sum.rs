use crate::metrics::data::{self, AggregatedMetrics, MetricData, SumDataPoint};
use crate::metrics::Temporality;
use opentelemetry::KeyValue;
#[cfg(feature = "experimental_metrics_bound_instruments")]
use std::sync::atomic::Ordering;
#[cfg(feature = "experimental_metrics_bound_instruments")]
use std::sync::Arc;

use super::aggregate::{AggregateTimeInitiator, AttributeSetFilter};
use super::{Aggregator, AtomicTracker, ComputeAggregation, Measure, Number};
use super::{AtomicallyUpdate, ValueMap};
use super::{AttributeBuildHasher, SharedFactory};
#[cfg(feature = "experimental_metrics_bound_instruments")]
use super::{BoundMeasure, NoopBoundMeasure, TrackerEntry};
use std::collections::hash_map::RandomState;

struct Increment<T>
where
    T: AtomicallyUpdate<T>,
{
    value: T::AtomicTracker,
}

impl<T> Aggregator for Increment<T>
where
    T: Number,
{
    type InitConfig = ();
    type PreComputedValue = T;

    fn create(_init: &()) -> Self {
        Self {
            value: T::new_atomic_tracker(T::default()),
        }
    }

    fn update(&self, value: T) {
        self.value.add(value)
    }

    fn clone_and_reset(&self, _: &()) -> Self {
        Self {
            value: T::new_atomic_tracker(self.value.get_and_reset_value()),
        }
    }
}

/// Pre-bound counter handle: writes go directly to a fixed `TrackerEntry` without
/// per-call attribute lookup. The `tracker` is either a dedicated entry for the
/// bound attribute set, or — if bind() hit the cardinality limit — the shared
/// overflow tracker. Either way, `call()` is a single atomic increment and a
/// release store; no map lookup, no lock acquisition.
#[cfg(feature = "experimental_metrics_bound_instruments")]
struct BoundSumHandle<T: Number> {
    tracker: Arc<TrackerEntry<Increment<T>>>,
}

#[cfg(feature = "experimental_metrics_bound_instruments")]
impl<T: Number> BoundMeasure<T> for BoundSumHandle<T> {
    fn call(&self, measurement: T) {
        // Mirror unbound Sum::call: ignore NaN and infinity so the cumulative
        // total can't be permanently corrupted (`x + NaN == NaN`).
        if !measurement.into_float().is_finite() {
            return;
        }
        self.tracker.aggregator.update(measurement);
        self.tracker.has_been_updated.store(true, Ordering::Release);
    }
}

#[cfg(feature = "experimental_metrics_bound_instruments")]
impl<T: Number> Drop for BoundSumHandle<T> {
    fn drop(&mut self) {
        self.tracker.bound_count.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Summarizes a set of measurements made as their arithmetic sum.
pub(crate) struct Sum<T: Number, S = RandomState> {
    value_map: ValueMap<Increment<T>, S>,
    init_time: AggregateTimeInitiator,
    temporality: Temporality,
    filter: AttributeSetFilter,
    monotonic: bool,
}

impl<T: Number, S: AttributeBuildHasher> Sum<T, S> {
    /// Returns an aggregator that summarizes a set of measurements as their
    /// arithmetic sum.
    ///
    /// Each sum is scoped by attributes and the aggregation cycle the measurements
    /// were made in.
    pub(crate) fn new(
        temporality: Temporality,
        filter: AttributeSetFilter,
        monotonic: bool,
        cardinality_limit: usize,
        make_hasher: SharedFactory<S>,
    ) -> Self {
        Sum {
            value_map: ValueMap::new((), cardinality_limit, make_hasher),
            init_time: AggregateTimeInitiator::default(),
            temporality,
            filter,
            monotonic,
        }
    }

    pub(crate) fn delta(&self, dest: Option<&mut MetricData<T>>) -> (usize, Option<MetricData<T>>) {
        let time = self.init_time.delta();
        let s_data = dest.and_then(|d| {
            if let MetricData::Sum(sum) = d {
                Some(sum)
            } else {
                None
            }
        });
        let mut new_agg = if s_data.is_none() {
            Some(data::Sum {
                data_points: vec![],
                start_time: time.start,
                time: time.current,
                temporality: Temporality::Delta,
                is_monotonic: self.monotonic,
            })
        } else {
            None
        };
        let s_data = s_data.unwrap_or_else(|| new_agg.as_mut().expect("present if s_data is none"));
        s_data.start_time = time.start;
        s_data.time = time.current;
        s_data.temporality = Temporality::Delta;
        s_data.is_monotonic = self.monotonic;

        self.value_map
            .collect_and_reset(&mut s_data.data_points, |attributes, aggr| SumDataPoint {
                attributes,
                value: aggr.value.get_and_reset_value(),
                exemplars: vec![],
            });

        (s_data.data_points.len(), new_agg.map(Into::into))
    }

    pub(crate) fn cumulative(
        &self,
        dest: Option<&mut MetricData<T>>,
    ) -> (usize, Option<MetricData<T>>) {
        let time = self.init_time.cumulative();
        let s_data = dest.and_then(|d| {
            if let MetricData::Sum(sum) = d {
                Some(sum)
            } else {
                None
            }
        });
        let mut new_agg = if s_data.is_none() {
            Some(data::Sum {
                data_points: vec![],
                start_time: time.start,
                time: time.current,
                temporality: Temporality::Cumulative,
                is_monotonic: self.monotonic,
            })
        } else {
            None
        };
        let s_data = s_data.unwrap_or_else(|| new_agg.as_mut().expect("present if s_data is none"));

        s_data.start_time = time.start;
        s_data.time = time.current;
        s_data.temporality = Temporality::Cumulative;
        s_data.is_monotonic = self.monotonic;

        self.value_map
            .collect_readonly(&mut s_data.data_points, |attributes, aggr| SumDataPoint {
                attributes,
                value: aggr.value.get_value(),
                exemplars: vec![],
            });

        (s_data.data_points.len(), new_agg.map(Into::into))
    }
}

impl<T, S> Measure<T> for Sum<T, S>
where
    T: Number,
    S: AttributeBuildHasher,
{
    fn call(&self, measurement: T, attrs: &[KeyValue]) {
        // Ignore NaN and infinity: `F64AtomicTracker::add`'s CAS loop computes
        // `current + NaN == NaN`, which would permanently poison the cumulative
        // total for the rest of the process's lifetime.
        if !measurement.into_float().is_finite() {
            return;
        }
        self.filter.apply(attrs, |filtered| {
            self.value_map.measure(measurement, filtered);
        })
    }

    #[cfg(feature = "experimental_metrics_bound_instruments")]
    fn bind(&self, attrs: &[KeyValue]) -> Box<dyn BoundMeasure<T>> {
        let mut bound_attrs = Vec::new();
        self.filter.apply(attrs, |filtered| {
            bound_attrs = filtered.to_vec();
        });
        match self.value_map.bind(&bound_attrs) {
            Some(tracker) => Box::new(BoundSumHandle { tracker }),
            // Trackers RwLock is poisoned — return a noop handle so writes
            // silently drop, mirroring `measure()`'s own poison handling.
            None => Box::new(NoopBoundMeasure::new()),
        }
    }
}

impl<T, S> ComputeAggregation for Sum<T, S>
where
    T: Number,
    S: AttributeBuildHasher,
{
    fn call(&self, dest: Option<&mut AggregatedMetrics>) -> (usize, Option<AggregatedMetrics>) {
        let data = dest.and_then(|d| T::extract_metrics_data_mut(d));
        let (len, new) = match self.temporality {
            Temporality::Delta => self.delta(data),
            _ => self.cumulative(data),
        };
        (len, new.map(T::make_aggregated_metrics))
    }

    fn remove(&self, attributes: &[KeyValue]) {
        self.value_map.remove(attributes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn nan_and_infinity_are_ignored() {
        let sum = Sum::<f64>::new(
            Temporality::Cumulative,
            AttributeSetFilter::new(None),
            false,
            2000,
            Arc::new(RandomState::new),
        );
        Measure::call(&sum, 1.0, &[]);
        Measure::call(&sum, f64::NAN, &[]);
        Measure::call(&sum, f64::INFINITY, &[]);
        Measure::call(&sum, f64::NEG_INFINITY, &[]);
        Measure::call(&sum, 2.0, &[]);

        let (count, dp) = ComputeAggregation::call(&sum, None);
        let dp = dp.unwrap();
        let AggregatedMetrics::F64(MetricData::Sum(dp)) = dp else {
            unreachable!()
        };
        assert_eq!(count, 1);
        assert_eq!(dp.data_points[0].value, 3.0);
        assert!(!dp.data_points[0].value.is_nan());
    }
}

#[cfg(all(test, feature = "experimental_metrics_bound_instruments"))]
mod bound_tests {
    use super::*;

    #[test]
    fn bound_nan_and_infinity_are_ignored() {
        let sum = Sum::<f64>::new(
            Temporality::Cumulative,
            AttributeSetFilter::new(None),
            false,
            2000,
            Arc::new(RandomState::new),
        );
        let attrs = [KeyValue::new("k", "v")];
        let bound = Measure::bind(&sum, &attrs);

        bound.call(1.0);
        bound.call(f64::NAN);
        bound.call(f64::INFINITY);
        bound.call(f64::NEG_INFINITY);
        bound.call(2.0);

        let (count, dp) = ComputeAggregation::call(&sum, None);
        let dp = dp.unwrap();
        let AggregatedMetrics::F64(MetricData::Sum(dp)) = dp else {
            unreachable!()
        };
        assert_eq!(count, 1);
        assert_eq!(dp.data_points[0].value, 3.0);
        assert!(!dp.data_points[0].value.is_nan());
        assert_eq!(dp.data_points[0].attributes, attrs.to_vec());
    }
}
