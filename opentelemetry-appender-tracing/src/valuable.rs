//! Conversion of [`valuable::Value`] into OpenTelemetry [`AnyValue`].

use opentelemetry::{logs::AnyValue, Key};
use std::collections::HashMap;
use valuable::{Fields, NamedValues, TupleDef, Value, Visit};

/// Converts a [`valuable::Value`] into an [`AnyValue`], preserving its structure.
///
/// Returns `None` for [`Value::Unit`] (which also represents `Option::None`), as
/// `AnyValue` has no representation for an empty value. Such values are omitted.
pub(crate) fn to_any_value(value: Value<'_>) -> Option<AnyValue> {
    let any_value = match value {
        Value::Bool(v) => AnyValue::from(v),
        Value::Char(v) => AnyValue::from(v.to_string()),
        Value::F32(v) => AnyValue::from(v),
        Value::F64(v) => AnyValue::from(v),
        Value::I8(v) => AnyValue::from(v),
        Value::I16(v) => AnyValue::from(v),
        Value::I32(v) => AnyValue::from(v),
        Value::I64(v) => AnyValue::from(v),
        Value::I128(v) => AnyValue::from(v),
        Value::Isize(v) => AnyValue::from(v),
        Value::U8(v) => AnyValue::from(v),
        Value::U16(v) => AnyValue::from(v),
        Value::U32(v) => AnyValue::from(v),
        Value::U64(v) => AnyValue::from(v),
        Value::U128(v) => AnyValue::from(v),
        Value::Usize(v) => AnyValue::from(v),
        Value::String(v) => AnyValue::from(v.to_owned()),
        Value::Path(v) => AnyValue::from(v.display().to_string()),
        Value::Error(v) => AnyValue::from(v.to_string()),
        Value::Unit => return None,
        Value::Listable(v) => {
            let mut visitor = ListVisitor(Vec::with_capacity(v.size_hint().0));
            v.visit(&mut visitor);
            visitor.into_any_value()
        }
        Value::Tuplable(v) => {
            // Knowing size ahead of time we can allocate the exact space needed or return early
            let capacity = match v.definition() {
                TupleDef::Static { fields: 0, .. } => return None,
                TupleDef::Static { fields, .. } => fields,
                TupleDef::Dynamic {
                    fields: (lower_bound, _),
                    ..
                } => lower_bound,
                _ => 0,
            };
            let mut visitor = ListVisitor(Vec::with_capacity(capacity));
            v.visit(&mut visitor);

            // For consistency with returning `None` on unit tuples a custom dynamic `Tuplable`
            // that ends up inserting no values also returns None
            if visitor.len() == 0 {
                return None;
            }
            visitor.into_any_value()
        }
        Value::Mappable(v) => {
            let mut visitor = MapVisitor(HashMap::with_capacity(v.size_hint().0));
            v.visit(&mut visitor);
            visitor.into_any_value()
        }
        Value::Structable(v) => {
            fields_to_any_value(v.definition().fields(), |visitor| v.visit(visitor))?
        }
        Value::Enumerable(v) => {
            let variant = v.variant();
            let name = variant.name();
            if let Some(inner) = fields_to_any_value(variant.fields(), |visitor| v.visit(visitor)) {
                // variants are represented as `{ variant_name: fields }`.
                AnyValue::Map(Box::new(HashMap::from([(
                    Key::new(name.to_owned()),
                    inner,
                )])))
            } else {
                // Unit variants are represented by their name. Newtype variants wrapping
                // `None` (e.g. `Guest(None)`) end up here too, as the name is more useful
                // than omitting the value entirely.
                AnyValue::from(name.to_owned())
            }
        }
        // `Value` is non-exhaustive; fall back to `Debug` formatting for future variants.
        _ => AnyValue::from(format!("{value:?}")),
    };
    Some(any_value)
}

/// Converts the fields of a struct or enum variant. Named fields become a `Map`,
/// a single unnamed field (newtype) is unwrapped and other unnamed fields become a `ListAny`.
///
/// The shape of unnamed fields is decided by the declared field count, not by how many
/// values were actually visited, so that filtered-out `None` fields do not change the
/// resulting type (e.g. `Pair(None, 1)` stays a `ListAny`). A declared count of `0` means
/// either a unit-like tuple struct/variant or a dynamic type whose fields are unknown
/// ahead of time; only then is the visited count used. `None` is returned when there
/// is nothing to represent: no fields at all, or a newtype wrapping `None`.
fn fields_to_any_value(
    fields: &Fields<'_>,
    visit: impl FnOnce(&mut dyn Visit),
) -> Option<AnyValue> {
    match fields {
        Fields::Named(named) => {
            let mut visitor = MapVisitor(HashMap::with_capacity(named.len()));
            visit(&mut visitor);
            Some(visitor.into_any_value())
        }
        Fields::Unnamed(len) => {
            let mut visitor = ListVisitor(Vec::with_capacity(*len));
            visit(&mut visitor);
            match (*len, visitor.len()) {
                (0, 0) => None,
                (1, _) | (0, 1) => visitor.0.pop(),
                _ => Some(visitor.into_any_value()),
            }
        }
    }
}

struct ListVisitor(Vec<AnyValue>);

impl ListVisitor {
    fn into_any_value(self) -> AnyValue {
        AnyValue::ListAny(Box::new(self.0))
    }

    fn len(&self) -> usize {
        self.0.len()
    }
}

impl Visit for ListVisitor {
    fn visit_value(&mut self, value: Value<'_>) {
        self.0.extend(to_any_value(value));
    }

    /// NOTE: `AnyValue` does not have an equivalent to represent `None`,
    /// this matches appender-log thus empty values will be filtered,
    /// changing order in anonymous structs and reducing size of lists
    fn visit_unnamed_fields(&mut self, values: &[Value<'_>]) {
        self.0
            .extend(values.iter().copied().filter_map(to_any_value));
    }
}

struct MapVisitor(HashMap<Key, AnyValue>);

impl MapVisitor {
    fn into_any_value(self) -> AnyValue {
        AnyValue::Map(Box::new(self.0))
    }
}

impl Visit for MapVisitor {
    fn visit_value(&mut self, _value: Value<'_>) {}

    fn visit_named_fields(&mut self, named_values: &NamedValues<'_>) {
        for (field, value) in named_values {
            if let Some(value) = to_any_value(*value) {
                self.0.insert(Key::new(field.name().to_owned()), value);
            }
        }
    }

    fn visit_entry(&mut self, key: Value<'_>, value: Value<'_>) {
        if let Some(value) = to_any_value(value) {
            let key = match key {
                Value::String(key) => key.to_owned(),
                key => format!("{key:?}"),
            };
            self.0.insert(Key::new(key), value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::to_any_value;
    use opentelemetry::{logs::AnyValue, Key};
    use std::collections::HashMap;
    use valuable::{EnumDef, Enumerable, Valuable, Value, VariantDef};

    #[derive(Valuable)]
    struct User {
        name: &'static str,
        age: u8,
        email: Option<&'static str>,
        roles: Vec<Role>,
        address: Address,
        dyn_variants: Vec<DynEnum>,
    }

    #[derive(Valuable)]
    struct Address(&'static str, u16);

    #[derive(Valuable)]
    enum Role {
        Admin,
        Member { team: &'static str },
        Guest(u64),
    }

    #[derive(Valuable)]
    struct Node {
        value: i64,
        child: Option<Box<Node>>,
    }

    type DynVisitFn = Box<dyn Fn(&mut dyn valuable::Visit)>;

    struct DynEnum {
        name: &'static str,
        variant: &'static str,
        visitor: DynVisitFn,
    }

    impl Valuable for DynEnum {
        fn as_value(&self) -> valuable::Value<'_> {
            Value::Enumerable(self)
        }

        fn visit(&self, visit: &mut dyn valuable::Visit) {
            (self.visitor)(visit)
        }
    }

    impl Enumerable for DynEnum {
        fn definition(&self) -> valuable::EnumDef<'_> {
            EnumDef::new_dynamic(self.name, &[])
        }

        // Since the fields of our dynamic enum are produced only on inspection we cannot know
        // how many they are at this time, so we return valuable::Fields::Unnamed(0)
        fn variant(&self) -> valuable::Variant<'_> {
            valuable::Variant::Dynamic(VariantDef::new(self.variant, valuable::Fields::Unnamed(0)))
        }
    }

    fn map<const N: usize>(entries: [(&'static str, AnyValue); N]) -> AnyValue {
        AnyValue::Map(Box::new(
            entries
                .into_iter()
                .map(|(k, v)| (Key::from_static_str(k), v))
                .collect(),
        ))
    }

    #[test]
    fn primitives() {
        assert_eq!(to_any_value(true.as_value()), Some(AnyValue::Boolean(true)));
        assert_eq!(to_any_value('x'.as_value()), Some(AnyValue::from("x")));
        assert_eq!(to_any_value(1.5f32.as_value()), Some(AnyValue::Double(1.5)));
        assert_eq!(to_any_value(42u8.as_value()), Some(AnyValue::Int(42)));
        assert_eq!(to_any_value((-42i32).as_value()), Some(AnyValue::Int(-42)));
        assert_eq!(
            to_any_value(u64::MAX.as_value()),
            Some(AnyValue::from(u64::MAX.to_string()))
        );
        assert_eq!(
            to_any_value("otel".as_value()),
            Some(AnyValue::from("otel"))
        );
        assert_eq!(to_any_value(valuable::Value::Unit), None);
        assert_eq!(to_any_value(None::<u8>.as_value()), None);
    }

    #[test]
    fn unit_tuple_is_omitted() {
        // Unlike `Option::None`, `()` is a `Tuplable` rather than `Value::Unit`.
        assert!(matches!(().as_value(), valuable::Value::Tuplable(_)));
        assert_eq!(to_any_value(().as_value()), None);
    }

    #[test]
    fn collections() {
        assert_eq!(
            to_any_value(vec![1i64, 2, 3].as_value()),
            Some(AnyValue::ListAny(Box::new(vec![
                AnyValue::Int(1),
                AnyValue::Int(2),
                AnyValue::Int(3),
            ])))
        );
        assert_eq!(
            to_any_value(("a", 1i64).as_value()),
            Some(AnyValue::ListAny(Box::new(vec![
                AnyValue::from("a"),
                AnyValue::Int(1),
            ])))
        );
        let entries = HashMap::from([("key", 1i64)]);
        assert_eq!(
            to_any_value(entries.as_value()),
            Some(map([("key", AnyValue::Int(1))]))
        );
    }

    #[test]
    fn structs_and_enums() {
        let dyn_variants = vec![
            DynEnum {
                name: "MyDynEnum",
                variant: "Unit",
                visitor: Box::new(|_| {}),
            },
            DynEnum {
                name: "MyDynEnum",
                variant: "Wrapper",
                visitor: Box::new(|visit| visit.visit_unnamed_fields(&[Value::I32(0)])),
            },
            DynEnum {
                name: "MyDynEnum",
                variant: "Tuples",
                visitor: Box::new(|visit| {
                    visit.visit_unnamed_fields(&[Value::I32(0), Value::I32(1)])
                }),
            },
        ];
        let user = User {
            name: "otel",
            age: 7,
            email: None,
            roles: vec![Role::Admin, Role::Member { team: "rust" }, Role::Guest(1)],
            address: Address("main street", 1),
            dyn_variants,
        };
        let expected = map([
            ("name", AnyValue::from("otel")),
            ("age", AnyValue::Int(7)),
            (
                "roles",
                AnyValue::ListAny(Box::new(vec![
                    AnyValue::from("Admin"),
                    map([("Member", map([("team", AnyValue::from("rust"))]))]),
                    map([("Guest", AnyValue::Int(1))]),
                ])),
            ),
            (
                "address",
                AnyValue::ListAny(Box::new(vec![
                    AnyValue::from("main street"),
                    AnyValue::Int(1),
                ])),
            ),
            (
                "dyn_variants",
                AnyValue::ListAny(Box::new(vec![
                    AnyValue::from("Unit"),
                    map([("Wrapper", AnyValue::Int(0))]),
                    map([(
                        "Tuples",
                        AnyValue::ListAny(Box::new(vec![AnyValue::Int(0), AnyValue::Int(1)])),
                    )]),
                ])),
            ),
        ]);
        assert_eq!(to_any_value(user.as_value()), Some(expected));
    }

    #[derive(Valuable)]
    struct Empty();

    #[derive(Valuable)]
    struct Pair(Option<&'static str>, Option<u16>);

    #[derive(Valuable)]
    struct Wrapper(Option<u16>);

    #[derive(Valuable)]
    enum Shape {
        Maybe(Option<u64>),
        Pair(Option<u64>, Option<u64>),
    }

    #[test]
    fn empty_tuple_struct_is_omitted() {
        // Consistent with `()` and empty `Tuplable`s.
        assert_eq!(to_any_value(Empty().as_value()), None);
    }

    #[test]
    fn unnamed_fields_shape_follows_declared_count() {
        // Filtered-out `None` fields must not change a multi-field tuple into a scalar.
        assert_eq!(
            to_any_value(Pair(Some("a"), Some(1)).as_value()),
            Some(AnyValue::ListAny(Box::new(vec![
                AnyValue::from("a"),
                AnyValue::Int(1),
            ])))
        );
        assert_eq!(
            to_any_value(Pair(None, Some(1)).as_value()),
            Some(AnyValue::ListAny(Box::new(vec![AnyValue::Int(1)])))
        );
        assert_eq!(
            to_any_value(Pair(None, None).as_value()),
            Some(AnyValue::ListAny(Box::default()))
        );

        // Newtypes are unwrapped, and omitted when wrapping `None`.
        assert_eq!(
            to_any_value(Wrapper(Some(1)).as_value()),
            Some(AnyValue::Int(1))
        );
        assert_eq!(to_any_value(Wrapper(None).as_value()), None);
    }

    #[test]
    fn enum_variants_with_none_fields() {
        assert_eq!(
            to_any_value(Shape::Maybe(Some(1)).as_value()),
            Some(map([("Maybe", AnyValue::Int(1))]))
        );
        // A newtype variant wrapping `None` is represented by its name.
        assert_eq!(
            to_any_value(Shape::Maybe(None).as_value()),
            Some(AnyValue::from("Maybe"))
        );
        assert_eq!(
            to_any_value(Shape::Pair(None, Some(1)).as_value()),
            Some(map([(
                "Pair",
                AnyValue::ListAny(Box::new(vec![AnyValue::Int(1)]))
            )]))
        );
        assert_eq!(
            to_any_value(Shape::Pair(None, None).as_value()),
            Some(map([("Pair", AnyValue::ListAny(Box::default()))]))
        );
    }

    #[test]
    fn nested() {
        let node = (1..=64)
            .rev()
            .fold(None, |child, value| Some(Box::new(Node { value, child })));
        let expected = (1..=64).rev().fold(None, |child, value| {
            let value = ("value", AnyValue::Int(value));
            Some(match child {
                Some(child) => map([value, ("child", child)]),
                None => map([value]),
            })
        });
        assert_eq!(to_any_value(node.as_value()), expected);
    }
}
