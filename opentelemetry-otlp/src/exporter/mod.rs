//! OTLP exporter builder and configurations.
//!
//! OTLP supports sending data via different protocols and formats.

#[cfg(any(feature = "http-proto", feature = "http-json"))]
use crate::exporter::http::HttpExporterBuilder;
#[cfg(feature = "grpc-tonic")]
use crate::exporter::tonic::TonicExporterBuilder;
use crate::Protocol;
use std::fmt::{Display, Formatter};
use std::str::FromStr;
use std::time::Duration;
use thiserror::Error;

/// Target to which the exporter sends signals.
///
/// When unset, the exporter uses the transport-specific default: `http://localhost:4317`
/// for gRPC or `http://localhost:4318` for HTTP. Learn more about endpoint handling at
/// <https://github.com/open-telemetry/opentelemetry-specification/blob/main/specification/protocol/exporter.md#configuration-options>.
pub const OTEL_EXPORTER_OTLP_ENDPOINT: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";
/// Key-value pairs to be used as headers associated with gRPC or HTTP requests
/// Example: `k1=v1,k2=v2`
/// Note: as of now, this is only supported for HTTP requests.
pub const OTEL_EXPORTER_OTLP_HEADERS: &str = "OTEL_EXPORTER_OTLP_HEADERS";
/// Protocol the exporter will use. Either `http/protobuf` or `grpc`.
pub const OTEL_EXPORTER_OTLP_PROTOCOL: &str = "OTEL_EXPORTER_OTLP_PROTOCOL";
/// Compression algorithm to use, defaults to none.
pub const OTEL_EXPORTER_OTLP_COMPRESSION: &str = "OTEL_EXPORTER_OTLP_COMPRESSION";

/// Protocol value for HTTP with protobuf encoding
pub const OTEL_EXPORTER_OTLP_PROTOCOL_HTTP_PROTOBUF: &str = "http/protobuf";
/// Protocol value for gRPC
pub const OTEL_EXPORTER_OTLP_PROTOCOL_GRPC: &str = "grpc";
/// Protocol value for HTTP with JSON encoding
pub const OTEL_EXPORTER_OTLP_PROTOCOL_HTTP_JSON: &str = "http/json";

/// Max waiting time for the backend to process each signal batch, defaults to 10 seconds.
pub const OTEL_EXPORTER_OTLP_TIMEOUT: &str = "OTEL_EXPORTER_OTLP_TIMEOUT";

/// Whether to disable TLS for the exporter's gRPC connection.
/// Per the [OTLP exporter spec](https://opentelemetry.io/docs/specs/otel/protocol/exporter/#configuration-options),
/// this only applies to gRPC endpoints that have no explicit scheme; an endpoint
/// with an explicit scheme is used as-is. HTTP security is determined by the
/// endpoint URL scheme.
/// There is intentionally no programmatic builder method — this is env-var-only.
/// Default: `false` (TLS is used).
pub const OTEL_EXPORTER_OTLP_INSECURE: &str = "OTEL_EXPORTER_OTLP_INSECURE";
/// Default max waiting time for the backend to process each signal batch.
pub const OTEL_EXPORTER_OTLP_TIMEOUT_DEFAULT: Duration = Duration::from_millis(10000);

// Endpoints per protocol https://github.com/open-telemetry/opentelemetry-specification/blob/main/specification/protocol/exporter.md
#[cfg(feature = "grpc-tonic")]
const OTEL_EXPORTER_OTLP_GRPC_ENDPOINT_DEFAULT: &str = "http://localhost:4317";
#[cfg(any(feature = "http-proto", feature = "http-json"))]
const OTEL_EXPORTER_OTLP_HTTP_ENDPOINT_DEFAULT: &str = "http://localhost:4318";

#[cfg(any(feature = "http-proto", feature = "http-json"))]
pub(crate) mod http;
#[cfg(feature = "grpc-tonic")]
pub(crate) mod tonic;

mod sealed {
    pub trait WithExportConfig {}

    #[cfg(any(feature = "http-proto", feature = "http-json"))]
    pub trait WithHttpConfig {}

    #[cfg(feature = "grpc-tonic")]
    pub trait WithTonicConfig {}
}

/// Configuration for the OTLP exporter.
#[derive(Debug, Default)]
pub(crate) struct ExportConfig {
    /// The address of the OTLP collector.
    /// Default address will be used based on the protocol.
    ///
    /// Note: Programmatically setting this will override any value set via the environment variable.
    pub endpoint: Option<String>,

    /// The protocol to use when communicating with the collector.
    /// `None` means the protocol will be resolved from environment variables
    /// or feature defaults at build time.
    pub protocol: Option<Protocol>,

    /// The timeout to the collector.
    /// The default value is 10 seconds.
    ///
    /// Note: Programmatically setting this will override any value set via the environment variable.
    pub timeout: Option<Duration>,
}

/// Resolve protocol with priority:
/// 1. Programmatic configuration (provided value)
/// 2. Signal-specific environment variable
/// 3. Generic OTEL_EXPORTER_OTLP_PROTOCOL environment variable
/// 4. Feature-based default
#[cfg(any(feature = "grpc-tonic", feature = "http-proto", feature = "http-json"))]
pub(crate) fn resolve_protocol(
    signal_protocol_var: &str,
    provided_protocol: Option<Protocol>,
) -> Protocol {
    if let Some(protocol) = provided_protocol {
        return protocol;
    }
    if let Some(protocol) = Protocol::parse_from_env_var(signal_protocol_var) {
        return protocol;
    }
    if let Some(protocol) = Protocol::from_env() {
        return protocol;
    }
    Protocol::feature_default()
}

#[derive(Error, Debug)]
/// Errors that can occur while building an exporter.
pub enum ExporterBuildError {
    /// Exporter configuration is invalid and should be corrected by the user.
    ///
    /// The error message identifies the invalid setting and is intended for
    /// diagnostics. It should not be used for programmatic decisions.
    #[error("invalid exporter configuration: {0}")]
    InvalidConfiguration(String),

    /// Failed due to an internal error.
    ///
    /// The error message is intended for logging purposes only and should not
    /// be used to make programmatic decisions. It is implementation-specific
    /// and subject to change without notice. Consumers of this error should not
    /// rely on its content beyond logging.
    #[error("exporter initialization failed: {0}")]
    InternalFailure(String),
}

impl ExporterBuildError {
    #[cfg(any(feature = "grpc-tonic", feature = "http-proto", feature = "http-json"))]
    pub(crate) fn invalid_configuration(
        name: &str,
        reason: impl std::fmt::Display,
    ) -> ExporterBuildError {
        ExporterBuildError::InvalidConfiguration(format!("{name}: {reason}"))
    }

    #[cfg(any(feature = "http-proto", feature = "http-json"))]
    pub(crate) fn internal_failure(reason: impl std::fmt::Display) -> ExporterBuildError {
        ExporterBuildError::InternalFailure(reason.to_string())
    }
}

#[cfg(any(feature = "grpc-tonic", feature = "http-proto", feature = "http-json"))]
pub(crate) fn read_env_var(name: &str) -> Result<Option<String>, ExporterBuildError> {
    match std::env::var(name) {
        Ok(value) if value.is_empty() => Ok(None),
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(ExporterBuildError::invalid_configuration(
            name,
            "environment variable value is not valid Unicode",
        )),
    }
}

/// Reads a signal-specific environment variable, falling back to its generic
/// counterpart. An empty value is treated the same as an unset variable.
#[cfg(any(feature = "grpc-tonic", feature = "http-proto", feature = "http-json"))]
pub(crate) fn read_signal_env_var(signal_var: &str, generic_var: &str) -> Option<String> {
    [signal_var, generic_var]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.is_empty())
}

#[cfg(any(feature = "grpc-tonic", feature = "http-proto", feature = "http-json"))]
pub(crate) fn read_enum_env_var(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(value) if value.is_empty() => None,
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => {
            warn_ignored_enum_env_var(name, "<non-Unicode>", "value is not valid Unicode");
            None
        }
    }
}

#[cfg(any(feature = "grpc-tonic", feature = "http-proto", feature = "http-json"))]
pub(crate) fn warn_ignored_enum_env_var(
    environment_variable: &str,
    value: &str,
    reason: impl std::fmt::Display,
) {
    let reason = reason.to_string();
    let message = format!("Ignoring value '{value}' for {environment_variable}: {reason}");
    opentelemetry::otel_warn!(
        name: "Exporter.Config.InvalidEnvironmentVariable",
        message = message.as_str(),
        environment_variable = environment_variable,
        value = value,
        reason = reason.as_str()
    );
}

#[cfg(all(
    any(feature = "grpc-tonic", feature = "http-proto", feature = "http-json"),
    not(all(feature = "grpc-tonic", feature = "http-proto", feature = "http-json"))
))]
pub(crate) fn warn_missing_protocol_feature(
    environment_variable: &str,
    value: &str,
    feature: &str,
) {
    warn_ignored_enum_env_var(
        environment_variable,
        value,
        format!("feature '{feature}' is not enabled"),
    );
}

/// The compression algorithm to use when sending data.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Compression {
    /// Compresses data using gzip.
    Gzip,
    /// Compresses data using zstd.
    Zstd,
}

impl Display for Compression {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Compression::Gzip => write!(f, "gzip"),
            Compression::Zstd => write!(f, "zstd"),
        }
    }
}

/// An error parsing an OTLP configuration value.
///
/// The error message provides diagnostic context. Its wording is not a stable
/// interface and should not be used for programmatic decisions.
#[derive(Debug, Error)]
#[error("{message}")]
pub struct ParseConfigError {
    message: String,
}

impl FromStr for Compression {
    type Err = ParseConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "gzip" => Ok(Compression::Gzip),
            "zstd" => Ok(Compression::Zstd),
            _ => Err(ParseConfigError {
                message: format!("unsupported compression algorithm '{s}'"),
            }),
        }
    }
}

/// Resolve compression from environment variables with priority:
/// 1. Provided config value
/// 2. Signal-specific environment variable
/// 3. Generic OTEL_EXPORTER_OTLP_COMPRESSION
/// 4. None (default)
#[cfg(any(feature = "http-proto", feature = "http-json", feature = "grpc-tonic"))]
fn resolve_compression_from_env<T>(
    config_compression: Option<Compression>,
    signal_env_var: &str,
    convert: impl Fn(Compression) -> Result<T, ExporterBuildError>,
) -> Result<Option<T>, ExporterBuildError> {
    if let Some(compression) = config_compression {
        return convert(compression).map(Some);
    }
    for name in [signal_env_var, OTEL_EXPORTER_OTLP_COMPRESSION] {
        let Some(value) = read_enum_env_var(name) else {
            continue;
        };
        if value.eq_ignore_ascii_case("none") {
            return Ok(None);
        }
        let compression = match value.to_ascii_lowercase().parse::<Compression>() {
            Ok(compression) => compression,
            Err(error) => {
                warn_ignored_enum_env_var(name, &value, error);
                continue;
            }
        };
        match convert(compression) {
            Ok(compression) => return Ok(Some(compression)),
            Err(error) => warn_ignored_enum_env_var(name, &value, error),
        }
    }
    Ok(None)
}

/// Resolve whether the connection should be insecure (no TLS).
///
/// Priority:
/// 1. Signal-specific env var (e.g., `OTEL_EXPORTER_OTLP_TRACES_INSECURE`)
/// 2. Generic `OTEL_EXPORTER_OTLP_INSECURE`
/// 3. Default: `false` (secure/TLS)
///
/// Values: `"true"` (case-insensitive) = insecure, everything else = secure.
/// Per the spec, this only applies to gRPC connections.
#[cfg(feature = "grpc-tonic")]
pub(crate) fn resolve_insecure(signal_insecure_var: &str) -> bool {
    read_signal_env_var(signal_insecure_var, OTEL_EXPORTER_OTLP_INSECURE)
        .is_some_and(|value| value.eq_ignore_ascii_case("true"))
}

/// Returns the default protocol based on enabled features.
///
/// Note: This does not consult environment variables. Protocol resolution
/// from environment variables is handled internally by the exporter builders.
///
/// Priority order (first available wins):
/// 1. http-json (if enabled)
/// 2. http-proto (if enabled)
/// 3. grpc-tonic (if enabled)
#[cfg(any(feature = "grpc-tonic", feature = "http-proto", feature = "http-json"))]
impl Default for Protocol {
    fn default() -> Self {
        Protocol::feature_default()
    }
}

/// default user-agent headers
#[cfg(any(feature = "grpc-tonic", feature = "http-proto", feature = "http-json"))]
fn default_headers() -> std::collections::HashMap<String, String> {
    let mut headers = std::collections::HashMap::new();
    headers.insert(
        "User-Agent".to_string(),
        format!("OTel-OTLP-Exporter-Rust/{}", env!("CARGO_PKG_VERSION")),
    );
    headers
}

/// Provide access to the [ExportConfig] field within the exporter builders.
pub(crate) trait HasExportConfig {
    /// Return a mutable reference to the [ExportConfig] within the exporter builders.
    fn export_config(&mut self) -> &mut ExportConfig;
}

/// Provide [ExportConfig] access to the [TonicExporterBuilder].
#[cfg(feature = "grpc-tonic")]
impl HasExportConfig for TonicExporterBuilder {
    fn export_config(&mut self) -> &mut ExportConfig {
        &mut self.exporter_config
    }
}

/// Provide [ExportConfig] access to the [HttpExporterBuilder].
#[cfg(any(feature = "http-proto", feature = "http-json"))]
impl HasExportConfig for HttpExporterBuilder {
    fn export_config(&mut self) -> &mut ExportConfig {
        &mut self.exporter_config
    }
}

/// Expose methods to set export configuration on exporter builders.
///
/// ## Examples
/// ```
/// # #[cfg(all(feature = "trace", feature = "grpc-tonic"))]
/// # {
/// use crate::opentelemetry_otlp::WithExportConfig;
/// let exporter_builder = opentelemetry_otlp::SpanExporter::builder()
///     .with_tonic()
///     .with_endpoint("http://localhost:7201");
/// # }
/// ```
///
/// This trait is sealed and cannot be implemented for types outside this crate.
pub trait WithExportConfig: sealed::WithExportConfig {
    /// Set the address of the OTLP collector. If not set or set to empty string, the default address is used.
    ///
    /// Note: Programmatically setting this will override any value set via the environment variable.
    fn with_endpoint<T: Into<String>>(self, endpoint: T) -> Self;
    /// Set the transport protocol to use when communicating with the collector.
    ///
    /// This is mainly useful on the HTTP transport to choose between
    /// [`Protocol::HttpBinary`] (protobuf) and [`Protocol::HttpJson`].
    /// Setting a protocol that conflicts with the chosen transport
    /// (e.g. [`Protocol::Grpc`] on an HTTP builder) will cause `build()`
    /// to return an error.
    ///
    /// Note that `with_protocol()` is only available after a transport has
    /// been selected via `.with_http()` or `.with_tonic()`. If you call
    /// `.builder().build()` directly without selecting a transport, the
    /// transport is chosen automatically from the
    /// `OTEL_EXPORTER_OTLP_PROTOCOL` environment variable and enabled
    /// cargo features - `with_protocol()` is not involved in that path.
    ///
    /// Note: Programmatically setting this will override any value set via the
    /// `OTEL_EXPORTER_OTLP_PROTOCOL` environment variable.
    fn with_protocol(self, protocol: Protocol) -> Self;
    /// Set the timeout to the collector.
    ///
    /// Note: Programmatically setting this will override any value set via the environment variable.
    fn with_timeout(self, timeout: Duration) -> Self;
}

impl<B: HasExportConfig> sealed::WithExportConfig for B {}

impl<B: HasExportConfig> WithExportConfig for B {
    fn with_endpoint<T: Into<String>>(mut self, endpoint: T) -> Self {
        self.export_config().endpoint = Some(endpoint.into());
        self
    }

    fn with_protocol(mut self, protocol: Protocol) -> Self {
        self.export_config().protocol = Some(protocol);
        self
    }

    fn with_timeout(mut self, timeout: Duration) -> Self {
        self.export_config().timeout = Some(timeout);
        self
    }
}

#[cfg(any(feature = "grpc-tonic", feature = "http-proto", feature = "http-json"))]
fn resolve_timeout(signal_timeout_var: &str, provided_timeout: Option<&Duration>) -> Duration {
    // programmatic configuration overrides any value set via environment variables
    if let Some(timeout) = provided_timeout {
        *timeout
    } else if let Some(timeout) = std::env::var(signal_timeout_var)
        .ok()
        .and_then(|s| s.parse().ok())
    {
        // per signal env var is not modified
        Duration::from_millis(timeout)
    } else if let Some(timeout) = std::env::var(OTEL_EXPORTER_OTLP_TIMEOUT)
        .ok()
        .and_then(|s| s.parse().ok())
    {
        // if signal env var is not set, then we check if the OTEL_EXPORTER_OTLP_TIMEOUT env var is set
        Duration::from_millis(timeout)
    } else {
        OTEL_EXPORTER_OTLP_TIMEOUT_DEFAULT
    }
}

#[cfg(any(feature = "grpc-tonic", feature = "http-proto", feature = "http-json"))]
fn parse_header_string(value: &str) -> impl Iterator<Item = (&str, String)> {
    value
        .split_terminator(',')
        .map(str::trim)
        .filter_map(parse_header_key_value_string)
}

#[cfg(any(feature = "grpc-tonic", feature = "http-proto", feature = "http-json"))]
fn url_decode(value: &str) -> Option<String> {
    let mut result = String::with_capacity(value.len());
    let mut chars_to_decode = Vec::<u8>::new();
    let mut all_chars = value.chars();

    loop {
        let ch = all_chars.next();

        if ch.is_some() && ch.unwrap() == '%' {
            chars_to_decode.push(
                u8::from_str_radix(&format!("{}{}", all_chars.next()?, all_chars.next()?), 16)
                    .ok()?,
            );
            continue;
        }

        if !chars_to_decode.is_empty() {
            result.push_str(std::str::from_utf8(&chars_to_decode).ok()?);
            chars_to_decode.clear();
        }

        if let Some(c) = ch {
            result.push(c);
        } else {
            return Some(result);
        }
    }
}

#[cfg(any(feature = "grpc-tonic", feature = "http-proto", feature = "http-json"))]
fn parse_header_key_value_string(key_value_string: &str) -> Option<(&str, String)> {
    key_value_string
        .split_once('=')
        .map(|(key, value)| {
            (
                key.trim(),
                url_decode(value.trim()).unwrap_or(value.to_string()),
            )
        })
        .filter(|(key, value)| !key.is_empty() && !value.is_empty())
}

#[cfg(test)]
#[cfg(any(feature = "grpc-tonic", feature = "http-proto", feature = "http-json"))]
mod tests {
    use super::{
        resolve_compression_from_env, Compression, ExporterBuildError,
        OTEL_EXPORTER_OTLP_COMPRESSION,
    };

    /// Runs `f` with `env_vars` set, holding the process-wide `temp_env` lock.
    ///
    /// Tests that only read the environment, such as those building an exporter,
    /// must also use this (with an empty `env_vars`): otherwise they can observe
    /// variables set by tests running in parallel.
    pub(crate) fn run_env_test<T, F>(env_vars: T, f: F)
    where
        F: FnOnce(),
        T: Into<Vec<(&'static str, &'static str)>>,
    {
        temp_env::with_vars(
            env_vars
                .into()
                .iter()
                .map(|&(k, v)| (k, Some(v)))
                .collect::<Vec<(&'static str, Option<&'static str>)>>(),
            f,
        )
    }

    #[cfg(any(feature = "http-proto", feature = "http-json"))]
    #[test]
    fn test_default_http_endpoint() {
        let exporter_builder = crate::exporter::http::HttpExporterBuilder::default();

        assert_eq!(exporter_builder.exporter_config.endpoint, None);
    }

    #[cfg(feature = "logs")]
    #[cfg(any(feature = "http-proto", feature = "http-json"))]
    #[test]
    fn export_builder_error_invalid_http_endpoint() {
        use crate::{LogExporter, WithExportConfig, OTEL_EXPORTER_OTLP_PROTOCOL};

        let exporter_result = temp_env::with_var_unset(OTEL_EXPORTER_OTLP_PROTOCOL, || {
            LogExporter::builder()
                .with_http()
                .with_endpoint("invalid_uri/something")
                .with_timeout(std::time::Duration::from_secs(10))
                .build()
        });

        assert!(
            matches!(
                exporter_result,
                Err(crate::exporter::ExporterBuildError::InvalidConfiguration(ref message))
                    if message.contains("endpoint")
            ),
            "expected InvalidConfiguration error, but got {exporter_result:?}"
        );
    }

    #[cfg(all(feature = "grpc-tonic", feature = "logs"))]
    #[tokio::test]
    async fn export_builder_error_invalid_grpc_endpoint() {
        use crate::{LogExporter, WithExportConfig};

        run_env_test(vec![], || {
            // Use a URI with an explicit scheme but malformed host to ensure it
            // fails URI parsing regardless of INSECURE scheme-prepending logic
            let exporter_result = LogExporter::builder()
                .with_tonic()
                .with_endpoint("http://[invalid")
                .with_timeout(std::time::Duration::from_secs(10))
                .build();

            assert!(matches!(
                exporter_result,
                Err(crate::exporter::ExporterBuildError::InvalidConfiguration(message))
                    if message.contains("endpoint")
            ));
        });
    }

    #[test]
    fn exporter_build_error_categories_are_exhaustive() {
        fn category(error: ExporterBuildError) -> &'static str {
            match error {
                ExporterBuildError::InvalidConfiguration(_) => "configuration",
                ExporterBuildError::InternalFailure(_) => "internal",
            }
        }

        assert_eq!(
            category(ExporterBuildError::InvalidConfiguration(
                "endpoint: invalid URI".to_string()
            )),
            "configuration"
        );
        assert_eq!(
            category(ExporterBuildError::InternalFailure(
                "thread panicked".to_string()
            )),
            "internal"
        );
    }

    #[cfg(feature = "grpc-tonic")]
    #[test]
    fn test_default_tonic_endpoint() {
        let exporter_builder = crate::exporter::tonic::TonicExporterBuilder::default();

        assert_eq!(exporter_builder.exporter_config.endpoint, None);
    }

    #[test]
    fn test_default_protocol() {
        #[cfg(all(
            feature = "http-json",
            not(any(feature = "grpc-tonic", feature = "http-proto"))
        ))]
        {
            assert_eq!(crate::Protocol::default(), crate::Protocol::HttpJson);
        }

        #[cfg(all(
            feature = "http-proto",
            not(any(feature = "grpc-tonic", feature = "http-json"))
        ))]
        {
            assert_eq!(crate::Protocol::default(), crate::Protocol::HttpBinary);
        }

        #[cfg(all(
            feature = "grpc-tonic",
            not(any(feature = "http-proto", feature = "http-json"))
        ))]
        {
            assert_eq!(crate::Protocol::default(), crate::Protocol::Grpc);
        }
    }

    #[test]
    fn test_protocol_from_env() {
        use crate::{Protocol, OTEL_EXPORTER_OTLP_PROTOCOL};

        // Test with no env var set - should return None
        temp_env::with_var_unset(OTEL_EXPORTER_OTLP_PROTOCOL, || {
            assert_eq!(Protocol::from_env(), None);
        });

        // Test with grpc protocol
        #[cfg(feature = "grpc-tonic")]
        run_env_test(vec![(OTEL_EXPORTER_OTLP_PROTOCOL, "grpc")], || {
            assert_eq!(Protocol::from_env(), Some(Protocol::Grpc));
        });

        // Test with http/protobuf protocol
        #[cfg(feature = "http-proto")]
        run_env_test(vec![(OTEL_EXPORTER_OTLP_PROTOCOL, "http/protobuf")], || {
            assert_eq!(Protocol::from_env(), Some(Protocol::HttpBinary));
        });

        // Test with http/json protocol
        #[cfg(feature = "http-json")]
        run_env_test(vec![(OTEL_EXPORTER_OTLP_PROTOCOL, "http/json")], || {
            assert_eq!(Protocol::from_env(), Some(Protocol::HttpJson));
        });

        // Test with invalid protocol - should return None
        run_env_test(vec![(OTEL_EXPORTER_OTLP_PROTOCOL, "invalid")], || {
            assert_eq!(Protocol::from_env(), None);
        });
    }

    #[test]
    fn test_default_protocol_ignores_env() {
        // Protocol::default() should always return the feature-based default,
        // NOT consult environment variables. Env var resolution is handled
        // by resolve_protocol().

        // Without any env vars, default() equals feature_default()
        run_env_test(vec![], || {
            assert_eq!(
                crate::Protocol::default(),
                crate::Protocol::feature_default()
            );
        });

        // Even with a valid env var set, default() still equals feature_default()
        #[cfg(all(feature = "grpc-tonic", feature = "http-json"))]
        run_env_test(vec![(crate::OTEL_EXPORTER_OTLP_PROTOCOL, "grpc")], || {
            assert_eq!(
                crate::Protocol::default(),
                crate::Protocol::feature_default()
            );
        });
    }

    #[test]
    fn test_url_decode() {
        let test_cases = vec![
            // Format: (encoded, expected_decoded)
            ("v%201", Some("v 1")),
            ("v 1", Some("v 1")),
            ("%C3%B6%C3%A0%C2%A7%C3%96abcd%C3%84", Some("öà§ÖabcdÄ")),
            ("v%XX1", None),
        ];

        for (encoded, expected_decoded) in test_cases {
            assert_eq!(
                super::url_decode(encoded),
                expected_decoded.map(|v| v.to_string()),
            )
        }
    }

    #[test]
    fn test_parse_header_string() {
        let test_cases = vec![
            // Format: (input_str, expected_headers)
            ("k1=v1", vec![("k1", "v1")]),
            ("k1=v1,k2=v2", vec![("k1", "v1"), ("k2", "v2")]),
            ("k1=v1=10,k2,k3", vec![("k1", "v1=10")]),
            ("k1=v1,,,k2,k3=10", vec![("k1", "v1"), ("k3", "10")]),
        ];

        for (input_str, expected_headers) in test_cases {
            assert_eq!(
                super::parse_header_string(input_str).collect::<Vec<_>>(),
                expected_headers
                    .into_iter()
                    .map(|(k, v)| (k, v.to_string()))
                    .collect::<Vec<_>>(),
            )
        }
    }

    #[test]
    fn test_parse_header_key_value_string() {
        let test_cases = vec![
            // Format: (input_str, expected_header)
            ("k1=v1", Some(("k1", "v1"))),
            (
                "Authentication=Basic AAA",
                Some(("Authentication", "Basic AAA")),
            ),
            (
                "Authentication=Basic%20AAA",
                Some(("Authentication", "Basic AAA")),
            ),
            ("k1=%XX", Some(("k1", "%XX"))),
            ("", None),
            ("=v1", None),
            ("k1=", None),
        ];

        for (input_str, expected_headers) in test_cases {
            assert_eq!(
                super::parse_header_key_value_string(input_str),
                expected_headers.map(|(k, v)| (k, v.to_string())),
            )
        }
    }

    #[test]
    fn test_priority_of_signal_env_over_generic_env_for_timeout() {
        run_env_test(
            vec![
                (crate::OTEL_EXPORTER_OTLP_TRACES_TIMEOUT, "3000"),
                (super::OTEL_EXPORTER_OTLP_TIMEOUT, "2000"),
            ],
            || {
                let timeout =
                    super::resolve_timeout(crate::OTEL_EXPORTER_OTLP_TRACES_TIMEOUT, None);
                assert_eq!(timeout.as_millis(), 3000);
            },
        );
    }

    #[test]
    fn test_priority_of_code_based_config_over_envs_for_timeout() {
        run_env_test(
            vec![
                (crate::OTEL_EXPORTER_OTLP_TRACES_TIMEOUT, "3000"),
                (super::OTEL_EXPORTER_OTLP_TIMEOUT, "2000"),
            ],
            || {
                let timeout = super::resolve_timeout(
                    crate::OTEL_EXPORTER_OTLP_TRACES_TIMEOUT,
                    Some(&std::time::Duration::from_millis(1000)),
                );
                assert_eq!(timeout.as_millis(), 1000);
            },
        );
    }

    #[test]
    fn test_use_default_when_others_missing_for_timeout() {
        run_env_test(vec![], || {
            let timeout = super::resolve_timeout(crate::OTEL_EXPORTER_OTLP_TRACES_TIMEOUT, None);
            assert_eq!(timeout.as_millis(), 10_000);
        });
    }

    #[test]
    fn test_protocol_parse_from_env_var() {
        use crate::Protocol;

        // Test with custom env var name
        temp_env::with_var_unset("MY_CUSTOM_PROTOCOL_VAR", || {
            assert_eq!(Protocol::parse_from_env_var("MY_CUSTOM_PROTOCOL_VAR"), None);
        });

        #[cfg(feature = "http-proto")]
        run_env_test(vec![("MY_CUSTOM_PROTOCOL_VAR", "HTTP/PROTOBUF")], || {
            assert_eq!(
                Protocol::parse_from_env_var("MY_CUSTOM_PROTOCOL_VAR"),
                Some(Protocol::HttpBinary)
            );
        });

        #[cfg(feature = "grpc-tonic")]
        run_env_test(vec![("MY_CUSTOM_PROTOCOL_VAR", "GRPC")], || {
            assert_eq!(
                Protocol::parse_from_env_var("MY_CUSTOM_PROTOCOL_VAR"),
                Some(Protocol::Grpc)
            );
        });

        run_env_test(vec![("MY_CUSTOM_PROTOCOL_VAR", "invalid")], || {
            assert_eq!(Protocol::parse_from_env_var("MY_CUSTOM_PROTOCOL_VAR"), None);
        });
    }

    #[cfg(all(feature = "grpc-tonic", feature = "http-proto"))]
    #[test]
    fn test_invalid_signal_protocol_falls_back_to_generic() {
        run_env_test(
            vec![
                (crate::OTEL_EXPORTER_OTLP_TRACES_PROTOCOL, "invalid"),
                (crate::OTEL_EXPORTER_OTLP_PROTOCOL, "GRPC"),
            ],
            || {
                assert_eq!(
                    super::resolve_protocol(crate::OTEL_EXPORTER_OTLP_TRACES_PROTOCOL, None),
                    crate::Protocol::Grpc
                );
            },
        );
    }

    #[cfg(not(feature = "grpc-tonic"))]
    #[test]
    fn test_protocol_requires_enabled_feature() {
        use crate::Protocol;

        run_env_test(vec![("MY_CUSTOM_PROTOCOL_VAR", "grpc")], || {
            assert_eq!(Protocol::parse_from_env_var("MY_CUSTOM_PROTOCOL_VAR"), None);
        });
    }

    #[cfg(feature = "http-proto")]
    #[test]
    fn test_resolve_protocol_signal_env_overrides_generic() {
        use crate::Protocol;

        run_env_test(
            vec![
                (crate::OTEL_EXPORTER_OTLP_TRACES_PROTOCOL, "http/protobuf"),
                (crate::OTEL_EXPORTER_OTLP_PROTOCOL, "grpc"),
            ],
            || {
                let protocol =
                    super::resolve_protocol(crate::OTEL_EXPORTER_OTLP_TRACES_PROTOCOL, None);
                assert_eq!(protocol, Protocol::HttpBinary);
            },
        );
    }

    #[cfg(all(feature = "grpc-tonic", feature = "trace"))]
    #[test]
    fn test_resolve_insecure_signal_overrides_generic() {
        run_env_test(
            vec![
                (crate::OTEL_EXPORTER_OTLP_TRACES_INSECURE, "true"),
                (super::OTEL_EXPORTER_OTLP_INSECURE, "false"),
            ],
            || {
                let insecure = super::resolve_insecure(crate::OTEL_EXPORTER_OTLP_TRACES_INSECURE);
                assert!(insecure);
            },
        );
    }

    #[cfg(feature = "http-proto")]
    #[test]
    fn test_resolve_protocol_code_overrides_all_envs() {
        use crate::Protocol;

        run_env_test(
            vec![
                (crate::OTEL_EXPORTER_OTLP_TRACES_PROTOCOL, "grpc"),
                (crate::OTEL_EXPORTER_OTLP_PROTOCOL, "grpc"),
            ],
            || {
                let protocol = super::resolve_protocol(
                    crate::OTEL_EXPORTER_OTLP_TRACES_PROTOCOL,
                    Some(Protocol::HttpBinary),
                );
                assert_eq!(protocol, Protocol::HttpBinary);
            },
        );
    }

    #[cfg(all(feature = "grpc-tonic", feature = "trace"))]
    #[test]
    fn test_resolve_insecure_default_is_false() {
        temp_env::with_vars_unset(
            [
                crate::OTEL_EXPORTER_OTLP_TRACES_INSECURE,
                super::OTEL_EXPORTER_OTLP_INSECURE,
            ],
            || {
                let insecure = super::resolve_insecure(crate::OTEL_EXPORTER_OTLP_TRACES_INSECURE);
                assert!(!insecure);
            },
        );
    }

    #[cfg(all(feature = "grpc-tonic", feature = "http-proto"))]
    #[test]
    fn test_resolve_protocol_falls_back_to_generic_env() {
        use crate::Protocol;

        run_env_test(vec![(crate::OTEL_EXPORTER_OTLP_PROTOCOL, "grpc")], || {
            let protocol = super::resolve_protocol(crate::OTEL_EXPORTER_OTLP_TRACES_PROTOCOL, None);
            assert_eq!(protocol, Protocol::Grpc);
        });
    }

    #[test]
    fn test_resolve_protocol_falls_back_to_feature_default() {
        use crate::Protocol;

        run_env_test(vec![], || {
            let protocol = super::resolve_protocol(crate::OTEL_EXPORTER_OTLP_TRACES_PROTOCOL, None);
            assert_eq!(protocol, Protocol::feature_default());
        });
    }

    #[test]
    fn compression_env_precedence() {
        for (signal, generic, expected) in [
            ("", "gzip", Some(Compression::Gzip)),
            ("invalid", "GZIP", Some(Compression::Gzip)),
            ("ZSTD", "gzip", Some(Compression::Zstd)),
            ("NoNe", "gzip", None),
            ("invalid", "none", None),
            ("invalid", "invalid", None),
        ] {
            run_env_test(
                vec![
                    ("MY_CUSTOM_COMPRESSION_VAR", signal),
                    (OTEL_EXPORTER_OTLP_COMPRESSION, generic),
                ],
                || {
                    assert_eq!(
                        resolve_compression_from_env(None, "MY_CUSTOM_COMPRESSION_VAR", Ok)
                            .unwrap(),
                        expected,
                        "signal={signal}, generic={generic}"
                    )
                },
            );
        }
    }

    #[test]
    fn unavailable_compression_env_falls_back_but_programmatic_config_errors() {
        run_env_test(
            vec![
                ("MY_CUSTOM_COMPRESSION_VAR", "gzip"),
                (OTEL_EXPORTER_OTLP_COMPRESSION, "zstd"),
            ],
            || {
                let convert = |compression| match compression {
                    Compression::Gzip => Err(super::ExporterBuildError::invalid_configuration(
                        "compression",
                        "gzip is unavailable",
                    )),
                    Compression::Zstd => Ok(compression),
                };
                assert_eq!(
                    resolve_compression_from_env(None, "MY_CUSTOM_COMPRESSION_VAR", convert)
                        .unwrap(),
                    Some(Compression::Zstd)
                );
                assert!(resolve_compression_from_env(
                    Some(Compression::Gzip),
                    "MY_CUSTOM_COMPRESSION_VAR",
                    convert
                )
                .is_err());
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_non_unicode_compression_env_falls_back_to_generic() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        temp_env::with_vars(
            [
                (
                    "MY_CUSTOM_COMPRESSION_VAR",
                    Some(OsStr::from_bytes(b"\x80")),
                ),
                (OTEL_EXPORTER_OTLP_COMPRESSION, Some(OsStr::new("zstd"))),
            ],
            || {
                assert_eq!(
                    resolve_compression_from_env(None, "MY_CUSTOM_COMPRESSION_VAR", Ok).unwrap(),
                    Some(Compression::Zstd)
                );
            },
        );
    }

    #[cfg(all(feature = "grpc-tonic", feature = "trace"))]
    #[test]
    fn test_resolve_insecure_case_insensitive() {
        run_env_test(
            vec![(crate::OTEL_EXPORTER_OTLP_TRACES_INSECURE, "True")],
            || {
                let insecure = super::resolve_insecure(crate::OTEL_EXPORTER_OTLP_TRACES_INSECURE);
                assert!(insecure);
            },
        );
        run_env_test(
            vec![(crate::OTEL_EXPORTER_OTLP_TRACES_INSECURE, "TRUE")],
            || {
                let insecure = super::resolve_insecure(crate::OTEL_EXPORTER_OTLP_TRACES_INSECURE);
                assert!(insecure);
            },
        );
    }

    #[cfg(all(feature = "grpc-tonic", feature = "trace"))]
    #[test]
    fn test_resolve_insecure_falls_back_to_generic() {
        temp_env::with_var_unset(crate::OTEL_EXPORTER_OTLP_TRACES_INSECURE, || {
            run_env_test(vec![(super::OTEL_EXPORTER_OTLP_INSECURE, "true")], || {
                let insecure = super::resolve_insecure(crate::OTEL_EXPORTER_OTLP_TRACES_INSECURE);
                assert!(insecure);
            });
        });
    }

    #[cfg(all(feature = "grpc-tonic", feature = "trace"))]
    #[test]
    fn test_resolve_insecure_treats_empty_signal_env_as_unset() {
        run_env_test(
            vec![
                (crate::OTEL_EXPORTER_OTLP_TRACES_INSECURE, ""),
                (super::OTEL_EXPORTER_OTLP_INSECURE, "true"),
            ],
            || {
                let insecure = super::resolve_insecure(crate::OTEL_EXPORTER_OTLP_TRACES_INSECURE);
                assert!(insecure);
            },
        );
    }

    #[cfg(all(feature = "grpc-tonic", feature = "trace"))]
    #[test]
    fn test_resolve_insecure_non_true_is_false() {
        run_env_test(
            vec![(crate::OTEL_EXPORTER_OTLP_TRACES_INSECURE, "false")],
            || {
                let insecure = super::resolve_insecure(crate::OTEL_EXPORTER_OTLP_TRACES_INSECURE);
                assert!(!insecure);
            },
        );
        run_env_test(
            vec![(crate::OTEL_EXPORTER_OTLP_TRACES_INSECURE, "invalid")],
            || {
                let insecure = super::resolve_insecure(crate::OTEL_EXPORTER_OTLP_TRACES_INSECURE);
                assert!(!insecure);
            },
        );
    }
}

#[cfg(test)]
mod config_parsing_tests {
    use crate::{Compression, ParseConfigError};

    #[test]
    fn compression_parsing_uses_config_error() {
        for (input, expected) in [("gzip", Compression::Gzip), ("zstd", Compression::Zstd)] {
            let result: Result<Compression, ParseConfigError> = input.parse();
            assert_eq!(result.unwrap(), expected);
        }

        // Public parsing remains strict; environment normalization is separate.
        for input in ["br", "GZIP", "", "none", " gzip "] {
            let result: Result<Compression, ParseConfigError> = input.parse();
            let error = result.unwrap_err();
            let error: &(dyn std::error::Error + Send + Sync) = &error;
            let message = error.to_string();
            assert!(message.contains("compression"));
            assert!(message.contains(input));
        }
    }
}
