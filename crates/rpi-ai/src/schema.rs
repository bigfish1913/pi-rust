//! Mirrors `packages/ai/src/utils/validation.ts` — JSON-Schema validation of tool
//! arguments plus a hand-written `coerce_with_json_schema` layer that tolerates
//! LLM-sloppy JSON (stringified numbers, `"true"`, null on optional fields, …).
//!
//! The TS source uses TypeBox's `Compile`/`Check`/`Value.Convert`; the Rust port
//! replaces TypeBox with the `jsonschema` crate (`JSONSchema::compile` +
//! `is_valid` + `validate`) and a faithful port of the coercion table. The
//! public entry point is [`validate_tool_arguments`], which mirrors TS
//! `validateToolArguments`: `normalize_optional_nulls` → coerce → validate,
//! returning the coerced value or an `AiError::Schema`.

use crate::error::AiError;
use crate::types::{Tool, ToolCall};
use jsonschema::paths::PathChunk;
use jsonschema::JSONSchema;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

// ----------------------------------------------------------------------------
// Schema-view helpers — a typed view over the opaque `serde_json::Value` schema
// ----------------------------------------------------------------------------

/// A compiled, self-contained schema for a tool's structured output.
/// The definition is kept for tool catalogs. Validation never coerces values.
#[derive(Clone, Debug)]
pub struct ToolOutputSchema {
    definition: Value,
    validator: Arc<JSONSchema>,
}

impl ToolOutputSchema {
    pub fn compile(definition: Value) -> Result<Self, AiError> {
        if definition.to_string().len() > 64 * 1024 {
            return Err(AiError::Schema {
                message: "tool output schema exceeds 64 KiB".into(),
            });
        }
        check_output_references(
            &definition,
            &definition,
            &mut HashSet::new(),
            &mut HashMap::new(),
            0,
        )
        .map_err(|message| AiError::Schema {
            message: message.into(),
        })?;
        let validator = JSONSchema::options()
            .with_resolver(LocalOutputReferences)
            .compile(&definition)
            .map_err(|error| AiError::Schema {
                message: error.to_string(),
            })?;
        Ok(Self {
            definition,
            validator: Arc::new(validator),
        })
    }

    pub fn definition(&self) -> &Value {
        &self.definition
    }

    pub fn is_valid(&self, output: &Value) -> bool {
        self.validator.is_valid(output)
    }
}

// Follow references using the root document, matching the resolver for unscoped
// JSON Pointer references. Check schema positions only: a property named `$ref`
// or a literal JSON value containing such a key is still ordinary data.
fn check_output_references(
    root: &Value,
    schema: &Value,
    visiting: &mut HashSet<*const Value>,
    checked: &mut HashMap<*const Value, usize>,
    depth: usize,
) -> Result<usize, &'static str> {
    const TOO_DEEP: &str = "tool output schema contains recursive or deeply nested schemas";
    let node = std::ptr::from_ref(schema);
    if let Some(&height) = checked.get(&node) {
        return if depth + height < 128 {
            Ok(height)
        } else {
            Err(TOO_DEEP)
        };
    }
    if depth >= 128 || !visiting.insert(node) {
        return Err(TOO_DEEP);
    }
    let mut height = 0;
    if let Some(fields) = schema.as_object() {
        let mut check = |child| -> Result<(), &'static str> {
            height =
                height.max(1 + check_output_references(root, child, visiting, checked, depth + 1)?);
            Ok(())
        };
        if !std::ptr::eq(root, schema) && (fields.contains_key("$id") || fields.contains_key("id"))
        {
            return Err("tool output schemas use one document scope");
        }
        if let Some(reference) = fields.get("$ref") {
            let pointer = reference
                .as_str()
                .and_then(|r| r.strip_prefix('#'))
                .filter(|p| p.is_empty() || (p.starts_with('/') && !p.contains('%')))
                .ok_or("tool output references must be local JSON Pointers")?;
            let target = root
                .pointer(pointer)
                .ok_or("unresolved tool output schema reference")?;
            check(target)?;
        }
        for (key, value) in fields {
            match key.as_str() {
                "properties" | "patternProperties" | "dependencies" | "definitions" | "$defs" => {
                    if let Some(children) = value.as_object() {
                        for child in children.values() {
                            check(child)?;
                        }
                    }
                }
                "allOf" | "anyOf" | "oneOf" | "items" => {
                    if let Some(children) = value.as_array() {
                        for child in children {
                            check(child)?;
                        }
                    } else {
                        check(value)?;
                    }
                }
                "additionalItems"
                | "additionalProperties"
                | "contains"
                | "propertyNames"
                | "not"
                | "if"
                | "then"
                | "else" => check(value)?,
                _ => {}
            }
        }
    }
    visiting.remove(&node);
    checked.insert(node, height);
    Ok(height)
}

struct LocalOutputReferences;

impl jsonschema::SchemaResolver for LocalOutputReferences {
    fn resolve(
        &self,
        _root: &Value,
        _url: &url::Url,
        _reference: &str,
    ) -> Result<Arc<Value>, jsonschema::SchemaResolverError> {
        Err(std::io::Error::other("tool output schemas cannot load external references").into())
    }
}

#[cfg(test)]
mod output_schema_tests {
    use super::*;

    #[test]
    fn output_schema_checks_local_refs_and_does_not_coerce_or_interpret_literal_data() {
        let schema = ToolOutputSchema::compile(json!({
            "type":"object", "required":["id","$ref"],
            "properties":{"id":{"$ref":"#/definitions/id"},"$ref":{"const":{"$ref":"literal"}}},
            "definitions":{"id":{"type":"integer"}}
        }))
        .unwrap();
        assert!(schema.is_valid(&json!({"id":7,"$ref":{"$ref":"literal"}})));
        assert!(!schema.is_valid(&json!({"id":"7","$ref":{"$ref":"literal"}})));
        assert!(ToolOutputSchema::compile(json!({"type":"null"}))
            .unwrap()
            .is_valid(&Value::Null));
    }

    #[test]
    fn output_schema_checks_depth_even_for_previously_visited_definitions() {
        let mut definitions = Map::new();
        definitions.insert("000".into(), json!({"type":"integer"}));
        for i in 1..=130 {
            definitions.insert(
                format!("{i:03}"),
                json!({"$ref":format!("#/definitions/{:03}", i - 1)}),
            );
        }
        let schema =
            json!({"definitions":definitions,"properties":{"id":{"$ref":"#/definitions/130"}}});
        assert!(ToolOutputSchema::compile(schema).is_err());
    }

    #[test]
    fn output_schema_rejects_malformed_remote_unresolved_and_cyclic_references() {
        for definition in [
            Value::Null,
            json!({"type":"integer-ish"}),
            json!({"allOf":[{"$ref":"https://example.invalid/output.json"}]}),
            json!({"$ref":"#/definitions/missing"}),
            json!({"$ref":"#"}),
            json!({"$ref":"#/definitions/a","definitions":{"a":{"allOf":[{"$ref":"#/definitions/b"}]},"b":{"$ref":"#/definitions/a"}}}),
        ] {
            assert!(
                ToolOutputSchema::compile(definition.clone()).is_err(),
                "{definition}"
            );
        }
    }
}

fn schema_types(schema: &Value) -> Vec<String> {
    let Some(obj) = schema.as_object() else {
        return Vec::new();
    };
    match obj.get("type") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|t| t.as_str().map(String::from))
            .collect(),
        _ => Vec::new(),
    }
}

fn matches_json_type(value: &Value, ty: &str) -> bool {
    match ty {
        "number" => value.is_number(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "null" => value.is_null(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => false,
    }
}

// ----------------------------------------------------------------------------
// Validator cache — one compiled `JSONSchema` per schema, keyed by the
// serialized schema content. Mirrors the TS `WeakMap<object, Compile>` cache.
// ----------------------------------------------------------------------------

const VALIDATOR_SHARDS: usize = 64;

struct ValidatorCacheShard {
    map: std::sync::RwLock<HashMap<u64, Vec<(Value, Arc<JSONSchema>)>>>,
}

impl Default for ValidatorCacheShard {
    fn default() -> Self {
        Self {
            map: std::sync::RwLock::new(HashMap::new()),
        }
    }
}

static VALIDATOR_CACHE: std::sync::LazyLock<[ValidatorCacheShard; VALIDATOR_SHARDS]> =
    std::sync::LazyLock::new(|| std::array::from_fn(|_| ValidatorCacheShard::default()));

/// Allocation-free streaming hash of a JSON value (serde_json::Value has no Hash
/// because objects are insertion-ordered maps; hashing sorted keys keeps the
/// digest independent of key order so any two equal schemas share a bucket).
fn hash_schema_value(value: &Value) -> u64 {
    use std::hash::Hasher;
    fn feed(value: &Value, state: &mut std::collections::hash_map::DefaultHasher) {
        match value {
            Value::Null => state.write_u8(0),
            Value::Bool(b) => {
                state.write_u8(1);
                state.write_u8(u8::from(*b));
            }
            Value::Number(n) => {
                state.write_u8(2);
                state.write_u64(n.as_u64().unwrap_or(0));
                if let Some(f) = n.as_f64() {
                    state.write_u64(f.to_bits());
                }
            }
            Value::String(s) => {
                state.write_u8(3);
                state.write(s.as_bytes());
                state.write_u8(0xff);
            }
            Value::Array(items) => {
                state.write_u8(4);
                state.write_usize(items.len());
                for item in items {
                    feed(item, state);
                }
            }
            Value::Object(map) => {
                state.write_u8(5);
                state.write_usize(map.len());
                let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
                keys.sort_unstable();
                for key in keys {
                    state.write(key.as_bytes());
                    state.write_u8(0);
                    feed(&map[key], state);
                }
            }
        }
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    feed(value, &mut hasher);
    hasher.finish()
}

/// Compile-or-fetch a validator for a schema; `None` if compilation fails
/// (mirrors TS `getSubSchemaValidator` returning `undefined` on throw).
fn get_sub_schema_validator(schema: &Value) -> Option<Arc<JSONSchema>> {
    let hash = hash_schema_value(schema);
    let shard = &VALIDATOR_CACHE[(hash as usize) & (VALIDATOR_SHARDS - 1)];
    {
        let map = shard.map.read().unwrap_or_else(|e| e.into_inner());
        if let Some(bucket) = map.get(&hash) {
            for (key, validator) in bucket {
                if key == schema {
                    return Some(Arc::clone(validator));
                }
            }
        }
    }
    // Compile outside the write lock: compilation is CPU-heavy and concurrent
    // callers can duplicate work harmlessly, while readers never block on it.
    let compiled = JSONSchema::compile(schema).ok()?;
    let arc = Arc::new(compiled);
    let mut map = shard.map.write().unwrap_or_else(|e| e.into_inner());
    let bucket = map.entry(hash).or_default();
    for (key, validator) in bucket.iter() {
        if key == schema {
            return Some(Arc::clone(validator));
        }
    }
    bucket.push((schema.clone(), Arc::clone(&arc)));
    Some(arc)
}

// ----------------------------------------------------------------------------
// coercePrimitiveByType — faithful port of the TS table
// ----------------------------------------------------------------------------

/// Coerce a primitive value to match a JSON-Schema primitive type. Mirrors TS
/// `coercePrimitiveByType`. Returns the coerced value (possibly == input when
/// no coercion applies).
fn coerce_primitive_by_type(value: &Value, ty: &str) -> Value {
    match ty {
        "number" => match value {
            Value::Null => Value::from(0),
            Value::String(s) if !s.trim().is_empty() => {
                if let Ok(parsed) = s.trim().parse::<f64>() {
                    if parsed.is_finite() {
                        // Integer-valued numbers become i64 so they compare equal
                        // to integral JSON (and validate under `type:number`).
                        if parsed.fract() == 0.0 {
                            return Value::from(parsed as i64);
                        }
                        return serde_json::Number::from_f64(parsed)
                            .map(Value::Number)
                            .unwrap_or_else(|| value.clone());
                    }
                }
                value.clone()
            }
            Value::Bool(b) => Value::from(if *b { 1 } else { 0 }),
            _ => value.clone(),
        },
        "integer" => match value {
            Value::Null => Value::from(0),
            Value::String(s) if !s.trim().is_empty() => {
                if let Ok(parsed) = s.trim().parse::<f64>() {
                    if parsed.fract() == 0.0 && parsed.is_finite() {
                        return Value::from(parsed as i64);
                    }
                }
                value.clone()
            }
            Value::Bool(b) => Value::from(if *b { 1 } else { 0 }),
            _ => value.clone(),
        },
        "boolean" => match value {
            Value::Null => Value::Bool(false),
            Value::String(s) => match s.as_str() {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => value.clone(),
            },
            Value::Number(n) => {
                if n.as_f64() == Some(1.0) {
                    Value::Bool(true)
                } else if n.as_f64() == Some(0.0) {
                    Value::Bool(false)
                } else {
                    value.clone()
                }
            }
            _ => value.clone(),
        },
        "string" => match value {
            Value::Null => Value::String(String::new()),
            Value::Number(n) => Value::String(n.to_string()),
            Value::Bool(b) => Value::String(b.to_string()),
            _ => value.clone(),
        },
        "null" => match value {
            Value::String(s) if s.is_empty() => Value::Null,
            Value::Number(n) if n.as_f64() == Some(0.0) => Value::Null,
            Value::Bool(false) => Value::Null,
            _ => value.clone(),
        },
        _ => value.clone(),
    }
}

// ----------------------------------------------------------------------------
// applySchemaObjectCoercion / applySchemaArrayCoercion
// ----------------------------------------------------------------------------

fn apply_schema_object_coercion(value: &mut Map<String, Value>, schema: &Value) {
    let Some(sobj) = schema.as_object() else {
        return;
    };
    let properties = sobj.get("properties").and_then(|p| p.as_object());

    if let Some(props) = properties {
        for (key, prop_schema) in props {
            if let Some(child) = value.get_mut(key) {
                coerce_with_json_schema_in_place(child, prop_schema);
            }
        }
    }

    if let Some(addl_obj) = sobj.get("additionalProperties").and_then(Value::as_object) {
        let addl_value = Value::Object(addl_obj.clone());
        for (key, child) in value.iter_mut() {
            if properties.is_some_and(|props| props.contains_key(key)) {
                continue;
            }
            coerce_with_json_schema_in_place(child, &addl_value);
        }
    }
}

fn apply_schema_array_coercion(value: &mut Vec<Value>, schema: &Value) {
    let Some(sobj) = schema.as_object() else {
        return;
    };
    match sobj.get("items") {
        Some(Value::Array(items)) => {
            for (i, item_schema) in items.iter().enumerate() {
                if i >= value.len() {
                    continue;
                }
                coerce_with_json_schema_in_place(&mut value[i], item_schema);
            }
        }
        Some(items) if items.is_object() => {
            for entry in value.iter_mut() {
                coerce_with_json_schema_in_place(entry, items);
            }
        }
        _ => {}
    }
}

// ----------------------------------------------------------------------------
// coerceWithUnionSchema
// ----------------------------------------------------------------------------

// ----------------------------------------------------------------------------
// coerceWithJsonSchema — the recursive entry point
// ----------------------------------------------------------------------------

/// Recursively coerce a value to conform to a JSON-Schema. Mirrors TS
/// `coerceWithJsonSchema`. Handles `allOf`/`anyOf`/`oneOf`, primitive-type
/// coercion, object-property recursion, and array-item recursion.
pub fn coerce_with_json_schema(mut value: Value, schema: &Value) -> Value {
    coerce_with_json_schema_in_place(&mut value, schema);
    value
}

/// In-place twin of [`coerce_with_json_schema`]: avoids cloning every object
/// property / array item (and the root value) when coercion is a no-op.
fn coerce_with_json_schema_in_place(value: &mut Value, schema: &Value) {
    if let Some(Value::Array(all_of)) = schema.as_object().and_then(|o| o.get("allOf")) {
        for nested in all_of {
            coerce_with_json_schema_in_place(value, nested);
        }
    }

    if let Some(Value::Array(any_of)) = schema.as_object().and_then(|o| o.get("anyOf")) {
        coerce_with_union_schema_in_place(value, any_of);
    }

    if let Some(Value::Array(one_of)) = schema.as_object().and_then(|o| o.get("oneOf")) {
        coerce_with_union_schema_in_place(value, one_of);
    }

    let types = schema_types(schema);
    let matches_union_member = types.len() > 1 && types.iter().any(|t| matches_json_type(value, t));
    if !types.is_empty() && !matches_union_member {
        for ty in &types {
            let candidate = coerce_primitive_by_type(value, ty);
            if candidate != *value {
                *value = candidate;
                break;
            }
        }
    }

    if types.iter().any(|t| t == "object") {
        if let Value::Object(map) = value {
            apply_schema_object_coercion(map, schema);
        }
    }

    if types.iter().any(|t| t == "array") {
        if let Value::Array(arr) = value {
            apply_schema_array_coercion(arr, schema);
        }
    }
}

fn coerce_with_union_schema_in_place(value: &mut Value, schemas: &[Value]) {
    for schema in schemas {
        if let Some(v) = get_sub_schema_validator(schema) {
            if v.is_valid(value) {
                return;
            }
        }
    }
    for schema in schemas {
        let mut candidate = value.clone();
        coerce_with_json_schema_in_place(&mut candidate, schema);
        if let Some(v) = get_sub_schema_validator(schema) {
            if v.is_valid(&candidate) {
                *value = candidate;
                return;
            }
        }
    }
}

// ----------------------------------------------------------------------------
// normalizeOptionalNulls
// ----------------------------------------------------------------------------

/// Drop `null` values on non-required properties whose subschema rejects null.
/// Mirrors TS `normalizeOptionalNulls`. Recurses into arrays + object props.
fn normalize_optional_nulls(value: &mut Value, schema: &Value) {
    match value {
        Value::Array(arr) => {
            let items = schema.as_object().and_then(|o| o.get("items"));
            match items {
                Some(Value::Array(items)) => {
                    for (i, item_schema) in items.iter().enumerate() {
                        if i < arr.len() {
                            normalize_optional_nulls(&mut arr[i], item_schema);
                        }
                    }
                }
                Some(items) if items.is_object() => {
                    for entry in arr.iter_mut() {
                        normalize_optional_nulls(entry, items);
                    }
                }
                _ => {}
            }
            return;
        }
        Value::Object(map) => {
            let Some(sobj) = schema.as_object() else {
                return;
            };
            let Some(properties) = sobj.get("properties").and_then(|p| p.as_object()) else {
                return;
            };
            let required: HashSet<&str> = sobj
                .get("required")
                .and_then(|r| r.as_array())
                .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();

            let mut to_remove: Vec<String> = Vec::new();
            for (key, prop_schema) in properties {
                let Some(child) = map.get_mut(key) else {
                    continue;
                };
                if child.is_null()
                    && !required.contains(key.as_str())
                    && !matches!(prop_schema.get("$ref"), Some(Value::String(_)))
                    && !sub_schema_accepts_null(prop_schema)
                {
                    to_remove.push(key.clone());
                } else {
                    normalize_optional_nulls(child, prop_schema);
                }
            }
            for key in to_remove {
                map.remove(&key);
            }
        }
        _ => {}
    }
}

/// True if `null` validates against the sub-schema (mirrors the inverted
/// `getSubSchemaValidator(schema)?.Check(null) === false` test).
fn sub_schema_accepts_null(schema: &Value) -> bool {
    if let Some(v) = get_sub_schema_validator(schema) {
        return v.is_valid(&Value::Null);
    }
    // No validator (malformed schema) — be permissive, matching the TS
    // short-circuit (`?.Check(null) === false` is falsy when validator is undefined).
    true
}

// ----------------------------------------------------------------------------
// validateToolArguments — public entry point
// ----------------------------------------------------------------------------

/// Validate (and coerce) tool-call arguments against the tool's parameter
/// schema. Mirrors TS `validateToolArguments`:
///
/// 1. `normalize_optional_nulls` — drop null on non-required props that reject null.
/// 2. `coerce_with_json_schema` — LLM-sloppy-JSON tolerance.
/// 3. `JSONSchema::is_valid` — authoritative check.
///
/// Returns the coerced arguments on success, or `AiError::Schema` with a
/// formatted message (path + message per error + the received JSON) on failure.
pub fn validate_tool_arguments(tool: &Tool, tool_call: &ToolCall) -> Result<Value, AiError> {
    validate_tool_arguments_with_original(
        tool,
        tool_call.arguments.clone(),
        &tool_call.arguments,
        &tool_call.name,
    )
}

/// Ownership-taking variant of [`validate_tool_arguments`]: the caller's
/// already-owned argument buffer is normalized and coerced in place without an
/// extra full-tree clone. `original` is the pre-coercion argument value used
/// only for error diagnostics.
pub fn validate_tool_arguments_with_original(
    tool: &Tool,
    mut args: Value,
    original: &Value,
    tool_name: &str,
) -> Result<Value, AiError> {
    // Step 1: normalize optional nulls.
    normalize_optional_nulls(&mut args, tool.parameters.as_value());

    // Step 2: coerce in place. Only materialize a candidate replacement when a
    // primitive/child actually changes; compare references otherwise.
    coerce_with_json_schema_in_place(&mut args, tool.parameters.as_value());

    // Step 3: authoritative validate.
    let validator = match get_sub_schema_validator(tool.parameters.as_value()) {
        Some(v) => v,
        None => match JSONSchema::compile(&Value::Bool(true)) {
            Ok(v) => Arc::new(v),
            // Truly unreachable: `true` is a valid boolean schema.
            Err(e) => {
                return Err(AiError::Schema {
                    message: format!("could not compile tool schema for {:?}: {e}", tool.name),
                });
            }
        },
    };

    if validator.is_valid(&args) {
        return Ok(args);
    }

    let errors: Vec<String> = collect_validation_errors(&validator, &args);
    let errors_block = if errors.is_empty() {
        "Unknown validation error".to_string()
    } else {
        errors
            .iter()
            .map(|e| format!("  - {e}"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    Err(AiError::Schema {
        message: format!(
            "Validation failed for tool {:?}:\n{errors_block}\n\nReceived arguments:\n{}",
            tool_name,
            serde_json::to_string_pretty(original)
                .unwrap_or_else(|_| original.to_string())
        ),
    })
}

/// Find a tool by name in a slice and validate its call. Mirrors TS
/// `validateToolCall`. Returns `Err(AiError::Schema)` if the tool isn't found.
pub fn validate_tool_call(tools: &[Tool], tool_call: &ToolCall) -> Result<Value, AiError> {
    let tool = tools
        .iter()
        .find(|t| t.name == tool_call.name)
        .ok_or_else(|| AiError::Schema {
            message: format!("Tool {:?} not found", tool_call.name),
        })?;
    validate_tool_arguments(tool, tool_call)
}

/// Collect human-readable validation errors with JSON-pointer paths, mirroring
/// the TS `validator.Errors(...).map(formatValidationPath)` output. Uses
/// `JSONSchema::validate`, whose `Err` variant is an iterator over all errors.
fn collect_validation_errors(validator: &JSONSchema, value: &Value) -> Vec<String> {
    let Err(errors) = validator.validate(value) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for error in errors {
        // Build a dotted path from the JSONPointer chunks (Property/Index),
        // matching the TS `formatValidationPath` output; root → "root".
        let dotted: String = error
            .instance_path
            .iter()
            .map(|chunk| match chunk {
                PathChunk::Property(p) => p.as_ref().to_string(),
                PathChunk::Index(i) => i.to_string(),
                PathChunk::Keyword(k) => k.to_string(),
            })
            .collect::<Vec<_>>()
            .join(".");
        let label = if dotted.is_empty() {
            "root".to_string()
        } else {
            dotted
        };
        out.push(format!("{label}: {error}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Tool, ToolCall, ToolCallType};
    use serde_json::json;

    fn tool(name: &str, schema: Value) -> Tool {
        Tool {
            name: name.to_string(),
            description: String::new(),
            parameters: crate::types::Schema::new(schema),
            constrained_sampling: None,
        }
    }

    fn call(args: Value) -> ToolCall {
        ToolCall {
            kind: ToolCallType,
            id: "id".to_string(),
            name: "t".to_string(),
            arguments: args,
            thought_signature: None,
            namespace: None,
            recorded: None,
        }
    }

    #[test]
    fn coerce_string_number_to_number() {
        let t = tool(
            "t",
            json!({"type":"object","properties":{"n":{"type":"number"}},"required":["n"]}),
        );
        let tc = call(json!({"n":"42"}));
        let v = validate_tool_arguments(&t, &tc).unwrap();
        assert_eq!(v["n"], json!(42));
    }

    #[test]
    fn coerce_string_integer_to_integer() {
        let t = tool(
            "t",
            json!({"type":"object","properties":{"n":{"type":"integer"}},"required":["n"]}),
        );
        let tc = call(json!({"n":"7"}));
        let v = validate_tool_arguments(&t, &tc).unwrap();
        assert_eq!(v["n"], json!(7));
    }

    #[test]
    fn coerce_string_bool_to_boolean() {
        let t = tool(
            "t",
            json!({"type":"object","properties":{"b":{"type":"boolean"}},"required":["b"]}),
        );
        let tc = call(json!({"b":"true"}));
        let v = validate_tool_arguments(&t, &tc).unwrap();
        assert_eq!(v["b"], json!(true));
    }

    #[test]
    fn coerce_number_to_string() {
        let t = tool(
            "t",
            json!({"type":"object","properties":{"s":{"type":"string"}},"required":["s"]}),
        );
        let tc = call(json!({"s":42}));
        let v = validate_tool_arguments(&t, &tc).unwrap();
        assert_eq!(v["s"], json!("42"));
    }

    #[test]
    fn normalize_optional_null_dropped() {
        let t = tool(
            "t",
            json!({"type":"object","properties":{"opt":{"type":"string"}},"required":[]}),
        );
        let tc = call(json!({"opt":null}));
        let v = validate_tool_arguments(&t, &tc).unwrap();
        assert!(v.get("opt").is_none());
    }

    #[test]
    fn union_keeps_valid_member() {
        let t = tool(
            "t",
            json!({"type":"object","properties":{"x":{"oneOf":[{"type":"string"},{"type":"number"}]}},"required":["x"]}),
        );
        let tc = call(json!({"x":5}));
        let v = validate_tool_arguments(&t, &tc).unwrap();
        assert_eq!(v["x"], json!(5));
    }

    #[test]
    fn union_coerces_to_member() {
        let t = tool(
            "t",
            json!({"type":"object","properties":{"x":{"oneOf":[{"type":"boolean"},{"type":"string"}]}},"required":["x"]}),
        );
        let tc = call(json!({"x":1}));
        let v = validate_tool_arguments(&t, &tc).unwrap();
        assert_eq!(v["x"], json!(true));
    }

    #[test]
    fn rejects_uncoercible() {
        let t = tool(
            "t",
            json!({"type":"object","properties":{"n":{"type":"number"}},"required":["n"]}),
        );
        let tc = call(json!({"n":"not-a-number"}));
        assert!(validate_tool_arguments(&t, &tc).is_err());
    }

    #[test]
    fn validate_tool_call_finds_named_tool() {
        let tools = vec![
            tool("other", json!({"type":"object"})),
            tool(
                "t",
                json!({"type":"object","properties":{"n":{"type":"number"}},"required":["n"]}),
            ),
        ];
        let tc = ToolCall {
            kind: ToolCallType,
            id: "id".into(),
            name: "t".into(),
            arguments: json!({"n":"9"}),
            thought_signature: None,
            namespace: None,
            recorded: None,
        };
        let v = validate_tool_call(&tools, &tc).unwrap();
        assert_eq!(v["n"], json!(9));
    }

    #[test]
    fn validate_tool_call_missing_tool_errors() {
        let tools = vec![tool("other", json!({"type":"object"}))];
        let tc = ToolCall {
            kind: ToolCallType,
            id: "id".into(),
            name: "absent".into(),
            arguments: json!({}),
            thought_signature: None,
            namespace: None,
            recorded: None,
        };
        let err = validate_tool_call(&tools, &tc).unwrap_err();
        assert!(matches!(err, AiError::Schema { .. }));
    }
}

// ----------------------------------------------------------------------------
// Wire schema — what providers send to the model
// ----------------------------------------------------------------------------

/// Top-level keywords Anthropic rejects in a tool's input schema (and other gateways treat as
/// errors). Tool arguments are still validated against the full schema by
/// [`validate_tool_arguments`], so dropping them from the copy sent to the model loses no checks.
const TOP_LEVEL_COMBINATORS: [&str; 7] = ["allOf", "anyOf", "oneOf", "not", "if", "then", "else"];

/// Whether a schema has any of the top-level keywords [`wire_parameters`] removes.
pub fn has_top_level_combinators(schema: &Value) -> bool {
    schema.as_object().is_some_and(|map| {
        TOP_LEVEL_COMBINATORS
            .iter()
            .any(|key| map.contains_key(*key))
    })
}

/// Build a provider-facing copy. Collect positive object branches and both
/// conditional outcomes, leaving property schemas and the validator intact.
/// A negative schema describes forbidden fields, so do not advertise them.
pub fn wire_parameters(schema: &Value) -> Value {
    let mut wire = schema.clone();
    if !has_top_level_combinators(schema) {
        return wire;
    }
    let Some(map) = wire.as_object_mut() else {
        return wire;
    };
    // Follow only local JSON Pointers. Visit each node once, including when
    // recursive definitions or several refs point back to the same branch.
    let mut pending = vec![(schema, false)];
    let mut visited = HashSet::new();
    let mut alternatives = std::collections::BTreeMap::<&str, Vec<&Value>>::new();
    while let Some((node, predicate)) = pending.pop() {
        if !visited.insert((std::ptr::from_ref(node), predicate)) {
            continue;
        }
        if let Some(props) = node.get("properties").and_then(Value::as_object) {
            for (name, prop) in props {
                let seen = alternatives.entry(name).or_default();
                // A predicate-only field may take other values in the else branch.
                if !predicate && !seen.contains(&prop) {
                    seen.push(prop);
                }
            }
        }
        if let Some(target) = node
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|reference| reference.strip_prefix('#'))
            .and_then(|pointer| schema.pointer(pointer))
        {
            pending.push((target, predicate));
        }
        for key in ["else", "then", "if"] {
            if let Some(branch) = node.get(key) {
                pending.push((branch, predicate || key == "if"));
            }
        }
        for key in ["oneOf", "anyOf", "allOf"] {
            if let Some(branches) = node.get(key).and_then(Value::as_array) {
                pending.extend(branches.iter().rev().map(|branch| (branch, predicate)));
            }
        }
    }
    for key in TOP_LEVEL_COMBINATORS {
        map.remove(key);
    }
    if !alternatives.is_empty() {
        let properties = map
            .entry("properties")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(properties) = properties.as_object_mut() {
            for (name, definitions) in alternatives {
                // Existing root fields retain their declared constraints.
                properties
                    .entry(name)
                    .or_insert_with(|| match definitions.as_slice() {
                        [] => json!({}),
                        [only] => (*only).clone(),
                        _ => json!({"anyOf": definitions}),
                    });
            }
        }
    }
    map.entry("type")
        .or_insert_with(|| Value::String("object".into()));
    wire
}

#[cfg(test)]
mod wire_tests {
    use super::wire_parameters;
    use serde_json::json;

    #[test]
    fn conditional_outcomes_and_recursive_local_refs_keep_their_parameters() {
        let schema = json!({
            "type":"object",
            "$defs":{"a/b":{"allOf":[{"$ref":"#/$defs/a~1b"},{"properties":{"payload":{"type":"string"}}}]}},
            "if":{"properties":{"kind":{"const":"upload"}}},
            "then":{"oneOf":[{"$ref":"#/$defs/a~1b"},{"properties":{"url":{"type":"string"}}}]},
            "else":{"properties":{"path":{"type":"string"}}},
            "not":{"properties":{"forbidden":{"type":"string"}}}
        });
        let wire = wire_parameters(&schema);
        assert_eq!(
            wire["properties"],
            json!({
                "kind":{}, "payload":{"type":"string"},
                "url":{"type":"string"}, "path":{"type":"string"}
            })
        );
        assert_eq!(wire["$defs"], schema["$defs"]);
        assert!(schema.get("then").is_some());
    }

    #[test]
    fn plain_schemas_remain_unchanged() {
        let plain = json!({"$ref":"#/$defs/input","$defs":{"input":{"type":"object"}}});
        assert_eq!(wire_parameters(&plain), plain);
    }

    #[test]
    fn top_level_combinators_are_dropped_and_nested_ones_kept() {
        let schema = json!({
            "type": "object",
            "properties": {
                "action": {"type": "string"},
                "value": {"anyOf": [{"type": "string"}, {"type": "number"}]}
            },
            "required": ["action"],
            "allOf": [{"if": {"properties": {"action": {"const": "add"}}}, "then": {"required": ["value"]}}],
            "anyOf": [{"required": ["action"]}],
            "oneOf": [{}], "not": {}, "if": {}, "then": {}, "else": {}
        });
        assert_eq!(
            wire_parameters(&schema),
            json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string"},
                    "value": {"anyOf": [{"type": "string"}, {"type": "number"}]}
                },
                "required": ["action"]
            })
        );
        assert_eq!(wire_parameters(&json!(true)), json!(true));
    }

    #[test]
    fn parameters_that_live_only_in_a_combinator_stay_visible() {
        let schema = json!({"oneOf":[
            {"type":"object","properties":{"name":{"type":"string"}},"required":["name"]},
            {"type":"object","properties":{"id":{"type":"integer"}},"required":["id"]}
        ]});
        assert_eq!(
            wire_parameters(&schema),
            json!({"type":"object","properties":{"name":{"type":"string"},"id":{"type":"integer"}}})
        );
        // A top-level property wins over a branch property with the same name.
        let schema = json!({"type":"object","properties":{"a":{"type":"string"}},
            "anyOf":[{"properties":{"a":{"type":"number"},"b":{"type":"boolean"}}}]});
        assert_eq!(
            wire_parameters(&schema),
            json!({"type":"object","properties":{"a":{"type":"string"},"b":{"type":"boolean"}}})
        );
        // A schema that was only combinators without properties is still an object.
        assert_eq!(
            wire_parameters(&json!({"not":{}})),
            json!({"type":"object"})
        );
        assert_eq!(
            wire_parameters(&json!({"description":"Input","not":{}})),
            json!({"description":"Input","type":"object"})
        );
        // A discriminated union keeps every alternative of the shared property.
        let union = json!({"oneOf":[
            {"properties":{"action":{"const":"add"},"text":{"type":"string"}}},
            {"properties":{"action":{"const":"remove"},"id":{"type":"integer"}}}
        ]});
        assert_eq!(
            wire_parameters(&union),
            json!({"type":"object","properties":{
                "action":{"anyOf":[{"const":"add"},{"const":"remove"}]},
                "text":{"type":"string"},
                "id":{"type":"integer"}
            }})
        );
    }
}
