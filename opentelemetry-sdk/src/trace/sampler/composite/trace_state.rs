//! Parsing and serialization of the OpenTelemetry `ot` TraceState entry.
//!
//! See [TraceState handling](https://opentelemetry.io/docs/specs/otel/trace/tracestate-handling/).

use super::threshold::{Randomness, Threshold};
use std::fmt;

/// The TraceState key reserved for OpenTelemetry.
pub(crate) const OTEL_TRACE_STATE_KEY: &str = "ot";

/// The maximum length of a W3C TraceState list-member value.
pub(crate) const MAX_VALUE_LEN: usize = 256;

/// The parsed contents of an `ot` TraceState value.
///
/// Parsing is lenient but normalizing, so that the sampler never propagates data downstream
/// readers could interpret differently:
///
/// - The first `th` sub-key is the threshold (`None` if malformed). Every `th` is consumed: the
///   sampler decides which threshold, if any, is written back.
/// - The first `rv` sub-key is the explicit randomness. A malformed first `rv` is discarded along
///   with all later duplicates.
/// - Other sub-keys are kept in order if well formed (`[a-z][a-z0-9]*:[A-Za-z0-9._-]*`), duplicate
///   keys keep only the first well-formed occurrence. Empty fields are dropped.
#[derive(Debug, Default)]
pub(crate) struct OtelTraceState<'a> {
    original: Option<&'a str>,
    threshold: Option<Threshold>,
    randomness: Option<Randomness>,
    /// The validated `rv` value, re-emitted verbatim when serializing.
    rv_value: Option<&'a str>,
}

impl<'a> OtelTraceState<'a> {
    /// Parses the value of the `ot` TraceState entry, if any.
    ///
    /// Only `th` and `rv` are extracted here, the remaining sub-keys are filtered lazily when
    /// serializing.
    pub(crate) fn parse(value: Option<&'a str>) -> Self {
        let Some(original) = value else {
            return Self::default();
        };
        let mut parsed = OtelTraceState {
            original: Some(original),
            ..Self::default()
        };
        let mut seen_th = false;
        let mut seen_rv = false;
        for field in original.split(';') {
            if let Some(th) = field.strip_prefix("th:") {
                if !seen_th {
                    seen_th = true;
                    parsed.threshold = Threshold::from_th_value(th);
                }
            } else if let Some(rv) = field.strip_prefix("rv:") {
                if !seen_rv {
                    seen_rv = true;
                    parsed.randomness = Randomness::from_rv_value(rv);
                    parsed.rv_value = parsed.randomness.map(|_| rv);
                }
            }
        }
        parsed
    }

    /// The threshold carried by the `th` sub-key, if present and well formed.
    pub(crate) fn threshold(&self) -> Option<Threshold> {
        self.threshold
    }

    /// The explicit randomness carried by the `rv` sub-key, if present and well formed.
    pub(crate) fn randomness(&self) -> Option<Randomness> {
        self.randomness
    }

    /// Serializes the `ot` value with the given threshold, in `th;rv;rest` order. `None` omits
    /// `th`. The result is empty if there is nothing to encode.
    pub(crate) fn serialize(&self, threshold: Option<Threshold>) -> String {
        let capacity = self.original.map_or(0, str::len) + threshold.map_or(0, |_| 18);
        let mut out = String::with_capacity(capacity);
        let _ = self.write_to(threshold, &mut out);
        out
    }

    /// Returns `true` if [`serialize`](Self::serialize) would produce exactly `expected`, without
    /// allocating. An absent entry (`None`) matches an empty serialization.
    pub(crate) fn serializes_to(
        &self,
        expected: Option<&str>,
        threshold: Option<Threshold>,
    ) -> bool {
        let mut matcher = Matcher::new(expected.unwrap_or_default());
        let _ = self.write_to(threshold, &mut matcher);
        matcher.matched()
    }

    /// Writes the serialized value to `out`. Every writer used here is infallible, so callers
    /// ignore the result.
    fn write_to(&self, threshold: Option<Threshold>, out: &mut impl fmt::Write) -> fmt::Result {
        let mut separator = "";
        if let Some(th) = threshold {
            out.write_str("th:")?;
            out.write_str(th.encode(&mut [0; 14]))?;
            separator = ";";
        }
        if let Some(rv) = self.rv_value {
            out.write_str(separator)?;
            out.write_str("rv:")?;
            out.write_str(rv)?;
            separator = ";";
        }
        for field in rest_fields(self.original.unwrap_or_default()) {
            out.write_str(separator)?;
            out.write_str(field.as_ref())?;
            separator = ";";
        }
        Ok(())
    }
}

/// The well-formed sub-keys of `original` other than `th` and `rv`, keeping the first occurrence
/// of each key.
fn rest_fields(original: &str) -> impl Iterator<Item = SubField<'_>> {
    let fields = move || {
        original
            .split(';')
            .filter_map(|field| SubField::try_from(field).ok())
    };
    fields().enumerate().filter_map(move |(index, field)| {
        let duplicate = fields()
            .take(index)
            .any(|earlier| earlier.key() == field.key());
        (!duplicate).then_some(field)
    })
}

/// Compares written fragments against an expected string. Writing never fails: a mismatch is
/// recorded and reported by [`matched`](Matcher::matched).
struct Matcher<'a> {
    /// The part of the expected string not yet matched.
    remaining: &'a str,
    mismatched: bool,
}

impl<'a> Matcher<'a> {
    fn new(expected: &'a str) -> Self {
        Matcher {
            remaining: expected,
            mismatched: false,
        }
    }

    /// Returns `true` if everything written so far equals the whole expected string.
    fn matched(&self) -> bool {
        !self.mismatched && self.remaining.is_empty()
    }
}

impl fmt::Write for Matcher<'_> {
    fn write_str(&mut self, fragment: &str) -> fmt::Result {
        if !self.mismatched {
            match self.remaining.strip_prefix(fragment) {
                Some(rest) => self.remaining = rest,
                None => self.mismatched = true,
            }
        }
        Ok(())
    }
}

/// A well-formed OpenTelemetry sub-field other than `th` and `rv`:
/// `[a-z][a-z0-9]*:[A-Za-z0-9._-]*`.
///
/// W3C TraceState values permit a wider character set than OpenTelemetry sub-fields allow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SubField<'a> {
    field: &'a str,
    key_len: usize,
}

impl<'a> SubField<'a> {
    /// The sub-field's key, the part before the first `:`.
    fn key(&self) -> &'a str {
        &self.field[..self.key_len]
    }
}

/// A sub-field that is malformed, or is the reserved `th` or `rv`.
#[derive(Debug)]
struct InvalidSubField;

impl<'a> TryFrom<&'a str> for SubField<'a> {
    type Error = InvalidSubField;

    fn try_from(field: &'a str) -> Result<Self, Self::Error> {
        let (key, value) = field.split_once(':').ok_or(InvalidSubField)?;
        let key_ok = key != "th"
            && key != "rv"
            && key.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            && key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
        let value_ok = value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if key_ok && value_ok {
            Ok(SubField {
                field,
                key_len: key.len(),
            })
        } else {
            Err(InvalidSubField)
        }
    }
}

impl AsRef<str> for SubField<'_> {
    fn as_ref(&self) -> &str {
        self.field
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_reads_threshold_and_randomness() {
        let cases = [
            ("th:8;rv:0123456789abcd", Some("8"), Some("0123456789abcd")),
            ("rv:0123456789abcd;th:8", Some("8"), Some("0123456789abcd")),
            (
                "foo:bar;th:c;rv:0123456789abcd",
                Some("c"),
                Some("0123456789abcd"),
            ),
            ("th:8;th:c", Some("8"), None),
            ("th:xyz;th:8", None, None),
            ("th:", None, None),
            (
                "rv:0123456789abcd;rv:ffffffffffffff",
                None,
                Some("0123456789abcd"),
            ),
            ("rv:bad;rv:0123456789abcd", None, None),
            ("rv:0123456789ABCD", None, None),
            ("rv:0123456789abcd:x", None, None),
            ("foo:bar|rv:0123456789abcd", None, None),
            ("", None, None),
        ];
        for (input, th, rv) in cases {
            let ot = OtelTraceState::parse(Some(input));
            assert_eq!(
                ot.threshold().map(|t| t.to_string()).as_deref(),
                th,
                "th of {input:?}"
            );
            assert_eq!(
                ot.randomness().map(|r| r.to_string()).as_deref(),
                rv,
                "rv of {input:?}"
            );
        }
    }

    #[test]
    fn serialize_normalizes_and_orders_th_rv_rest() {
        let th8 = Threshold::from_th_value("8");
        let cases = [
            ("empty adds th", "", th8, "th:8"),
            ("empty without th", "", None, ""),
            (
                "erases every threshold",
                "th:0;rv:0123456789abcd;th:f;foo:bar",
                None,
                "rv:0123456789abcd;foo:bar",
            ),
            ("normalizes empty fields", ";th:0;;foo:bar;", th8, "th:8;foo:bar"),
            (
                "preserves unknown subkeys",
                "newkey:ABC_-.;th:bad",
                th8,
                "th:8;newkey:ABC_-.",
            ),
            (
                "discards malformed unrelated subfields",
                "foo:bar ;bad_key:value;Upper:value;9key:value;missingcolon;multi:bad:value;good1:ABC_-.;empty:",
                th8,
                "th:8;good1:ABC_-.;empty:",
            ),
            (
                "rv moves after th",
                "path:0;rv:0123456789abcd",
                th8,
                "th:8;rv:0123456789abcd;path:0",
            ),
            (
                "existing th is replaced",
                "rv:0123456789abcd;th:0ad;other:value",
                Threshold::from_th_value("0e1"),
                "th:0e1;rv:0123456789abcd;other:value",
            ),
            (
                "discards malformed rv",
                "rv:0123456789abc;foo:bar",
                th8,
                "th:8;foo:bar",
            ),
            ("discards empty rv", "rv:;foo:bar", th8, "th:8;foo:bar"),
            (
                "malformed first rv discards later valid rv",
                "rv:bad;rv:0123456789abcd;foo:bar",
                th8,
                "th:8;foo:bar",
            ),
            (
                "valid first rv discards later duplicates",
                "rv:0123456789abcd;rv:bad;foo:bar",
                th8,
                "th:8;rv:0123456789abcd;foo:bar",
            ),
            (
                "duplicate unrelated subkeys keep first",
                "foo:a;bar:1;foo:b;bar:2",
                th8,
                "th:8;foo:a;bar:1",
            ),
            (
                "malformed first unrelated subkey does not block later valid one",
                "foo:bad*val;foo:good;foo:dup",
                th8,
                "th:8;foo:good",
            ),
        ];
        for (name, input, threshold, want) in cases {
            let ot = OtelTraceState::parse(Some(input));
            assert_eq!(ot.serialize(threshold), want, "case: {name}");
            assert_eq!(
                ot.serializes_to(Some(input), threshold),
                input == want,
                "case: {name}"
            );
        }
    }

    #[test]
    fn serializes_to_detects_canonical_values() {
        let th8 = Threshold::from_th_value("8");
        for (input, threshold, want) in [
            ("th:8;rv:0123456789abcd;foo:bar", th8, true),
            ("th:8", th8, true),
            ("th:8", None, false),
            ("th:80", th8, false),
            ("rv:0123456789abcd;th:8", th8, false),
            ("th:8;foo:bar;rv:0123456789abcd", th8, false),
            ("th:8;foo:bar;foo:baz", th8, false),
            ("th:8;foo:bar;", th8, false),
            ("foo:bar", None, true),
            ("foo:bar", th8, false),
            ("th:8;foo", th8, false),
        ] {
            let ot = OtelTraceState::parse(Some(input));
            assert_eq!(
                ot.serializes_to(Some(input), threshold),
                want,
                "{input} with {threshold:?}"
            );
        }
    }

    #[test]
    fn serializes_to_compares_against_another_value() {
        let th8 = Threshold::from_th_value("8");
        let ot = OtelTraceState::parse(Some("th:0;foo:bar"));
        for (expected, threshold, want) in [
            (Some("th:8;foo:bar"), th8, true),
            (Some("th:0;foo:bar"), th8, false),
            (Some("foo:bar"), None, true),
            (None, None, false),
            (Some(""), None, false),
        ] {
            assert_eq!(
                ot.serializes_to(expected, threshold),
                want,
                "{expected:?} with {threshold:?}"
            );
        }
        let empty = OtelTraceState::parse(Some("th:bad"));
        assert!(empty.serializes_to(None, None), "nothing to encode");
        assert!(empty.serializes_to(Some(""), None));
    }

    #[test]
    fn absent_entry_parses_empty() {
        let ot = OtelTraceState::parse(None);
        assert!(ot.serializes_to(None, None));
        assert!(!ot.serializes_to(None, Some(Threshold::ALWAYS_SAMPLE)));
        assert_eq!(ot.threshold(), None);
        assert_eq!(ot.randomness(), None);
        assert_eq!(ot.serialize(None), "");
        assert_eq!(ot.serialize(Some(Threshold::ALWAYS_SAMPLE)), "th:0");
    }

    #[test]
    fn sub_field_try_from() {
        for (input, key) in [
            ("foo:bar", "foo"),
            ("a1:", "a1"),
            ("newkey:ABC_-.", "newkey"),
        ] {
            let field = SubField::try_from(input).unwrap();
            assert_eq!(field.key(), key, "{input}");
            assert_eq!(field.as_ref(), input, "{input}");
        }
        for input in [
            "th:8",
            "rv:0123456789abcd",
            "missingcolon",
            ":v",
            "Upper:v",
            "9key:v",
            "bad_key:v",
            "foo:bad*val",
            "foo:a:b",
        ] {
            assert!(SubField::try_from(input).is_err(), "{input}");
        }
    }
}
