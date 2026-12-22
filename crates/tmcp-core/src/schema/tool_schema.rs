//! Tool schemas: their generation from Rust types, and their validation.

use std::{collections::HashMap, fmt::Display, mem, ptr, sync::Arc};

use jsonschema::{ReferencingError, Registry, RegistryBuilder, Uri, uri};
use schemars::generate::SchemaSettings;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// A JSON Schema object defining the input or output schema for a tool.
///
/// tmcp defaults tool schemas to JSON Schema 2020-12.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ToolSchema(pub Value);

/// Reusable validator compiled from a tool schema.
#[derive(Clone)]
pub struct ToolSchemaValidator {
    /// Shared compiled validator.
    validator: Arc<jsonschema::Validator>,
}

/// Failure to compile a tool schema.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("tool schema compilation failed: {message}")]
pub struct ToolSchemaCompileError {
    /// Underlying schema diagnostic.
    message: String,
}

impl ToolSchemaCompileError {
    /// Return the underlying schema diagnostic without tmcp's display prefix.
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// Failure to validate a value against a compiled tool schema.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("tool result did not match its schema: {message}")]
pub struct ToolSchemaValidationError {
    /// Underlying validation diagnostic.
    message: String,
}

impl ToolSchemaValidationError {
    /// Return the underlying validation diagnostic without tmcp's display
    /// prefix.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl From<Value> for ToolSchema {
    fn from(value: Value) -> Self {
        Self(value)
    }
}

impl Default for ToolSchema {
    fn default() -> Self {
        Self(serde_json::json!({
            "type": "object"
        }))
    }
}

/// The deepest nesting of a schema that `ToolSchema::compile` accepts.
const MAX_SCHEMA_DEPTH: usize = 64;
/// The most JSON objects in a schema that `ToolSchema::compile` accepts.
const MAX_SCHEMA_OBJECTS: usize = 10_000;
/// The URI under which the bounds check registers a schema.
const SCHEMA_URI: &str = "json-schema:///";

/// The size of a schema with every reference expanded.
#[derive(Clone, Copy, Default)]
struct Extent {
    /// The number of JSON objects.
    objects: usize,
    /// The nesting depth.
    depth: usize,
}

impl Extent {
    /// Add a part that sits beside the others.
    fn add(&mut self, part: Self) {
        self.objects = self.objects.saturating_add(part.objects);
        self.depth = self.depth.max(part.depth);
    }
}

/// Measures a schema with every reference expanded, as a validator walks it.
struct SchemaMeter<'r> {
    /// Resolves references.
    registry: &'r Registry<'r>,
    /// The extent of each reference target, by address. A target that is
    /// still being measured counts as nothing, so a cycle counts once.
    targets: HashMap<*const Value, Extent>,
}

impl<'r> SchemaMeter<'r> {
    /// Measure `value`, which sits `depth` levels deep under the base URI
    /// `base`, and fail when the schema is over a bound.
    fn measure(
        &mut self,
        value: &'r Value,
        base: &Uri<String>,
        depth: usize,
    ) -> Result<Extent, ToolSchemaCompileError> {
        check_depth(depth)?;
        let mut extent = Extent::default();
        match value {
            Value::Object(map) => {
                extent.objects = 1;
                let id = map.get("$id").and_then(Value::as_str);
                let own = id.and_then(|id| self.registry.resolve_uri(&base.borrow(), id).ok());
                let base = own.as_deref().unwrap_or(base);
                for child in map.values() {
                    extent.add(self.measure(child, base, depth + 1)?);
                }
                for keyword in ["$ref", "$dynamicRef", "$recursiveRef"] {
                    if let Some(reference) = map.get(keyword).and_then(Value::as_str) {
                        extent.add(self.measure_target(reference, base, depth + 1)?);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    extent.add(self.measure(item, base, depth + 1)?);
                }
            }
            _ => {}
        }
        if extent.objects > MAX_SCHEMA_OBJECTS {
            return Err(ToolSchemaCompileError {
                message: format!("the schema has more than {MAX_SCHEMA_OBJECTS} objects"),
            });
        }
        extent.depth += 1;
        Ok(extent)
    }

    /// Measure the target of `reference` once. The compiler reports one that
    /// does not resolve.
    fn measure_target(
        &mut self,
        reference: &str,
        base: &Uri<String>,
        depth: usize,
    ) -> Result<Extent, ToolSchemaCompileError> {
        let resolver = self.registry.resolver(base.clone());
        let Ok(target) = resolver.lookup(reference) else {
            return Ok(Extent::default());
        };
        let key = ptr::from_ref(target.contents());
        if let Some(extent) = self.targets.get(&key) {
            check_depth(depth.saturating_add(extent.depth).saturating_sub(1))?;
            return Ok(*extent);
        }
        self.targets.insert(key, Extent::default());
        let extent = self.measure(target.contents(), &target.resolver().base_uri(), depth)?;
        self.targets.insert(key, extent);
        Ok(extent)
    }
}

/// Check one nesting depth against its bound.
fn check_depth(depth: usize) -> Result<(), ToolSchemaCompileError> {
    if depth > MAX_SCHEMA_DEPTH {
        return Err(ToolSchemaCompileError {
            message: format!("the schema nests deeper than {MAX_SCHEMA_DEPTH} levels"),
        });
    }
    Ok(())
}

/// Check that `schema`, with its references expanded, nests at most
/// `MAX_SCHEMA_DEPTH` deep and holds at most `MAX_SCHEMA_OBJECTS` objects, so
/// that a hostile schema cannot exhaust the stack, the memory, or the time of
/// the compiler and the validator.
fn check_schema_bounds(schema: &Value) -> Result<(), ToolSchemaCompileError> {
    let failed = |error: ReferencingError| ToolSchemaCompileError {
        message: error.to_string(),
    };
    let registry = Registry::new()
        .add(SCHEMA_URI, schema)
        .and_then(RegistryBuilder::prepare)
        .map_err(failed)?;
    let base = uri::from_str(SCHEMA_URI).map_err(failed)?;
    let mut meter = SchemaMeter {
        registry: &registry,
        targets: HashMap::new(),
    };
    meter.measure(schema, &base, 1).map(|_| ())
}

impl ToolSchema {
    /// Compile this schema for repeated validation.
    ///
    /// A schema without `$schema` is JSON Schema 2020-12; one with `$schema`
    /// uses that dialect, and an unknown dialect fails. A `$ref` resolves only
    /// within the schema: the compiler fetches nothing from the network or
    /// the file system, and an unresolved reference fails. With its references
    /// expanded, the schema may nest at most 64 levels deep and hold at most
    /// 10,000 objects; a recursive reference counts once.
    pub fn compile(&self) -> Result<ToolSchemaValidator, ToolSchemaCompileError> {
        check_schema_bounds(&self.0)?;
        jsonschema::Validator::options()
            .build(&self.0)
            .map(|validator| ToolSchemaValidator {
                validator: Arc::new(validator),
            })
            .map_err(|error| ToolSchemaCompileError {
                message: error.to_string(),
            })
    }

    /// Get the schema description if present.
    ///
    /// This extracts the "description" field from the root of the JSON Schema.
    pub fn description(&self) -> Option<&str> {
        self.0.get("description").and_then(|v| v.as_str())
    }

    /// Get the schema title if present.
    ///
    /// This extracts the "title" field from the root of the JSON Schema.
    pub fn title(&self) -> Option<&str> {
        self.0.get("title").and_then(|v| v.as_str())
    }

    /// Get the schema type (e.g., "object", "string").
    pub fn schema_type(&self) -> Option<&str> {
        self.0.get("type").and_then(|v| v.as_str())
    }

    /// Get the properties map if this is an object schema.
    pub fn properties(&self) -> Option<&serde_json::Map<String, Value>> {
        self.0.get("properties").and_then(|v| v.as_object())
    }

    /// Get the required field names if this is an object schema.
    pub fn required(&self) -> Option<Vec<&str>> {
        self.0
            .get("required")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
    }

    /// Add a property schema.
    pub fn with_property(mut self, name: impl Into<String>, schema: Value) -> Self {
        if let Some(obj) = self.0.as_object_mut() {
            let properties = obj
                .entry("properties")
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            if let Some(props) = properties.as_object_mut() {
                props.insert(name.into(), schema);
            }
        }
        self
    }

    /// Add a required property name.
    pub fn with_required(mut self, name: impl Into<String>) -> Self {
        if let Some(obj) = self.0.as_object_mut() {
            let required = obj
                .entry("required")
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(arr) = required.as_array_mut() {
                arr.push(Value::String(name.into()));
            }
        }
        self
    }

    /// Add one required property from a `JsonSchema` type.
    pub fn with_required_property<T: schemars::JsonSchema>(
        mut self,
        name: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        let name = name.into();
        let mut settings = SchemaSettings::draft2020_12();
        settings.inline_subschemas = true;
        settings.meta_schema = None;
        let mut generator = settings.into_generator();
        let schema = generator.subschema_for::<T>();
        let mut value =
            serde_json::to_value(schema).unwrap_or_else(|_| Value::Object(Default::default()));
        simplify_schema_value(&mut value);
        if let Some(object) = value.as_object_mut() {
            object.insert("description".to_owned(), Value::String(description.into()));
        }
        self = self.with_property(name.clone(), value);
        if !self.is_required(&name) {
            self = self.with_required(name);
        }
        self
    }

    /// Build an input schema from a schemars JsonSchema type.
    ///
    /// This preserves the complete schema including descriptions, enums,
    /// formats, and all other JSON Schema features. A root with an object
    /// shape becomes `type: "object"`, as the input of a tool must be.
    pub fn from_json_schema<T: schemars::JsonSchema>() -> Self {
        let mut value = generated_schema::<T>();
        force_object_schema(&mut value);
        Self(value)
    }

    /// Build an output schema from a schemars JsonSchema type.
    ///
    /// The schema keeps the root that schemars generates, of any type. A
    /// legacy client receives only an object output schema: the legacy
    /// projection removes another, with the structured content it describes.
    pub fn output_from_json_schema<T: schemars::JsonSchema>() -> Self {
        Self(generated_schema::<T>())
    }

    /// Checks if a given property name is required in this schema.
    pub fn is_required(&self, name: &str) -> bool {
        self.required()
            .map(|req| req.contains(&name))
            .unwrap_or(false)
    }
}

impl ToolSchemaValidator {
    /// Validate a value against the compiled schema.
    pub fn validate(&self, value: &Value) -> Result<(), ToolSchemaValidationError> {
        if self.validator.is_valid(value) {
            return Ok(());
        }
        let message = first_error_message(self.validator.iter_errors(value));
        Err(ToolSchemaValidationError { message })
    }
}

/// Return the simplified 2020-12 schema of `T`, with its subschemas inline.
fn generated_schema<T: schemars::JsonSchema>() -> Value {
    let mut settings = SchemaSettings::draft2020_12();
    settings.inline_subschemas = true;
    settings.meta_schema = None;
    let schema = settings.into_generator().into_root_schema_for::<T>();
    let mut value =
        serde_json::to_value(&schema).unwrap_or_else(|_| Value::Object(Default::default()));
    simplify_schema_value(&mut value);
    value
}

/// Return the first validation diagnostic or a deterministic fallback.
fn first_error_message(errors: impl IntoIterator<Item = impl Display>) -> String {
    errors
        .into_iter()
        .next()
        .map(|error| error.to_string())
        .unwrap_or_else(|| "result did not match output schema".to_owned())
}

/// Normalize generated schemas for stricter JSON-schema consumers.
fn simplify_schema_value(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if let Some(replacement) = simplify_nullable_anyof(map) {
                *value = replacement;
                simplify_schema_value(value);
                return;
            }
            simplify_oneof_enum(map);
            for v in map.values_mut() {
                simplify_schema_value(v);
            }
        }
        Value::Array(items) => {
            for item in items {
                simplify_schema_value(item);
            }
        }
        _ => {}
    }
}

/// Collapse `anyOf` nullability into a nullable type when possible.
///
/// Only a schema that its `type` and simple bounds describe can widen its
/// type. One with fixed values or subschemas, such as a documented enum,
/// keeps the `anyOf`: `null` would satisfy the type and still fail them.
fn simplify_nullable_anyof(map: &serde_json::Map<String, Value>) -> Option<Value> {
    let other = match map.get("anyOf")?.as_array()?.as_slice() {
        [null, other] if is_null_schema(null) => other,
        [other, null] if is_null_schema(null) => other,
        _ => return None,
    };
    let mut replacement = other.as_object()?.clone();
    let fixed = [
        "enum", "const", "$ref", "oneOf", "anyOf", "allOf", "not", "if",
    ];
    if fixed
        .iter()
        .any(|keyword| replacement.contains_key(*keyword))
    {
        return None;
    }
    add_null_type(replacement.get_mut("type")?);
    for key in ["description", "title", "default", "examples"] {
        if let Some(value) = map.get(key) {
            replacement
                .entry(key.to_string())
                .or_insert_with(|| value.clone());
        }
    }
    Some(Value::Object(replacement))
}

/// Collapse `oneOf` const enums into a plain `enum`.
///
/// Variants that carry a `description` or `title` are left as `oneOf` so the
/// per-variant documentation reaches clients.
fn simplify_oneof_enum(map: &mut serde_json::Map<String, Value>) {
    let Some(Value::Array(one_of)) = map.get("oneOf") else {
        return;
    };
    if one_of.is_empty() || !one_of.iter().all(is_const_variant) {
        return;
    }
    if one_of.iter().any(has_variant_docs) {
        return;
    }

    let mut enums = Vec::with_capacity(one_of.len());
    let mut types = Vec::new();
    for entry in one_of {
        let Value::Object(obj) = entry else { continue };
        if let Some(const_val) = obj.get("const") {
            enums.push(const_val.clone());
        }
        if let Some(Value::String(ty)) = obj.get("type")
            && !types.iter().any(|t| t == ty)
        {
            types.push(ty.clone());
        }
    }
    if enums.is_empty() {
        return;
    }
    map.remove("oneOf");
    map.insert("enum".to_string(), Value::Array(enums));
    if !types.is_empty() {
        match map.get_mut("type") {
            Some(Value::String(existing)) => {
                let mut values = Vec::with_capacity(types.len() + 1);
                values.push(Value::String(mem::take(existing)));
                for ty in types {
                    if !values
                        .iter()
                        .any(|v| matches!(v, Value::String(s) if s == &ty))
                    {
                        values.push(Value::String(ty));
                    }
                }
                *map.get_mut("type").unwrap() = Value::Array(values);
            }
            Some(Value::Array(existing)) => {
                for ty in types {
                    if !existing
                        .iter()
                        .any(|v| matches!(v, Value::String(s) if s == &ty))
                    {
                        existing.push(Value::String(ty));
                    }
                }
            }
            Some(_) => {}
            None => {
                if types.len() == 1 {
                    map.insert("type".to_string(), Value::String(types.remove(0)));
                } else {
                    map.insert(
                        "type".to_string(),
                        Value::Array(types.into_iter().map(Value::String).collect()),
                    );
                }
            }
        }
    }
}

/// Check whether a const variant carries documentation that must be preserved.
fn has_variant_docs(value: &Value) -> bool {
    let Value::Object(obj) = value else {
        return false;
    };
    obj.contains_key("description") || obj.contains_key("title")
}

/// Check whether a schema entry looks like a simple const enum variant.
fn is_const_variant(value: &Value) -> bool {
    let Value::Object(obj) = value else {
        return false;
    };
    if !obj.contains_key("const") {
        return false;
    }
    obj.keys().all(|key| {
        matches!(
            key.as_str(),
            "const" | "description" | "type" | "title" | "deprecated"
        )
    })
}

/// Check whether a schema entry allows null and nothing else.
fn is_null_schema(value: &Value) -> bool {
    value.get("type").is_some_and(|name| name == "null")
}

/// Add `null` to the types of a `type` keyword.
fn add_null_type(schema_type: &mut Value) {
    if let Value::String(name) = schema_type {
        *schema_type = Value::Array(vec![Value::String(mem::take(name))]);
    }
    if let Value::Array(names) = schema_type
        && !names.iter().any(|name| name == "null")
    {
        names.push(Value::String("null".to_owned()));
    }
}

/// Ensure the root schema for tool inputs is an object schema.
fn force_object_schema(value: &mut Value) {
    let Value::Object(map) = value else {
        return;
    };

    let has_object_shape = map.contains_key("properties")
        || map.contains_key("required")
        || map.contains_key("additionalProperties");

    match map.get_mut("type") {
        Some(Value::String(ty)) => {
            if ty != "object" && has_object_shape {
                *ty = "object".to_string();
            }
        }
        Some(Value::Array(types)) => {
            let has_object = types
                .iter()
                .any(|v| matches!(v, Value::String(s) if s == "object"));
            if has_object || has_object_shape {
                map.insert("type".to_string(), Value::String("object".to_string()));
            }
        }
        Some(_) => {
            if has_object_shape {
                map.insert("type".to_string(), Value::String("object".to_string()));
            }
        }
        None => {
            if has_object_shape {
                map.insert("type".to_string(), Value::String("object".to_string()));
            }
        }
    }

    if matches!(map.get("type"), Some(Value::String(s)) if s == "object") {
        map.entry("properties")
            .or_insert_with(|| Value::Object(Default::default()));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use schemars::JsonSchema;
    use serde_json::json;

    use super::*;

    #[test]
    fn compile_bounds_the_depth_and_size_of_a_schema() {
        let mut deep = json!({"type": "string"});
        for _ in 0..70 {
            deep = json!({"type": "object", "properties": {"a": deep}});
        }
        let error = ToolSchema(deep).compile().err().expect("too deep");
        assert!(error.message().contains("deeper than 64"), "{error}");

        let properties: serde_json::Map<String, Value> = (0..10_001)
            .map(|index| (format!("p{index}"), json!({"type": "string"})))
            .collect();
        let wide = json!({"type": "object", "properties": properties});
        let error = ToolSchema(wide).compile().err().expect("too large");
        assert!(error.message().contains("more than 10000"), "{error}");

        let external =
            json!({"type": "object", "properties": {"a": {"$ref": "https://example.com/s"}}});
        assert!(ToolSchema(external).compile().is_err());
        let dialect = json!({"$schema": "https://example.com/dialect", "type": "object"});
        assert!(ToolSchema(dialect).compile().is_err());
    }

    #[test]
    fn compile_bounds_the_expansion_of_references() {
        // Each definition refers to the next one twice: a small document whose
        // expansion has 2^40 nodes.
        let mut defs: serde_json::Map<String, Value> = (0..40)
            .map(|index| {
                let next = json!({"$ref": format!("#/$defs/a{}", index + 1)});
                (format!("a{index}"), json!({"allOf": [next, next]}))
            })
            .collect();
        defs.insert("a40".to_owned(), json!({"type": "string"}));
        let doubling = json!({"$defs": defs, "$ref": "#/$defs/a0"});
        assert!(ToolSchema(doubling).compile().is_err());

        let anchored = json!({
            "$id": "https://example.com/root",
            "$defs": {
                "list": {
                    "$id": "list",
                    "type": "object",
                    "properties": {"next": {"$ref": "#"}, "name": {"$ref": "root#name"}}
                },
                "name": {"$anchor": "name", "type": "string"}
            },
            "$ref": "list"
        });
        let validator = ToolSchema(anchored).compile().expect("a recursive schema");
        assert!(validator.validate(&json!({"next": {"name": "a"}})).is_ok());
        assert!(validator.validate(&json!({"next": {"name": 1}})).is_err());
    }

    #[test]
    fn an_optional_field_accepts_its_type_and_null() {
        #[derive(JsonSchema)]
        #[expect(dead_code, reason = "only the schema of the type is used")]
        enum Documented {
            /// Run in fast mode.
            Fast,
            /// Run in thorough mode.
            Thorough,
        }
        #[derive(JsonSchema)]
        #[expect(dead_code, reason = "only the schema of the type is used")]
        enum Plain {
            Alpha,
            Beta,
        }
        #[derive(JsonSchema)]
        #[expect(dead_code, reason = "only the schema of the type is used")]
        struct Params {
            mode: Option<Documented>,
            plain: Option<Plain>,
            tree: Option<Box<Self>>,
            count: Option<u8>,
        }
        let schema = ToolSchema::from_json_schema::<Params>();
        let validator = schema.compile().expect("compile schema");
        for valid in [
            json!({"mode": "Fast", "plain": "Alpha", "tree": {"mode": "Thorough"}, "count": 1}),
            json!({"mode": null, "plain": null, "tree": null, "count": null}),
            json!({}),
        ] {
            assert!(validator.validate(&valid).is_ok(), "{valid}: {schema:?}");
        }
        for invalid in [json!({"mode": "Slow"}), json!({"count": "1"})] {
            assert!(validator.validate(&invalid).is_err(), "{invalid}");
        }
        assert_eq!(
            schema.properties().unwrap()["count"]["type"],
            json!(["integer", "null"])
        );
    }

    #[test]
    fn output_schemas_keep_their_generated_root() {
        #[derive(schemars::JsonSchema)]
        #[expect(dead_code, reason = "only the schema of the type is used")]
        struct Point {
            x: i64,
        }
        let output = ToolSchema::output_from_json_schema::<Option<Point>>();
        assert_eq!(output.0["type"], json!(["object", "null"]));
        let list = ToolSchema::output_from_json_schema::<Vec<Point>>();
        assert_eq!(list.schema_type(), Some("array"));
        let input = ToolSchema::from_json_schema::<Option<Point>>();
        assert_eq!(input.schema_type(), Some("object"));
    }

    #[derive(JsonSchema, Serialize)]
    struct TestInput {
        name: String,
        age: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        email: Option<String>,
    }

    #[test]
    fn test_tool_input_schema_from_json_schema() {
        let schema = ToolSchema::from_json_schema::<TestInput>();

        assert_eq!(schema.schema_type(), Some("object"));

        let properties = schema.properties().expect("Should have properties");
        assert!(properties.contains_key("name"));
        assert!(properties.contains_key("age"));
        assert!(properties.contains_key("email"));

        let required = schema.required().expect("Should have required fields");
        assert!(required.contains(&"name"));
        assert!(required.contains(&"age"));
        assert!(!required.contains(&"email"));
    }

    #[derive(JsonSchema, Serialize)]
    struct ComplexInput {
        id: i64,
        tags: Vec<String>,
        metadata: HashMap<String, String>,
    }

    #[test]
    fn test_complex_schema_conversion() {
        let schema = ToolSchema::from_json_schema::<ComplexInput>();

        assert_eq!(schema.schema_type(), Some("object"));

        let properties = schema.properties().expect("Should have properties");
        assert!(properties.contains_key("id"));
        assert!(properties.contains_key("tags"));
        assert!(properties.contains_key("metadata"));

        // Verify array type for tags
        let tags_schema = &properties["tags"];
        assert_eq!(
            tags_schema.get("type").and_then(|v| v.as_str()),
            Some("array")
        );

        // Verify object type for metadata
        let metadata_schema = &properties["metadata"];
        assert_eq!(
            metadata_schema.get("type").and_then(|v| v.as_str()),
            Some("object")
        );
    }

    fn assert_send_sync<T: Send + Sync>() {}

    fn collect_refs(value: &Value, refs: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                if let Some(Value::String(reference)) = map.get("$ref") {
                    refs.push(reference.clone());
                }
                for entry in map.values() {
                    collect_refs(entry, refs);
                }
            }
            Value::Array(items) => {
                for entry in items {
                    collect_refs(entry, refs);
                }
            }
            _ => {}
        }
    }

    fn ref_target_exists(schema: &Value, reference: &str) -> bool {
        let Some(pointer) = reference.strip_prefix('#') else {
            return true;
        };
        if pointer.is_empty() {
            return true;
        }
        schema.pointer(pointer).is_some()
    }

    #[test]
    fn test_tool_schema_keeps_ref_definitions() {
        #[derive(JsonSchema)]
        struct Node {
            value: i32,
            next: Option<Box<Self>>,
        }

        let schema = ToolSchema::from_json_schema::<Node>();
        let value = &schema.0;
        let mut refs = Vec::new();
        collect_refs(value, &mut refs);
        assert!(!refs.is_empty(), "expected schema to contain $ref entries");
        for reference in refs {
            assert!(
                ref_target_exists(value, &reference),
                "missing schema definition for {reference}"
            );
        }

        let node = Node {
            value: 1,
            next: None,
        };
        let _ = node.value;
        let _ = node.next;
    }

    #[test]
    fn test_tool_schema_empty() {
        let schema = ToolSchema::default();
        assert_eq!(schema.schema_type(), Some("object"));
        assert!(schema.properties().is_none());
        assert!(schema.0.get("$schema").is_none());
    }

    #[test]
    fn tool_schema_compiles_and_reuses_validation() {
        assert_send_sync::<ToolSchemaValidator>();

        let schema = ToolSchema(json!({
            "type": "object",
            "properties": {
                "answer": {"type": "integer"}
            },
            "required": ["answer"],
            "additionalProperties": false
        }));
        let validator = schema.compile().expect("compile schema");
        let shared = validator.clone();

        for _ in 0..2 {
            validator
                .validate(&json!({"answer": 42}))
                .expect("valid result");
        }
        shared
            .validate(&json!({"answer": 7}))
            .expect("shared validator");

        let error = validator
            .validate(&json!({"answer": "wrong"}))
            .expect_err("invalid result");
        assert!(!error.message().is_empty());
        assert_eq!(
            error.to_string(),
            format!("tool result did not match its schema: {}", error.message())
        );
    }

    #[test]
    fn tool_schema_reports_compile_errors_and_matches_default_options() {
        let invalid = ToolSchema(json!({"type": 42}));
        let Err(error) = invalid.compile() else {
            panic!("invalid schema should not compile");
        };
        assert!(!error.message().is_empty());
        assert_eq!(
            error.to_string(),
            format!("tool schema compilation failed: {}", error.message())
        );

        let schema = ToolSchema(json!({
            "type": "array",
            "prefixItems": [{"type": "integer"}],
            "items": false
        }));
        let tmcp = schema.compile().expect("tmcp validator");
        let direct = jsonschema::Validator::options()
            .build(&schema.0)
            .expect("direct validator");
        for value in [json!([1]), json!(["wrong"]), json!([1, 2])] {
            assert_eq!(tmcp.validate(&value).is_ok(), direct.is_valid(&value));
        }

        assert_eq!(
            first_error_message(Vec::<String>::new()),
            "result did not match output schema"
        );
    }

    #[test]
    fn test_tool_schema_description_and_title() {
        let schema = ToolSchema(serde_json::json!({
            "type": "object",
            "title": "My Schema",
            "description": "A schema for testing"
        }));

        assert_eq!(schema.title(), Some("My Schema"));
        assert_eq!(schema.description(), Some("A schema for testing"));

        // Empty schema has no title or description
        let empty = ToolSchema::default();
        assert!(empty.title().is_none());
        assert!(empty.description().is_none());
    }

    #[test]
    fn undocumented_oneof_const_variants_collapse_to_enum() {
        #[derive(JsonSchema)]
        #[allow(dead_code, reason = "variants are read via JsonSchema derivation")]
        enum Plain {
            Alpha,
            Beta,
        }

        #[derive(JsonSchema)]
        #[allow(dead_code, reason = "fields are read via JsonSchema derivation")]
        struct Params {
            mode: Plain,
        }

        let schema = ToolSchema::from_json_schema::<Params>();
        let mode = &schema.properties().unwrap()["mode"];
        assert!(mode.get("oneOf").is_none(), "oneOf should collapse: {mode}");
        assert_eq!(mode["enum"], json!(["Alpha", "Beta"]));
        assert_eq!(mode["type"], json!("string"));
    }

    #[test]
    fn documented_oneof_variants_are_preserved() {
        #[derive(JsonSchema)]
        #[allow(dead_code, reason = "variants are read via JsonSchema derivation")]
        enum Documented {
            /// Run in fast mode.
            Fast,
            /// Run in thorough mode.
            Thorough,
        }

        #[derive(JsonSchema)]
        #[allow(dead_code, reason = "fields are read via JsonSchema derivation")]
        struct Params {
            mode: Documented,
        }

        let schema = ToolSchema::from_json_schema::<Params>();
        let mode = &schema.properties().unwrap()["mode"];
        assert!(
            mode.get("enum").is_none(),
            "enum must not replace documented oneOf: {mode}"
        );
        let variants = mode["oneOf"].as_array().expect("oneOf retained");
        assert_eq!(variants.len(), 2);
        assert_eq!(variants[0]["const"], json!("Fast"));
        assert_eq!(variants[0]["description"], json!("Run in fast mode."));
        assert_eq!(variants[1]["const"], json!("Thorough"));
        assert_eq!(variants[1]["description"], json!("Run in thorough mode."));
    }

    #[test]
    fn test_tool_schema_from_json_schema_no_dialect() {
        #[derive(JsonSchema)]
        struct Params {
            name: String,
        }

        let params = Params {
            name: String::new(),
        };
        let _ = params.name;

        let schema = ToolSchema::from_json_schema::<Params>();
        assert!(schema.0.get("$schema").is_none());
    }
}
