//! 56-bit consistent probability sampling primitives: [`Threshold`] and [`Randomness`].
//!
//! See the [TraceState probability sampling] specification.
//!
//! [TraceState probability sampling]: https://opentelemetry.io/docs/specs/otel/trace/tracestate-probability-sampling/

use opentelemetry::trace::TraceId;
use rand::{rngs, Rng, SeedableRng};
use std::cell::RefCell;
use std::fmt;

/// Number of hexadecimal digits in a fully specified threshold or randomness value.
const HEX_DIGITS: u32 = 14;

/// Number of bits per hexadecimal digit.
const HEX_BITS: u32 = 4;

/// 2^56: the number of distinct randomness values, and one past the largest threshold.
pub(crate) const MAX_ADJUSTED_COUNT: u64 = 1 << 56;

/// Mask selecting the least significant 56 bits.
const RANDOMNESS_MASK: u64 = MAX_ADJUSTED_COUNT - 1;

/// Smallest probability a [`Threshold`] can express: 2^-56.
const MIN_PROBABILITY: f64 = 1.0 / MAX_ADJUSTED_COUNT as f64;

/// Default number of significant hexadecimal digits used by [`Threshold::from_probability`].
const DEFAULT_PRECISION: u32 = 4;

/// A 56-bit rejection threshold `T`.
///
/// A span is sampled when its 56-bit [`Randomness`] value `R` satisfies `R >= T`, so lower
/// thresholds sample more spans. [`Threshold::ALWAYS_SAMPLE`] (`T = 0`) samples every span. There
/// is no "never sample" threshold: a sampler that wants to drop every span reports no threshold
/// (`None`) in its [`SamplingIntent`](crate::trace::SamplingIntent).
///
/// The threshold is encoded in the `th` sub-key of the OpenTelemetry `ot` TraceState entry. Its
/// [`Display`](fmt::Display) implementation produces that encoding.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Threshold(u64);

impl Threshold {
    /// The threshold that samples every span (`th:0`, probability 1.0).
    pub const ALWAYS_SAMPLE: Threshold = Threshold(0);

    /// Converts a sampling probability into a threshold, encoded with 4 significant
    /// hexadecimal digits plus whatever extra precision is needed near 0.0 and 1.0.
    ///
    /// - Probabilities `>= 1.0`, including positive infinity, return [`Threshold::ALWAYS_SAMPLE`].
    /// - Probabilities below `2^-56`, including zero, negative numbers and [`f64::NAN`], return
    ///   `None`: they cannot be expressed as a threshold and mean "never sample".
    ///
    /// See [`Threshold::from_probability_with_precision`] for the encoding.
    pub fn from_probability(probability: f64) -> Option<Self> {
        Self::from_probability_with_precision(probability, DEFAULT_PRECISION)
    }

    /// Converts a sampling probability into a threshold, rounded to `precision` significant
    /// hexadecimal digits.
    ///
    /// `precision` is clamped to `1..=14`. Probabilities whose threshold would start with
    /// leading `0` or `f` digits (very close to 1.0 or 0.0) automatically get one extra digit per
    /// leading digit, so the relative error stays small. This matches the encoding used by other
    /// OpenTelemetry SDKs, e.g. `0.5 → th:8`, `1/3 → th:aaab`, `0.1 → th:e666`.
    ///
    /// Out-of-range probabilities are handled as in [`Threshold::from_probability`].
    pub fn from_probability_with_precision(probability: f64, precision: u32) -> Option<Self> {
        if probability >= 1.0 {
            return Some(Self::ALWAYS_SAMPLE);
        }
        if probability.is_nan() || probability < MIN_PROBABILITY {
            return None;
        }

        // `p` and `1 - p` are both normal here, so the frexp exponents are well defined.
        let precision = precision.clamp(1, HEX_DIGITS) as i32;
        let extra_for_p = frexp_exponent(probability) / -(HEX_BITS as i32);
        let extra_for_q = frexp_exponent(1.0 - probability) / -(HEX_BITS as i32);
        let digits = (precision + extra_for_p.max(extra_for_q)).min(HEX_DIGITS as i32) as u32;

        let scaled = (probability * MAX_ADJUSTED_COUNT as f64).round() as u64;
        let mut threshold = MAX_ADJUSTED_COUNT - scaled;

        let shift = HEX_BITS * (HEX_DIGITS - digits);
        if shift != 0 {
            let half = 1u64 << (shift - 1);
            threshold = ((threshold + half) >> shift) << shift;
        }

        // Rounding never reaches 2^56 for probabilities >= 2^-56, but keep the invariant explicit.
        (threshold < MAX_ADJUSTED_COUNT).then_some(Threshold(threshold))
    }

    /// Parses the value of a `th` sub-key: 1 to 14 lowercase hexadecimal digits, with omitted
    /// trailing digits treated as zeros. Returns `None` for malformed input.
    pub fn from_th_value(th: &str) -> Option<Self> {
        if th.is_empty() || th.len() > HEX_DIGITS as usize || !is_lower_hex(th) {
            return None;
        }
        let value = u64::from_str_radix(th, 16).ok()?;
        Some(Threshold(
            value << (HEX_BITS * (HEX_DIGITS - th.len() as u32)),
        ))
    }

    /// Returns `true` if a span with the given randomness is sampled at this threshold
    /// (`R >= T`).
    #[inline]
    pub fn should_sample(&self, randomness: Randomness) -> bool {
        randomness.0 >= self.0
    }

    /// The sampling probability this threshold represents: `(2^56 - T) / 2^56`.
    pub fn probability(&self) -> f64 {
        (MAX_ADJUSTED_COUNT - self.0) as f64 / MAX_ADJUSTED_COUNT as f64
    }
}

impl Threshold {
    /// Encodes the threshold as a `th` sub-key value into `buf`, without allocating.
    pub(crate) fn encode(self, buf: &mut [u8; HEX_DIGITS as usize]) -> &str {
        if self.0 == 0 {
            return "0";
        }
        let len = HEX_DIGITS as usize - (self.0.trailing_zeros() / HEX_BITS) as usize;
        encode_hex(self.0, buf, len)
    }
}

impl fmt::Display for Threshold {
    /// Formats the threshold as a `th` sub-key value: `0`, or the 14-digit lowercase hex value
    /// with trailing zeros removed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.encode(&mut [0; HEX_DIGITS as usize]))
    }
}

impl fmt::Debug for Threshold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Threshold")
            .field("th", &self.to_string())
            .field("probability", &self.probability())
            .finish()
    }
}

/// A 56-bit randomness value `R` used to make consistent sampling decisions.
///
/// It comes from the `rv` sub-key of the OpenTelemetry `ot` TraceState entry when present, and
/// otherwise from the least significant 56 bits of the trace ID. Compare it with a threshold using
/// [`Threshold::should_sample`].
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Randomness(u64);

impl Randomness {
    /// Takes the least significant 56 bits (7 bytes) of the trace ID.
    pub(crate) fn from_trace_id(trace_id: TraceId) -> Self {
        let bytes = trace_id.to_bytes();
        let mut low = [0u8; 8];
        low[1..].copy_from_slice(&bytes[9..]);
        Randomness(u64::from_be_bytes(low))
    }

    /// Parses the value of an `rv` sub-key: exactly 14 lowercase hexadecimal digits.
    pub(crate) fn from_rv_value(rv: &str) -> Option<Self> {
        if rv.len() != HEX_DIGITS as usize || !is_lower_hex(rv) {
            return None;
        }
        u64::from_str_radix(rv, 16).ok().map(Randomness)
    }

    /// A fresh, uniformly distributed 56-bit value, for decisions whose threshold is not
    /// reliable for adjusted-count estimation.
    pub(crate) fn random() -> Self {
        CURRENT_RNG.with(|rng| Randomness(rng.borrow_mut().random::<u64>() & RANDOMNESS_MASK))
    }
}

impl Randomness {
    /// Encodes the randomness as an `rv` sub-key value into `buf`, without allocating.
    fn encode(self, buf: &mut [u8; HEX_DIGITS as usize]) -> &str {
        encode_hex(self.0, buf, HEX_DIGITS as usize)
    }
}

impl fmt::Display for Randomness {
    /// Formats the randomness as an `rv` sub-key value: 14 lowercase hex digits.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.encode(&mut [0; HEX_DIGITS as usize]))
    }
}

impl fmt::Debug for Randomness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Randomness")
            .field(&self.to_string())
            .finish()
    }
}

thread_local! {
    static CURRENT_RNG: RefCell<rngs::SmallRng> = RefCell::new(rngs::SmallRng::from_os_rng());
}

/// The binary exponent `e` such that `f = m * 2^e` with `0.5 <= m < 1`, as returned by C's
/// `frexp`. Only valid for positive normal values.
fn frexp_exponent(f: f64) -> i32 {
    ((f.to_bits() >> 52) & 0x7ff) as i32 - 1022
}

/// Writes the 56-bit `value` as 14 zero-padded lowercase hex digits into `buf` and returns the
/// first `len` of them.
fn encode_hex(value: u64, buf: &mut [u8; HEX_DIGITS as usize], len: usize) -> &str {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut v = value;
    for byte in buf.iter_mut().rev() {
        *byte = DIGITS[(v & 0xf) as usize];
        v >>= HEX_BITS;
    }
    // Every byte is an ASCII hex digit.
    std::str::from_utf8(&buf[..len]).unwrap_or_default()
}

fn is_lower_hex(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
impl Threshold {
    pub(crate) fn raw(self) -> u64 {
        self.0
    }
}

#[cfg(test)]
impl Randomness {
    pub(crate) fn from_raw(value: u64) -> Self {
        assert!(value < MAX_ADJUSTED_COUNT);
        Randomness(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_probability_reference_vectors() {
        let cases: [(f64, Option<u64>, &str); 19] = [
            (0.5, Some(0x80000000000000), "8"),
            (1.0 / 3.0, Some(0xaaab0000000000), "aaab"),
            (2.0 / 3.0, Some(0x55550000000000), "5555"),
            (0.1, Some(0xe6660000000000), "e666"),
            (1.0 / 256.0, Some(0xff000000000000), "ff"),
            (1.0 / 65536.0, Some(0xffff0000000000), "ffff"),
            (1.0 / 1048576.0, Some(0xfffff000000000), "fffff"),
            (0.25, Some(0xc0000000000000), "c"),
            (1.0, Some(0), "0"),
            (1.5, Some(0), "0"),
            (MIN_PROBABILITY, Some(RANDOMNESS_MASK), "ffffffffffffff"),
            (f64::from_bits(MIN_PROBABILITY.to_bits() - 1), None, ""),
            (
                f64::from_bits(MIN_PROBABILITY.to_bits() + 1),
                Some(RANDOMNESS_MASK),
                "ffffffffffffff",
            ),
            (
                f64::from_bits(1.0_f64.to_bits() - 1),
                Some(8),
                "00000000000008",
            ),
            (
                f64::from_bits(1.0_f64.to_bits() - 2),
                Some(16),
                "0000000000001",
            ),
            (0.0001, Some(0xfff97240000000), "fff9724"),
            (0.5 + 1.0 / 131072.0, Some(0x80000000000000), "8"),
            (0.5 - 1.0 / 131072.0, Some(0x80010000000000), "8001"),
            (f64::INFINITY, Some(0), "0"),
        ];
        for (probability, want, want_th) in cases {
            let got = Threshold::from_probability(probability);
            assert_eq!(got.map(Threshold::raw), want, "probability {probability}");
            if let Some(th) = got {
                assert_eq!(th.to_string(), want_th, "probability {probability}");
            }
        }
    }

    #[test]
    fn from_probability_never_samples_out_of_range() {
        for p in [0.0, -0.0, -1.0, f64::NAN, f64::NEG_INFINITY, 1e-18] {
            assert_eq!(Threshold::from_probability(p), None, "probability {p}");
        }
    }

    #[test]
    fn from_probability_with_precision_clamps_and_rounds() {
        let th = |p, digits| {
            Threshold::from_probability_with_precision(p, digits)
                .unwrap()
                .to_string()
        };
        assert_eq!(th(1.0 / 3.0, 1), "b");
        assert_eq!(th(1.0 / 3.0, 0), "b", "precision 0 clamps to 1");
        // `1.0 / 3.0` as an f64 is slightly below 1/3, so the exact threshold ends in `c`.
        assert_eq!(th(1.0 / 3.0, 14), "aaaaaaaaaaaaac");
        assert_eq!(
            th(1.0 / 3.0, 99),
            "aaaaaaaaaaaaac",
            "precision clamps to 14"
        );
    }

    #[test]
    fn threshold_is_monotone_and_round_trips_across_precision_boundaries() {
        let mut probabilities = vec![0.0, 1.0];
        for exponent in 1..=56 {
            let p = 2.0_f64.powi(-exponent);
            for bits in [p.to_bits() - 1, p.to_bits(), p.to_bits() + 1] {
                let p = f64::from_bits(bits);
                probabilities.extend([p, 1.0 - p]);
            }
        }
        probabilities.sort_by(f64::total_cmp);

        let mut previous = MAX_ADJUSTED_COUNT;
        for p in probabilities {
            let raw = Threshold::from_probability(p).map_or(MAX_ADJUSTED_COUNT, Threshold::raw);
            assert!(raw <= previous, "threshold increased at {p}");
            previous = raw;
            if let Some(th) = Threshold::from_probability(p) {
                assert_eq!(Threshold::from_th_value(&th.to_string()), Some(th), "p={p}");
                let r = |v| Randomness::from_raw(v);
                assert!(th.should_sample(r(th.raw())), "R == T samples, p={p}");
                assert!(th.should_sample(r(RANDOMNESS_MASK)), "max R samples, p={p}");
                if th.raw() > 0 {
                    assert!(!th.should_sample(r(th.raw() - 1)), "R < T drops, p={p}");
                }
            }
        }
    }

    #[test]
    fn from_th_value_parsing() {
        let cases = [
            ("0", Some(0)),
            ("8", Some(0x80000000000000)),
            ("08", Some(0x08000000000000)),
            ("ffffffffffffff", Some(RANDOMNESS_MASK)),
            ("", None),
            ("fffffffffffffff", None),
            ("F", None),
            ("g", None),
            ("-1", None),
            ("+1", None),
            (" 8", None),
        ];
        for (input, want) in cases {
            assert_eq!(
                Threshold::from_th_value(input).map(Threshold::raw),
                want,
                "th:{input}"
            );
        }
    }

    #[test]
    fn threshold_probability_and_formatting() {
        let half = Threshold::from_th_value("8").unwrap();
        assert_eq!(half.probability(), 0.5);
        assert_eq!(Threshold::ALWAYS_SAMPLE.probability(), 1.0);
        assert_eq!(Threshold::ALWAYS_SAMPLE.to_string(), "0");
        assert_eq!(
            format!("{half:?}"),
            r#"Threshold { th: "8", probability: 0.5 }"#
        );
    }

    #[test]
    fn randomness_from_trace_id_uses_low_56_bits() {
        let r = Randomness::from_trace_id(TraceId::from(0xffff_ffff_ffff_ffff_ff12_3456_789a_bcde));
        assert_eq!(r.to_string(), "123456789abcde");
        let r = Randomness::from_trace_id(TraceId::from(0));
        assert_eq!(r.to_string(), "00000000000000");
        assert_eq!(format!("{r:?}"), r#"Randomness("00000000000000")"#);
    }

    #[test]
    fn rv_value_parsing() {
        let cases = [
            ("0123456789abcd", Some("0123456789abcd")),
            ("ffffffffffffff", Some("ffffffffffffff")),
            ("00000000000000", Some("00000000000000")),
            ("0123456789abc", None),
            ("0123456789abcde", None),
            ("0123456789abcg", None),
            ("FFFFFFFFFFFFFF", None),
            ("é123456789abcd", None),
            ("", None),
        ];
        for (input, want) in cases {
            assert_eq!(
                Randomness::from_rv_value(input).map(|r| r.to_string()),
                want.map(str::to_string),
                "rv:{input}"
            );
        }
    }

    #[test]
    fn random_randomness_stays_within_56_bits() {
        for _ in 0..1000 {
            assert!(Randomness::random().0 < MAX_ADJUSTED_COUNT);
        }
    }
}
