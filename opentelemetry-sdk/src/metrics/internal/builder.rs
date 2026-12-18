use super::aggregate::{AggregateFns, AttributeSetFilter, Filter};
use super::{
    exponential_histogram::ExpoHistogram, histogram::Histogram, last_value::LastValue,
    precomputed_sum::PrecomputedSum, sum::Sum, AttributeBuildHasher, ExemplarSampler, Number,
    SharedFactory,
};
use crate::metrics::Temporality;
#[cfg(test)]
use std::sync::Arc;
use std::{collections::hash_map::RandomState, marker};

/// Builds aggregate functions
pub(crate) struct AggregateBuilder<T, S = RandomState> {
    /// The temporality used for the returned aggregate functions.
    temporality: Temporality,

    /// The attribute filter the aggregate function will use on the input of
    /// measurements.
    filter: AttributeSetFilter,

    /// Cardinality limit for the metric stream
    cardinality_limit: usize,

    /// Decides which measurements are eligible to become exemplars.
    ///
    /// Only the explicit-bucket histogram consumes this today; the other
    /// aggregations still emit empty exemplar lists.
    exemplars: ExemplarSampler,

    /// Creates the hasher used to look up attribute sets in each aggregation's
    /// value map
    make_hasher: SharedFactory<S>,

    _marker: marker::PhantomData<T>,
}

#[cfg(test)]
impl<T: Number> AggregateBuilder<T> {
    pub(crate) fn new(
        temporality: Temporality,
        filter: Option<Filter>,
        cardinality_limit: usize,
        exemplars: ExemplarSampler,
    ) -> Self {
        Self::with_hasher(
            temporality,
            filter,
            cardinality_limit,
            exemplars,
            Arc::new(RandomState::new),
        )
    }
}

impl<T: Number, S: AttributeBuildHasher> AggregateBuilder<T, S> {
    pub(crate) fn with_hasher(
        temporality: Temporality,
        filter: Option<Filter>,
        cardinality_limit: usize,
        exemplars: ExemplarSampler,
        make_hasher: SharedFactory<S>,
    ) -> Self {
        AggregateBuilder {
            temporality,
            filter: AttributeSetFilter::new(filter),
            cardinality_limit,
            exemplars,
            make_hasher,
            _marker: marker::PhantomData,
        }
    }

    /// Builds a last-value aggregate function input and output.
    pub(crate) fn last_value(&self, overwrite_temporality: Option<Temporality>) -> AggregateFns<T> {
        LastValue::new(
            overwrite_temporality.unwrap_or(self.temporality),
            self.filter.clone(),
            self.cardinality_limit,
            self.make_hasher.clone(),
        )
        .into()
    }

    /// Builds a precomputed sum aggregate function input and output.
    pub(crate) fn precomputed_sum(&self, monotonic: bool) -> AggregateFns<T> {
        PrecomputedSum::new(
            self.temporality,
            self.filter.clone(),
            monotonic,
            self.cardinality_limit,
            self.make_hasher.clone(),
        )
        .into()
    }

    /// Builds a sum aggregate function input and output.
    pub(crate) fn sum(&self, monotonic: bool) -> AggregateFns<T> {
        Sum::new(
            self.temporality,
            self.filter.clone(),
            monotonic,
            self.cardinality_limit,
            self.make_hasher.clone(),
        )
        .into()
    }

    /// Builds a histogram aggregate function input and output.
    pub(crate) fn explicit_bucket_histogram(
        &self,
        boundaries: Vec<f64>,
        record_min_max: bool,
        record_sum: bool,
    ) -> AggregateFns<T> {
        Histogram::new(
            self.temporality,
            self.filter.clone(),
            boundaries,
            record_min_max,
            record_sum,
            self.cardinality_limit,
            self.exemplars,
            self.make_hasher.clone(),
        )
        .into()
    }

    /// Builds an exponential histogram aggregate function input and output.
    pub(crate) fn exponential_bucket_histogram(
        &self,
        max_size: u32,
        max_scale: i8,
        record_min_max: bool,
        record_sum: bool,
    ) -> AggregateFns<T> {
        ExpoHistogram::new(
            self.temporality,
            self.filter.clone(),
            max_size,
            max_scale,
            record_min_max,
            record_sum,
            self.cardinality_limit,
            self.make_hasher.clone(),
        )
        .into()
    }
}
