//! Environment variables resource detector
//!
//! Implementation of `ResourceDetector` to extract a `Resource` from environment
//! variables.
use crate::resource::{Resource, ResourceDetector};
use opentelemetry::{otel_warn, Key, KeyValue, Value};
use percent_encoding::percent_decode_str;
use std::env;

const OTEL_RESOURCE_ATTRIBUTES: &str = "OTEL_RESOURCE_ATTRIBUTES";
const OTEL_SERVICE_NAME: &str = "OTEL_SERVICE_NAME";

/// EnvResourceDetector extract resource from environment variable
/// `OTEL_RESOURCE_ATTRIBUTES`. See [OpenTelemetry Resource
/// Spec](https://github.com/open-telemetry/opentelemetry-specification/blob/main/specification/resource/sdk.md#specifying-resource-information-via-an-environment-variable)
/// for details.
#[derive(Debug)]
pub struct EnvResourceDetector {
    _private: (),
}

impl ResourceDetector for EnvResourceDetector {
    fn detect(&self) -> Resource {
        match env::var(OTEL_RESOURCE_ATTRIBUTES) {
            Ok(s) if !s.is_empty() => construct_otel_resources(s),
            Ok(_) | Err(_) => Resource::empty(), // return empty resource
        }
    }
}

impl EnvResourceDetector {
    /// Create `EnvResourceDetector` instance.
    pub fn new() -> Self {
        EnvResourceDetector { _private: () }
    }
}

impl Default for EnvResourceDetector {
    fn default() -> Self {
        EnvResourceDetector::new()
    }
}

/// Extract key value pairs and construct a resource from resources string like
/// key1=value1,key2=value2,...
///
/// Keys and values are percent-decoded. As required by the specification, the
/// whole string is discarded if any of them does not decode to valid UTF-8.
fn construct_otel_resources(s: String) -> Resource {
    let attributes = s
        .split_terminator(',')
        .filter_map(|entry| entry.split_once('='))
        .map(|(key, value)| {
            // Whitespace is trimmed before decoding so that encoded whitespace
            // such as `%20` is kept.
            Some(KeyValue::new(decode(key.trim())?, decode(value.trim())?))
        })
        .collect::<Option<Vec<_>>>();

    match attributes {
        Some(attributes) => Resource::builder_empty()
            .with_attributes(attributes)
            .build(),
        None => {
            otel_warn!(
                name: "EnvResourceDetector.Detect.InvalidUtf8",
                message = "OTEL_RESOURCE_ATTRIBUTES is ignored because a key or value does not percent-decode to valid UTF-8",
            );
            Resource::empty()
        }
    }
}

/// Percent-decodes `s`, or returns `None` if the result is not valid UTF-8.
///
/// A `%` that is not followed by two hexadecimal digits is kept as is.
fn decode(s: &str) -> Option<String> {
    percent_decode_str(s)
        .decode_utf8()
        .ok()
        .map(|decoded| decoded.into_owned())
}

/// There are attributes which MUST be provided by the SDK as specified in
/// [the Resource SDK specification]. This detector detects those attributes and
/// if the attribute cannot be detected, it uses the default value.
///
/// This detector will first try `OTEL_SERVICE_NAME` env. If it's not available,
/// then it will check the `OTEL_RESOURCE_ATTRIBUTES` env and see if it contains
/// `service.name` resource. If it's also not available, it will use `unknown_service`.
///
/// If users want to set an empty service name, they can provide
/// a resource with empty value and `service.name` key.
///
/// [the Resource SDK specification]:https://github.com/open-telemetry/opentelemetry-specification/blob/main/specification/resource/sdk.md#sdk-provided-resource-attributes
#[derive(Debug)]
pub struct SdkProvidedResourceDetector;

fn default_service_name() -> Value {
    // Fallback to unknown_service:<process.executable.name> per spec.
    // https://github.com/open-telemetry/opentelemetry-specification/blob/main/specification/resource/sdk.md#sdk-provided-resource-attributes
    if cfg!(miri) {
        return "unknown_service".into();
    }

    env::current_exe()
        .ok()
        .and_then(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(|name| format!("unknown_service:{}", name))
        })
        .unwrap_or_else(|| "unknown_service".to_string())
        .into()
}

impl ResourceDetector for SdkProvidedResourceDetector {
    fn detect(&self) -> Resource {
        Resource::builder_empty()
            .with_attributes([KeyValue::new(
                super::SERVICE_NAME,
                env::var(OTEL_SERVICE_NAME)
                    .ok()
                    .filter(|s| !s.is_empty())
                    .map(Value::from)
                    .or_else(|| {
                        EnvResourceDetector::new()
                            .detect()
                            .get(&Key::new(super::SERVICE_NAME))
                    })
                    .unwrap_or_else(default_service_name),
            )])
            .build()
    }
}

#[cfg(test)]
mod tests {
    use crate::resource::env::{
        SdkProvidedResourceDetector, OTEL_RESOURCE_ATTRIBUTES, OTEL_SERVICE_NAME,
    };
    use crate::resource::{EnvResourceDetector, Resource, ResourceDetector};
    use opentelemetry::{Key, KeyValue, Value};

    #[test]
    fn test_read_from_env() {
        temp_env::with_vars(
            [
                (
                    "OTEL_RESOURCE_ATTRIBUTES",
                    Some("key=value, k = v , a= x, a=z,base64=SGVsbG8sIFdvcmxkIQ==,encoded=user%20id%3D42%2C%20name%3D%22foo%22,enc%2Ckey%3D=encoded key,utf8=caf%C3%A9,space= %20x%20 ,literal=100%,no_hex=%zz"),
                ),
                ("IRRELEVANT", Some("20200810")),
            ],
            || {
                let detector = EnvResourceDetector::new();
                let resource = detector.detect();
                assert_eq!(
                    resource,
                    Resource::builder_empty()
                        .with_attributes([
                            KeyValue::new("key", "value"),
                            KeyValue::new("k", "v"),
                            KeyValue::new("a", "x"),
                            KeyValue::new("a", "z"),
                            KeyValue::new("base64", "SGVsbG8sIFdvcmxkIQ=="), // base64('Hello, World!')
                            // Keys and values are percent-decoded per the Resource SDK spec.
                            KeyValue::new("encoded", "user id=42, name=\"foo\""),
                            KeyValue::new("enc,key=", "encoded key"),
                            KeyValue::new("utf8", "café"),
                            // Only unencoded surrounding whitespace is trimmed.
                            KeyValue::new("space", " x "),
                            // A `%` that does not start an escape is kept.
                            KeyValue::new("literal", "100%"),
                            KeyValue::new("no_hex", "%zz"),
                        ])
                        .build()
                );
            },
        );

        temp_env::with_var(OTEL_RESOURCE_ATTRIBUTES, None::<&str>, || {
            let detector = EnvResourceDetector::new();
            let resource = detector.detect();
            assert!(resource.is_empty());
        });
    }

    #[test]
    fn test_read_from_env_discards_all_on_invalid_utf8() {
        // The whole variable is discarded if any key or value does not
        // percent-decode to valid UTF-8.
        for value in ["key=value,bad=%FF", "%FF=bad,key=value", "key=%C3"] {
            temp_env::with_var(OTEL_RESOURCE_ATTRIBUTES, Some(value), || {
                let resource = EnvResourceDetector::new().detect();
                assert!(resource.is_empty(), "{value}");
            });
        }
    }

    #[test]
    fn test_sdk_provided_resource_detector() {
        // Ensure no env var set - should fallback to unknown_service:<executable_name>
        // For cargo tests, the executable name is typically <crate_name>-<hash>
        let no_env = SdkProvidedResourceDetector.detect();
        let service_name = no_env
            .get(&Key::from_static_str(crate::resource::SERVICE_NAME))
            .map(|v| v.to_string())
            .unwrap();

        if cfg!(miri) {
            assert_eq!(service_name, "unknown_service");
        } else {
            assert!(
                service_name.starts_with("unknown_service:opentelemetry_sdk-"),
                "Expected service name to start with 'unknown_service:opentelemetry_sdk-', got: {}",
                service_name
            );
        }

        temp_env::with_var(OTEL_SERVICE_NAME, Some("test service"), || {
            let with_service = SdkProvidedResourceDetector.detect();
            assert_eq!(
                with_service.get(&Key::from_static_str(crate::resource::SERVICE_NAME)),
                Some(Value::from("test service")),
            )
        });

        temp_env::with_var(
            OTEL_RESOURCE_ATTRIBUTES,
            Some("service.name=test service1"),
            || {
                let with_service = SdkProvidedResourceDetector.detect();
                assert_eq!(
                    with_service.get(&Key::from_static_str(crate::resource::SERVICE_NAME)),
                    Some(Value::from("test service1")),
                )
            },
        );

        // OTEL_SERVICE_NAME takes priority
        temp_env::with_vars(
            [
                (OTEL_SERVICE_NAME, Some("test service")),
                (OTEL_RESOURCE_ATTRIBUTES, Some("service.name=test service3")),
            ],
            || {
                let with_service = SdkProvidedResourceDetector.detect();
                assert_eq!(
                    with_service.get(&Key::from_static_str(crate::resource::SERVICE_NAME)),
                    Some(Value::from("test service"))
                );
            },
        );
    }
}
