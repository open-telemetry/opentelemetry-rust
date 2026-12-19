//! Parsing and serialization of the OpenTelemetry `ot` TraceState entry.
//!
//! See [TraceState handling](https://opentelemetry.io/docs/specs/otel/trace/tracestate-handling/).

use super::threshold::{Randomness, Threshold};
use std::fmt;

/// The TraceState key reserved for OpenTelemetry.
pub(crate) const OTEL_TRACE_STATE_KEY: &str = "ot";

/// The maximum length of a W3C TraceState list-member value.
const MAX_VALUE_LEN: usize = 256;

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
    original: &'a str,
    threshold: Option<Threshold>,
    randomness: Option<Randomness>,
}

impl<'a> OtelTraceState<'a> {
    /// Parses the value of the `ot` TraceState entry. An absent entry is parsed as `""`.
    pub(crate) fn parse(value: &'a str) -> Self {
        let first = |prefix: &str| {
            value
                .split(';')
                .find_map(|field| field.strip_prefix(prefix))
        };
        OtelTraceState {
            original: value,
            threshold: first("th:").and_then(Threshold::from_th_value),
            randomness: first("rv:").and_then(Randomness::from_rv_value),
        }
    }

    /// The threshold carried by the `th` sub-key, if present and well formed.
    pub(crate) fn threshold(&self) -> Option<Threshold> {
        self.threshold
    }

    /// The explicit randomness carried by the `rv` sub-key, if present and well formed.
    pub(crate) fn randomness(&self) -> Option<Randomness> {
        self.randomness
    }

    /// Encodes the `ot` value with the given threshold, in `th;rv;rest` order. `None` omits `th`.
    /// The value is empty if there is nothing to encode.
    ///
    /// Returns `None` if the value would exceed the TraceState value length limit. Without `th`
    /// the value is never longer than the parsed one, so `encode(None)` only fails if the parsed
    /// value was already over the limit.
    pub(crate) fn encode(&self, threshold: Option<Threshold>) -> Option<OtValue> {
        let mut value = OtValue::default();
        self.write_to(threshold, &mut value)
            .is_ok()
            .then_some(value)
    }

    /// Writes the encoded value to `out`, failing if `out` runs out of space.
    fn write_to(&self, threshold: Option<Threshold>, out: &mut impl fmt::Write) -> fmt::Result {
        let mut separator = "";
        if let Some(th) = threshold {
            out.write_str("th:")?;
            out.write_str(th.encode(&mut [0; 14]))?;
            separator = ";";
        }
        if let Some(rv) = self.randomness {
            out.write_str(separator)?;
            out.write_str("rv:")?;
            out.write_str(rv.encode(&mut [0; 14]))?;
            separator = ";";
        }
        for field in rest_fields(self.original) {
            out.write_str(separator)?;
            out.write_str(field.as_ref())?;
            separator = ";";
        }
        Ok(())
    }
}

/// The well-formed sub-keys of `original` other than `th` and `rv`, keeping the first occurrence
/// of each key.
fn rest_fields(original: &str) -> impl Iterator<Item = OtSubfield<'_>> {
    let fields = move || original.split(';').filter_map(OtSubfield::parse);
    fields().enumerate().filter_map(move |(index, field)| {
        let duplicate = fields().take(index).any(|earlier| earlier.key == field.key);
        (!duplicate).then_some(field)
    })
}

/// An encoded `ot` value, built on the stack so that comparing it with the current value does not
/// allocate. Writing more than [`MAX_VALUE_LEN`] bytes fails.
pub(crate) struct OtValue {
    bytes: [u8; MAX_VALUE_LEN],
    len: usize,
}

impl OtValue {
    pub(crate) fn as_str(&self) -> &str {
        // Only whole `&str` fragments are written, so the bytes are always valid UTF-8.
        std::str::from_utf8(&self.bytes[..self.len]).unwrap_or_default()
    }
}

impl Default for OtValue {
    fn default() -> Self {
        OtValue {
            bytes: [0; MAX_VALUE_LEN],
            len: 0,
        }
    }
}

impl fmt::Write for OtValue {
    fn write_str(&mut self, fragment: &str) -> fmt::Result {
        let end = self.len + fragment.len();
        self.bytes
            .get_mut(self.len..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(fragment.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// A well-formed OpenTelemetry sub-field other than `th` and `rv`:
/// `[a-z][a-z0-9]*:[A-Za-z0-9._-]*`.
///
/// W3C TraceState values permit a wider character set than OpenTelemetry sub-fields allow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OtSubfield<'a> {
    /// The whole sub-field, `key:value`.
    field: &'a str,
    /// The sub-field's key, the part before the first `:`.
    key: &'a str,
}

impl<'a> OtSubfield<'a> {
    /// Parses `field`. Returns `None` if it is malformed or is the reserved `th` or `rv`.
    fn parse(field: &'a str) -> Option<Self> {
        let (key, value) = field.split_once(':')?;
        let key_ok = key != "th"
            && key != "rv"
            && key.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            && key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
        let value_ok = value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        (key_ok && value_ok).then_some(OtSubfield { field, key })
    }
}

impl AsRef<str> for OtSubfield<'_> {
    fn as_ref(&self) -> &str {
        self.field
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(ot: &OtelTraceState<'_>, threshold: Option<Threshold>) -> String {
        ot.encode(threshold)
            .expect("value fits the length limit")
            .as_str()
            .to_owned()
    }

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
            let ot = OtelTraceState::parse(input);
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
    fn encode_normalizes_and_orders_th_rv_rest() {
        let th8 = Threshold::from_th_value("8");
        let cases = [
            ("empty adds th", "", th8, "th:8"),
            ("empty without th", "", None, ""),
            ("malformed th only", "th:bad", None, ""),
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
            let ot = OtelTraceState::parse(input);
            assert_eq!(encoded(&ot, threshold), want, "case: {name}");
        }
    }

    #[test]
    fn canonical_values_encode_unchanged() {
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
            let ot = OtelTraceState::parse(input);
            assert_eq!(
                encoded(&ot, threshold) == input,
                want,
                "{input} with {threshold:?}"
            );
        }
    }

    #[test]
    fn empty_entry_parses_empty() {
        let ot = OtelTraceState::parse("");
        assert_eq!(ot.threshold(), None);
        assert_eq!(ot.randomness(), None);
        assert_eq!(encoded(&ot, None), "");
        assert_eq!(encoded(&ot, Some(Threshold::ALWAYS_SAMPLE)), "th:0");
    }

    #[test]
    fn encode_fails_past_the_length_limit() {
        let th8 = Threshold::from_th_value("8");

        let fits = format!(
            "custom:{}",
            "a".repeat(MAX_VALUE_LEN - "th:8;custom:".len())
        );
        let ot = OtelTraceState::parse(&fits);
        assert_eq!(encoded(&ot, th8), format!("th:8;{fits}"));

        let full = format!("custom:{}", "a".repeat(MAX_VALUE_LEN - "custom:".len()));
        let ot = OtelTraceState::parse(&full);
        assert!(ot.encode(th8).is_none(), "adding th overflows");
        assert_eq!(encoded(&ot, None), full, "without th it still fits");
    }

    #[test]
    fn ot_subfield_parse() {
        for (input, key) in [
            ("foo:bar", "foo"),
            ("a1:", "a1"),
            ("newkey:ABC_-.", "newkey"),
        ] {
            let field = OtSubfield::parse(input).unwrap();
            assert_eq!(field.key, key, "{input}");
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
            assert!(OtSubfield::parse(input).is_none(), "{input}");
        }
    }
}
