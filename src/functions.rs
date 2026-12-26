// Built-in Function Framework for OQL
// Provides string manipulation, math, and date/time functions

use crate::document::{timestamp_now, to_stored_precision, Value};
use crate::error::{OQLError, OQLResult};
use crate::parser::FunctionDefinition;
use chrono::{DateTime, Datelike, Duration, NaiveDateTime, TimeZone, Timelike, Utc};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

/// Function signature for built-in functions
pub type BuiltinFunction = fn(&[Value]) -> OQLResult<Value>;

/// User-defined function with its definition and parameter types
#[derive(Debug, Clone)]
pub struct UserDefinedFunction {
    pub definition: FunctionDefinition,
    pub parameter_types: Vec<String>,
    pub return_type: Option<String>,
    /// Whether this is a standard library function exactly as shipped.
    /// The engine may then compute what its definition says without
    /// evaluating the definition. A function a user defines under the same
    /// name with a different body is not one.
    pub library: bool,
}

/// Registry of all functions (built-in and user-defined)
pub struct FunctionRegistry {
    builtin_functions: Arc<HashMap<String, BuiltinFunction>>,
    /// Functions written in OQL: the standard library and whatever has
    /// been defined since. Shared, so that everything running against one
    /// database connection sees a function as soon as it is defined.
    user_functions: Arc<RwLock<HashMap<String, Arc<UserDefinedFunction>>>>,
    /// Functions the database holds but this version cannot read, each with
    /// the reason. A call to one says so instead of calling it unknown.
    unreadable: Arc<RwLock<HashMap<String, String>>>,
}

/// The collection a database keeps its OQL functions in, one document a
/// function, so that a definition is as durable as any other write and a
/// transaction that is rolled back takes its definitions with it.
pub const STORED_FUNCTIONS: &str = "$functions";
const STORED_DEFINITION: &str = "definition";

/// A function as the document the database keeps.
pub fn stored_function(definition: &FunctionDefinition) -> OQLResult<crate::document::Document> {
    let written = serde_json::to_string(definition).map_err(|error| {
        OQLError::generic(&format!(
            "function '{}' cannot be written down: {error}",
            definition.name
        ))
    })?;
    let mut fields = crate::document::Fields::default();
    fields.insert("name".to_string(), Value::String(definition.name.clone().into()));
    fields.insert(STORED_DEFINITION.to_string(), Value::String(written.into()));
    Ok(crate::document::Document::with_id(
        definition.name.clone(),
        STORED_FUNCTIONS.to_string(),
        fields,
    ))
}

/// The function a stored document holds, or why it cannot be read.
pub fn function_of_stored(
    document: &crate::document::Document,
) -> Result<FunctionDefinition, String> {
    let Some(Value::String(written)) = document.fields.get(STORED_DEFINITION) else {
        return Err("its stored form has no definition".to_string());
    };
    serde_json::from_str(written)
        .map_err(|error| format!("it was written by a version of Owl this one cannot read ({error})"))
}

/// The standard library, parsed once.
fn standard_library() -> &'static [FunctionDefinition] {
    static LIBRARY: std::sync::OnceLock<Vec<FunctionDefinition>> = std::sync::OnceLock::new();
    LIBRARY.get_or_init(|| {
        let file = crate::parser::parse_oql_file(include_str!("std.oql"))
            .expect("the standard library is valid OQL");
        file.statements
            .into_iter()
            .map(|statement| match statement {
                crate::parser::OQLFileStatement::FunctionDef(definition) => definition,
                _ => panic!("the standard library holds only function definitions"),
            })
            .collect()
    })
}

impl FunctionRegistry {
    /// Create a new function registry with all built-in functions
    pub fn new() -> Self {
        // Registering the standard library costs more than a small query,
        // and an executor is made for every request, so it is done once
        // and the tables it leaves are copied.
        static SHIPPED: std::sync::OnceLock<FunctionRegistry> = std::sync::OnceLock::new();
        let shipped = SHIPPED.get_or_init(Self::build);
        let functions = shipped
            .user_functions
            .read()
            .map(|functions| functions.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
        Self {
            builtin_functions: shipped.builtin_functions.clone(),
            user_functions: Arc::new(RwLock::new(functions)),
            unreadable: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    fn build() -> Self {
        let mut registry = Self {
            builtin_functions: Arc::new(HashMap::new()),
            user_functions: Arc::new(RwLock::new(HashMap::new())),
            unreadable: Arc::new(RwLock::new(HashMap::new())),
        };

        // Register all built-in functions
        registry.register_string_functions();
        registry.register_math_functions();
        registry.register_datetime_functions();
        registry.register_utility_functions();
        for (name, function) in crate::vector::FUNCTIONS {
            registry.register(name, function);
        }
        for (name, function) in crate::geo::FUNCTIONS {
            registry.register(name, function);
        }
        // The standard library is OQL, registered as any function a user
        // defines is, so a user may replace any of it.
        for definition in standard_library() {
            registry
                .register_user_function(definition.clone())
                .expect("the standard library defines valid functions");
        }

        registry
    }

    /// Get a built-in function by name
    pub fn get_function(&self, name: &str) -> Option<&BuiltinFunction> {
        self.builtin_functions.get(name)
    }

    /// Get a user-defined function by name
    pub fn get_user_function(&self, name: &str) -> Option<Arc<UserDefinedFunction>> {
        self.user_functions
            .read()
            .ok()
            .and_then(|functions| functions.get(name).cloned())
    }

    /// See and define the same OQL functions as `other` from now on.
    pub fn share_user_functions(&mut self, other: &FunctionRegistry) {
        self.user_functions = other.user_functions.clone();
        self.unreadable = other.unreadable.clone();
    }

    /// Note that the database holds a function this version cannot read.
    pub fn note_unreadable(&mut self, name: &str, reason: String) {
        if let Ok(mut unreadable) = self.unreadable.write() {
            unreadable.insert(name.to_string(), reason);
        }
    }

    /// Why a stored function of this name could not be read, if one could
    /// not.
    pub fn why_unreadable(&self, name: &str) -> Option<String> {
        self.unreadable
            .read()
            .ok()
            .and_then(|unreadable| unreadable.get(name).cloned())
    }

    /// Put a function back to what it was before a definition that did not
    /// last: the one the database holds, or else the standard library's,
    /// or else nothing.
    pub fn restore_user_function(&mut self, name: &str, stored: Option<FunctionDefinition>) {
        let earlier = stored.or_else(|| {
            standard_library()
                .iter()
                .find(|shipped| shipped.name == name)
                .cloned()
        });
        match earlier {
            Some(definition) => {
                if self.register_user_function(definition).is_err() {
                    self.unregister_user_function(name);
                }
            }
            None => self.unregister_user_function(name),
        }
    }

    /// Check if a function exists (built-in or user-defined)
    pub fn has_function(&self, name: &str) -> bool {
        self.builtin_functions.contains_key(name) || self.get_user_function(name).is_some()
    }

    /// The names of the functions built into the engine, sorted.
    pub fn builtin_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.builtin_functions.keys().cloned().collect();
        names.sort();
        names
    }

    /// The functions written in OQL, the standard library among them,
    /// sorted by name.
    pub fn oql_functions(&self) -> Vec<Arc<UserDefinedFunction>> {
        let mut functions: Vec<Arc<UserDefinedFunction>> = self
            .user_functions
            .read()
            .map(|functions| functions.values().cloned().collect())
            .unwrap_or_default();
        functions.sort_by(|left, right| left.definition.name.cmp(&right.definition.name));
        functions
    }

    /// Get all function names
    pub fn function_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        names.extend(self.builtin_functions.keys().cloned());
        if let Ok(functions) = self.user_functions.read() {
            names.extend(functions.keys().cloned());
        }
        names
    }

    /// Register a built-in function
    fn register(&mut self, name: &str, func: BuiltinFunction) {
        Arc::make_mut(&mut self.builtin_functions).insert(name.to_string(), func);
    }

    /// Register a user-defined function
    pub fn register_user_function(&mut self, func_def: FunctionDefinition) -> OQLResult<()> {
        // Validate function definition
        self.validate_function_definition(&func_def)?;

        let parameter_types = func_def
            .parameters
            .iter()
            .map(|p| p.param_type.clone())
            .collect();

        let user_func = UserDefinedFunction {
            library: standard_library().iter().any(|shipped| *shipped == func_def),
            return_type: func_def.return_type.clone(),
            parameter_types,
            definition: func_def.clone(),
        };

        self.user_functions
            .write()
            .map_err(|_| OQLError::generic("function registry lock poisoned"))?
            .insert(func_def.name.clone(), Arc::new(user_func));
        if let Ok(mut unreadable) = self.unreadable.write() {
            unreadable.remove(&func_def.name);
        }
        Ok(())
    }

    /// Remove a user-defined function. Built-in functions are unaffected.
    pub fn unregister_user_function(&mut self, name: &str) {
        if let Ok(mut functions) = self.user_functions.write() {
            functions.remove(name);
        }
    }

    /// Validate a function definition
    fn validate_function_definition(&self, func_def: &FunctionDefinition) -> OQLResult<()> {
        // Defining a function again replaces it: a script can be run twice,
        // and a later definition can refine an earlier one. A built-in
        // cannot be replaced, since that would silently change the meaning
        // of every query that uses it.
        if self.builtin_functions.contains_key(&func_def.name) {
            return Err(OQLError::Generic {
                message: format!(
                    "'{}' is a built-in function and cannot be redefined",
                    func_def.name
                ),
            });
        }

        // Validate parameter types
        for param in &func_def.parameters {
            if !self.is_valid_type(&param.param_type) {
                return Err(OQLError::TypeError {
                    expected: "valid type".to_string(),
                    actual: param.param_type.clone(),
                });
            }
        }

        // Validate return type if specified
        if let Some(return_type) = &func_def.return_type {
            if !self.is_valid_type(return_type) {
                return Err(OQLError::TypeError {
                    expected: "valid type".to_string(),
                    actual: return_type.to_string(),
                });
            }
        }

        Ok(())
    }

    /// Check if a type name is valid
    fn is_valid_type(&self, type_name: &str) -> bool {
        let trimmed = type_name.trim();
        if trimmed.is_empty() {
            return false;
        }
        if matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "string"
                | "integer"
                | "int"
                | "float"
                | "double"
                | "boolean"
                | "bool"
                | "datetime"
                | "timestamp"
        ) {
            return true;
        }

        // Treat identifier-like names as schema/object types.
        // This keeps function definitions flexible with evolving schemas.
        let mut chars = trimmed.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        (first.is_ascii_alphabetic() || first == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    }

    /// Register all string manipulation functions
    fn register_string_functions(&mut self) {
        self.register("trim", string_trim);
        self.register("upper", string_upper);
        self.register("lower", string_lower);
        self.register("length", string_length);
        self.register("substring", string_substring);
        self.register("concat", string_concat);
        self.register("replace", string_replace);
        self.register("split", string_split);
        self.register("starts_with", string_starts_with);
        self.register("ends_with", string_ends_with);
        self.register("contains", string_contains);
        self.register("matches", text_matches);
        self.register("pad_left", string_pad_left);
        self.register("pad_right", string_pad_right);
    }

    /// Register all math functions
    fn register_math_functions(&mut self) {
        self.register("abs", math_abs);
        self.register("round", math_round);
        self.register("floor", math_floor);
        self.register("ceil", math_ceil);
        self.register("sqrt", math_sqrt);
        self.register("pow", math_pow);
        self.register("min", math_min);
        self.register("max", math_max);
        self.register("sin", math_sin);
        self.register("cos", math_cos);
        self.register("tan", math_tan);
        self.register("log", math_log);
        self.register("ln", math_ln);
        self.register("exp", math_exp);
        self.register("random", math_random);
    }

    /// Register all date/time functions
    fn register_datetime_functions(&mut self) {
        self.register("now", datetime_now);
        self.register("today", datetime_today);
        self.register("days_ago", datetime_days_ago);
        self.register("hours_ago", datetime_hours_ago);
        self.register("minutes_ago", datetime_minutes_ago);
        self.register("format_date", text_or_datetime_format);
        self.register("parse_date", datetime_parse);
        self.register("year", text_or_datetime_year);
        self.register("month", text_or_datetime_month);
        self.register("day", text_or_datetime_day);
        self.register("hour", text_or_datetime_hour);
        self.register("minute", text_or_datetime_minute);
        self.register("second", text_or_datetime_second);
        self.register("weekday", text_or_datetime_weekday);
        self.register("add_days", text_or_datetime_add_days);
        self.register("add_hours", text_or_datetime_add_hours);
        self.register("diff_days", text_or_datetime_diff_days);
        self.register("days_until", datetime_days_until);
        self.register("days_since", datetime_days_since);
        self.register("seconds_until", datetime_seconds_until);
    }

    /// Register utility functions
    fn register_utility_functions(&mut self) {
        self.register("coalesce", utility_coalesce);
        self.register("like", text_like);
        self.register("ilike", text_ilike);
        self.register("contains_all", list_contains_all);
        self.register("contains_any", list_contains_any);
        self.register("join", list_join);
        self.register("reverse", reverse);
        self.register("index_of", index_of);
        self.register("repeat", string_repeat);
        self.register("slice", slice);
        self.register("keys", object_keys);
        self.register("truncate", truncate_text_or_timestamp);
        self.register("format", text_or_datetime_format);
        self.register("weeks", duration_weeks);
        self.register("days", duration_days);
        self.register("hours", duration_hours);
        self.register("minutes", duration_minutes);
        self.register("seconds", duration_seconds);
        self.register("truthy", truthy);
        self.register("in_days", duration_in_days);
        self.register("in_hours", duration_in_hours);
        self.register("in_minutes", duration_in_minutes);
        self.register("in_seconds", duration_in_seconds);
        self.register("list_set", list_set);
        self.register("to_bool", utility_to_bool);
        self.register("to_datetime", utility_to_datetime);
        self.register("if_null", utility_if_null);
        self.register("to_string", utility_to_string);
        self.register("to_int", utility_to_int);
        self.register("to_float", utility_to_float);
        self.register("type_of", utility_type_of);
    }
}

impl Default for FunctionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

// ========== STRING FUNCTIONS ==========

/// Trim whitespace from both ends of a string
fn string_trim(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "trim() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::String(s) => Ok(Value::String(s.trim().into())),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "string".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Convert string to uppercase
fn string_upper(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "upper() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::String(s) => Ok(Value::String(s.to_uppercase().into())),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "string".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Convert string to lowercase
fn string_lower(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "lower() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::String(s) => Ok(Value::String(s.to_lowercase().into())),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "string".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Get string length
fn string_length(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "length() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        // Length counts characters of text and elements of a list.
        Value::String(s) => Ok(Value::Integer(s.chars().count() as i64)),
        Value::List(items) => Ok(Value::Integer(items.len() as i64)),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "string".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Extract substring
fn string_substring(args: &[Value]) -> OQLResult<Value> {
    if args.len() < 2 || args.len() > 3 {
        return Err(OQLError::Generic {
            message: "substring() expects 2 or 3 arguments: substring(string, start) or substring(string, start, length)".to_string(),
        });
    }

    let string = match &args[0] {
        Value::String(s) => s,
        Value::Null => return Ok(Value::Null),
        _ => {
            return Err(OQLError::TypeError {
                expected: "string".to_string(),
                actual: args[0].type_name().to_string(),
            })
        }
    };

    // Positions count characters, not bytes, and are clamped to the string:
    // a start before the beginning is the beginning, and a length that runs
    // past the end (or is negative) takes what is there.
    let start = match &args[1] {
        Value::Integer(i) => usize::try_from(*i).unwrap_or(0),
        _ => {
            return Err(OQLError::TypeError {
                expected: "integer".to_string(),
                actual: args[1].type_name().to_string(),
            })
        }
    };

    let length = match args.get(2) {
        None => usize::MAX,
        Some(Value::Integer(i)) => usize::try_from(*i).unwrap_or(0),
        Some(other) => {
            return Err(OQLError::TypeError {
                expected: "integer".to_string(),
                actual: other.type_name().to_string(),
            })
        }
    };

    let result: String = string.chars().skip(start).take(length).collect();

    Ok(Value::String(result.into()))
}

/// Concatenate strings
fn string_concat(args: &[Value]) -> OQLResult<Value> {
    if args.is_empty() {
        return Ok(Value::String(String::new().into()));
    }

    let mut result = String::new();
    for arg in args {
        match arg {
            Value::String(s) => result.push_str(s),
            Value::Integer(i) => result.push_str(&i.to_string()),
            Value::Float(f) => result.push_str(&f.to_string()),
            Value::Boolean(b) => result.push_str(&b.to_string()),
            Value::Null => {} // Skip null values
            _ => result.push_str(&arg.to_string_repr()),
        }
    }

    Ok(Value::String(result.into()))
}

/// Replace substring
fn string_replace(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 3 {
        return Err(OQLError::Generic {
            message: "replace() expects exactly 3 arguments: replace(string, from, to)".to_string(),
        });
    }

    let string = match &args[0] {
        Value::String(s) => s,
        Value::Null => return Ok(Value::Null),
        _ => {
            return Err(OQLError::TypeError {
                expected: "string".to_string(),
                actual: args[0].type_name().to_string(),
            })
        }
    };

    let from = match &args[1] {
        Value::String(s) => s,
        _ => {
            return Err(OQLError::TypeError {
                expected: "string".to_string(),
                actual: args[1].type_name().to_string(),
            })
        }
    };

    let to = match &args[2] {
        Value::String(s) => s,
        _ => {
            return Err(OQLError::TypeError {
                expected: "string".to_string(),
                actual: args[2].type_name().to_string(),
            })
        }
    };

    Ok(Value::String(string.replace(from.as_str(), to.as_str()).into()))
}

/// Split string into array
fn string_split(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 2 {
        return Err(OQLError::Generic {
            message: "split() expects exactly 2 arguments: split(string, delimiter)".to_string(),
        });
    }

    let string = match &args[0] {
        Value::String(s) => s,
        Value::Null => return Ok(Value::Null),
        _ => {
            return Err(OQLError::TypeError {
                expected: "string".to_string(),
                actual: args[0].type_name().to_string(),
            })
        }
    };

    let delimiter = match &args[1] {
        Value::String(s) => s,
        _ => {
            return Err(OQLError::TypeError {
                expected: "string".to_string(),
                actual: args[1].type_name().to_string(),
            })
        }
    };

    Ok(Value::List(
        string
            .split(delimiter.as_str())
            .map(|piece| Value::String(piece.into()))
            .collect(),
    ))
}

/// Check if string starts with prefix
fn string_starts_with(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 2 {
        return Err(OQLError::Generic {
            message: "starts_with() expects exactly 2 arguments: starts_with(string, prefix)"
                .to_string(),
        });
    }

    let string = match &args[0] {
        Value::String(s) => s,
        Value::Null => return Ok(Value::Null),
        _ => {
            return Err(OQLError::TypeError {
                expected: "string".to_string(),
                actual: args[0].type_name().to_string(),
            })
        }
    };

    let prefix = match &args[1] {
        Value::String(s) => s,
        _ => {
            return Err(OQLError::TypeError {
                expected: "string".to_string(),
                actual: args[1].type_name().to_string(),
            })
        }
    };

    Ok(Value::Boolean(string.starts_with(prefix.as_str())))
}

/// Check if string ends with suffix
fn string_ends_with(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 2 {
        return Err(OQLError::Generic {
            message: "ends_with() expects exactly 2 arguments: ends_with(string, suffix)"
                .to_string(),
        });
    }

    let string = match &args[0] {
        Value::String(s) => s,
        Value::Null => return Ok(Value::Null),
        _ => {
            return Err(OQLError::TypeError {
                expected: "string".to_string(),
                actual: args[0].type_name().to_string(),
            })
        }
    };

    let suffix = match &args[1] {
        Value::String(s) => s,
        _ => {
            return Err(OQLError::TypeError {
                expected: "string".to_string(),
                actual: args[1].type_name().to_string(),
            })
        }
    };

    Ok(Value::Boolean(string.ends_with(suffix.as_str())))
}

thread_local! {
    /// Patterns already compiled on this thread. A query tests one pattern
    /// against every row, and a server sees the same few patterns again and
    /// again, so compiling is paid once.
    static PATTERNS: std::cell::RefCell<std::collections::HashMap<String, regex::Regex>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// The compiled form of `pattern`, from this thread's cache.
pub(crate) fn compiled_pattern(pattern: &str) -> OQLResult<regex::Regex> {
    /// More distinct patterns than this and the cache starts over.
    const MOST_PATTERNS: usize = 256;

    if let Some(known) = PATTERNS.with(|patterns| patterns.borrow().get(pattern).cloned()) {
        return Ok(known);
    }
    let compiled = regex::Regex::new(pattern).map_err(|error| OQLError::FunctionError {
        message: format!("matches(): \"{pattern}\" is not a valid pattern: {error}"),
    })?;
    PATTERNS.with(|patterns| {
        let mut patterns = patterns.borrow_mut();
        if patterns.len() >= MOST_PATTERNS {
            patterns.clear();
        }
        patterns.insert(pattern.to_string(), compiled.clone());
    });
    Ok(compiled)
}

/// The text every match of `pattern` must start with, when there is one.
///
/// `^ab-[0-9]+` can only match text that starts with `ab-`, so a field
/// tested against it need only be read from `"ab-"` up to the next prefix,
/// which an index on the field does without touching the rest. `None` for
/// a pattern that can match elsewhere than the start, that ignores case,
/// or whose matches share no opening text.
pub(crate) fn required_prefix(pattern: &str) -> Option<String> {
    use regex_syntax::hir::literal::{ExtractKind, Extractor};
    use regex_syntax::hir::Look;

    let hir = regex_syntax::parse(pattern).ok()?;
    // Every match has to begin at the very start of the text.
    if !hir.properties().look_set_prefix().contains(Look::Start) {
        return None;
    }
    let mut extractor = Extractor::new();
    extractor.kind(ExtractKind::Prefix);
    let prefixes = extractor.extract(&hir);
    let shared = prefixes.longest_common_prefix()?;
    // Cut back to whole characters: the shared bytes may end inside one.
    let mut end = shared.len();
    while end > 0 && std::str::from_utf8(&shared[..end]).is_err() {
        end -= 1;
    }
    let prefix = std::str::from_utf8(&shared[..end]).ok()?;
    (!prefix.is_empty()).then(|| prefix.to_string())
}

/// The least text greater than everything that starts with `prefix`, or
/// `None` when nothing is.
pub(crate) fn after_prefix(prefix: &str) -> Option<String> {
    let mut characters: Vec<char> = prefix.chars().collect();
    while let Some(last) = characters.pop() {
        // The next character, stepping over the gap where no characters are.
        let next = match last as u32 {
            0xD7FF => Some('\u{E000}'),
            code => char::from_u32(code + 1),
        };
        if let Some(next) = next {
            characters.push(next);
            return Some(characters.into_iter().collect());
        }
    }
    None
}

/// `matches(text, pattern)`: whether the regular expression `pattern` is
/// found anywhere in `text`. Anchor it with `^` and `$` to match the whole
/// text, and start it with `(?i)` to ignore case. Matching takes time in
/// proportion to the text, whatever the pattern: there are no
/// back-references or look-around to make it otherwise. Text that is null
/// or not text matches nothing.
fn text_matches(args: &[Value]) -> OQLResult<Value> {
    let [text, pattern] = args else {
        return Err(OQLError::FunctionError {
            message: "matches() expects exactly 2 arguments: matches(text, pattern)".to_string(),
        });
    };
    let Value::String(pattern) = pattern else {
        return Err(OQLError::TypeError {
            expected: "a pattern written as text".to_string(),
            actual: pattern.type_name().to_string(),
        });
    };
    let compiled = compiled_pattern(pattern)?;
    Ok(Value::Boolean(match text {
        Value::String(text) => compiled.is_match(text),
        _ => false,
    }))
}

/// Check if string contains substring
fn string_contains(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 2 {
        return Err(OQLError::Generic {
            message: "contains() expects exactly 2 arguments: contains(string, substring)"
                .to_string(),
        });
    }

    // As a method, `.tags.contains("beta")` asks about a list's elements.
    if let Value::List(_) = &args[0] {
        return Ok(Value::Boolean(crate::value_semantics::matches(
            &args[0],
            &crate::parser::ComparisonOperator::Contains,
            &args[1],
        )));
    }

    let string = match &args[0] {
        Value::String(s) => s,
        Value::Null => return Ok(Value::Null),
        _ => {
            return Err(OQLError::TypeError {
                expected: "string".to_string(),
                actual: args[0].type_name().to_string(),
            })
        }
    };

    let substring = match &args[1] {
        Value::String(s) => s,
        _ => {
            return Err(OQLError::TypeError {
                expected: "string".to_string(),
                actual: args[1].type_name().to_string(),
            })
        }
    };

    Ok(Value::Boolean(string.contains(substring.as_str())))
}

/// Longest string a padding function will produce. A query must not be able
/// to request an arbitrarily large allocation with one integer.
const MAX_PADDED_LENGTH: usize = 1 << 20;

fn padded_length(requested: i64) -> OQLResult<usize> {
    let length = usize::try_from(requested).unwrap_or(0);
    if length > MAX_PADDED_LENGTH {
        return Err(OQLError::FunctionError {
            message: format!(
                "padding to {requested} characters exceeds the limit of {MAX_PADDED_LENGTH}"
            ),
        });
    }
    Ok(length)
}

/// Pad string on the left
fn string_pad_left(args: &[Value]) -> OQLResult<Value> {
    if args.len() < 2 || args.len() > 3 {
        return Err(OQLError::Generic {
            message: "pad_left() expects 2 or 3 arguments: pad_left(string, length) or pad_left(string, length, pad_char)".to_string(),
        });
    }

    let string = match &args[0] {
        Value::String(s) => s,
        Value::Null => return Ok(Value::Null),
        _ => {
            return Err(OQLError::TypeError {
                expected: "string".to_string(),
                actual: args[0].type_name().to_string(),
            })
        }
    };

    let length = match &args[1] {
        Value::Integer(i) => padded_length(*i)?,
        _ => {
            return Err(OQLError::TypeError {
                expected: "integer".to_string(),
                actual: args[1].type_name().to_string(),
            })
        }
    };

    let pad_char = if args.len() == 3 {
        match &args[2] {
            Value::String(s) => s.chars().next().unwrap_or(' '),
            _ => {
                return Err(OQLError::TypeError {
                    expected: "string".to_string(),
                    actual: args[2].type_name().to_string(),
                })
            }
        }
    } else {
        ' '
    };

    let current = string.chars().count();
    if current >= length {
        Ok(Value::String(string.clone()))
    } else {
        let padding = pad_char.to_string().repeat(length - current);
        Ok(Value::String(format!("{}{}", padding, string).into()))
    }
}

/// Pad string on the right
fn string_pad_right(args: &[Value]) -> OQLResult<Value> {
    if args.len() < 2 || args.len() > 3 {
        return Err(OQLError::Generic {
            message: "pad_right() expects 2 or 3 arguments: pad_right(string, length) or pad_right(string, length, pad_char)".to_string(),
        });
    }

    let string = match &args[0] {
        Value::String(s) => s,
        Value::Null => return Ok(Value::Null),
        _ => {
            return Err(OQLError::TypeError {
                expected: "string".to_string(),
                actual: args[0].type_name().to_string(),
            })
        }
    };

    let length = match &args[1] {
        Value::Integer(i) => padded_length(*i)?,
        _ => {
            return Err(OQLError::TypeError {
                expected: "integer".to_string(),
                actual: args[1].type_name().to_string(),
            })
        }
    };

    let pad_char = if args.len() == 3 {
        match &args[2] {
            Value::String(s) => s.chars().next().unwrap_or(' '),
            _ => {
                return Err(OQLError::TypeError {
                    expected: "string".to_string(),
                    actual: args[2].type_name().to_string(),
                })
            }
        }
    } else {
        ' '
    };

    let current = string.chars().count();
    if current >= length {
        Ok(Value::String(string.clone()))
    } else {
        let padding = pad_char.to_string().repeat(length - current);
        Ok(Value::String(format!("{}{}", string, padding).into()))
    }
}

// ========== MATH FUNCTIONS ==========

/// Absolute value
fn math_abs(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "abs() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::Integer(i) => Ok(Value::Integer(i.abs())),
        Value::Float(f) => Ok(Value::Float(f.abs())),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "numeric type".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Round to nearest integer
fn math_round(args: &[Value]) -> OQLResult<Value> {
    // `round(x, 2)`: to that many places after the point, as a float.
    if let [value, Value::Integer(places)] = args {
        let scale = 10f64.powi((*places).clamp(-15, 15) as i32);
        return match value {
            Value::Integer(i) => Ok(Value::Float(((*i as f64) * scale).round() / scale)),
            Value::Float(f) => Ok(Value::Float((f * scale).round() / scale)),
            Value::Null => Ok(Value::Null),
            other => Err(OQLError::TypeError {
                expected: "numeric type".to_string(),
                actual: other.type_name().to_string(),
            }),
        };
    }
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "round() expects a number, and optionally how many places to keep: round(x) or round(x, 2)"
                .to_string(),
        });
    }

    match &args[0] {
        Value::Integer(i) => Ok(Value::Integer(*i)),
        Value::Float(f) => Ok(Value::Integer(f.round() as i64)),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "numeric type".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Floor (round down)
fn math_floor(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "floor() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::Integer(i) => Ok(Value::Integer(*i)),
        Value::Float(f) => Ok(Value::Integer(f.floor() as i64)),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "numeric type".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Ceiling (round up)
fn math_ceil(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "ceil() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::Integer(i) => Ok(Value::Integer(*i)),
        Value::Float(f) => Ok(Value::Integer(f.ceil() as i64)),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "numeric type".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Square root
fn math_sqrt(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "sqrt() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::Integer(i) => {
            if *i < 0 {
                Err(OQLError::Generic {
                    message: "sqrt() of negative number".to_string(),
                })
            } else {
                Ok(Value::Float((*i as f64).sqrt()))
            }
        }
        Value::Float(f) => {
            if *f < 0.0 {
                Err(OQLError::Generic {
                    message: "sqrt() of negative number".to_string(),
                })
            } else {
                Ok(Value::Float(f.sqrt()))
            }
        }
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "numeric type".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Power function
fn math_pow(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 2 {
        return Err(OQLError::Generic {
            message: "pow() expects exactly 2 arguments: pow(base, exponent)".to_string(),
        });
    }

    let base = match &args[0] {
        Value::Integer(i) => *i as f64,
        Value::Float(f) => *f,
        Value::Null => return Ok(Value::Null),
        _ => {
            return Err(OQLError::TypeError {
                expected: "numeric type".to_string(),
                actual: args[0].type_name().to_string(),
            })
        }
    };

    let exponent = match &args[1] {
        Value::Integer(i) => *i as f64,
        Value::Float(f) => *f,
        Value::Null => return Ok(Value::Null),
        _ => {
            return Err(OQLError::TypeError {
                expected: "numeric type".to_string(),
                actual: args[1].type_name().to_string(),
            })
        }
    };

    Ok(Value::Float(base.powf(exponent)))
}

/// Minimum of two values
fn math_min(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 2 {
        return Err(OQLError::Generic {
            message: "min() expects exactly 2 arguments".to_string(),
        });
    }

    match (&args[0], &args[1]) {
        (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
        (Value::Integer(a), Value::Integer(b)) => Ok(Value::Integer(*a.min(b))),
        (Value::Float(a), Value::Float(b)) => Ok(Value::Float(a.min(*b))),
        (Value::Integer(a), Value::Float(b)) => Ok(Value::Float((*a as f64).min(*b))),
        (Value::Float(a), Value::Integer(b)) => Ok(Value::Float(a.min(*b as f64))),
        _ => Err(OQLError::TypeError {
            expected: "numeric types".to_string(),
            actual: format!("{} and {}", args[0].type_name(), args[1].type_name()),
        }),
    }
}

/// Maximum of two values
fn math_max(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 2 {
        return Err(OQLError::Generic {
            message: "max() expects exactly 2 arguments".to_string(),
        });
    }

    match (&args[0], &args[1]) {
        (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
        (Value::Integer(a), Value::Integer(b)) => Ok(Value::Integer(*a.max(b))),
        (Value::Float(a), Value::Float(b)) => Ok(Value::Float(a.max(*b))),
        (Value::Integer(a), Value::Float(b)) => Ok(Value::Float((*a as f64).max(*b))),
        (Value::Float(a), Value::Integer(b)) => Ok(Value::Float(a.max(*b as f64))),
        _ => Err(OQLError::TypeError {
            expected: "numeric types".to_string(),
            actual: format!("{} and {}", args[0].type_name(), args[1].type_name()),
        }),
    }
}

/// Sine function
fn math_sin(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "sin() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::Integer(i) => Ok(Value::Float((*i as f64).sin())),
        Value::Float(f) => Ok(Value::Float(f.sin())),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "numeric type".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Cosine function
fn math_cos(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "cos() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::Integer(i) => Ok(Value::Float((*i as f64).cos())),
        Value::Float(f) => Ok(Value::Float(f.cos())),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "numeric type".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Tangent function
fn math_tan(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "tan() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::Integer(i) => Ok(Value::Float((*i as f64).tan())),
        Value::Float(f) => Ok(Value::Float(f.tan())),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "numeric type".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Logarithm base 10
fn math_log(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "log() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::Integer(i) => {
            if *i <= 0 {
                Err(OQLError::Generic {
                    message: "log() of non-positive number".to_string(),
                })
            } else {
                Ok(Value::Float((*i as f64).log10()))
            }
        }
        Value::Float(f) => {
            if *f <= 0.0 {
                Err(OQLError::Generic {
                    message: "log() of non-positive number".to_string(),
                })
            } else {
                Ok(Value::Float(f.log10()))
            }
        }
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "numeric type".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Natural logarithm
fn math_ln(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "ln() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::Integer(i) => {
            if *i <= 0 {
                Err(OQLError::Generic {
                    message: "ln() of non-positive number".to_string(),
                })
            } else {
                Ok(Value::Float((*i as f64).ln()))
            }
        }
        Value::Float(f) => {
            if *f <= 0.0 {
                Err(OQLError::Generic {
                    message: "ln() of non-positive number".to_string(),
                })
            } else {
                Ok(Value::Float(f.ln()))
            }
        }
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "numeric type".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Exponential function (e^x)
fn math_exp(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "exp() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::Integer(i) => Ok(Value::Float((*i as f64).exp())),
        Value::Float(f) => Ok(Value::Float(f.exp())),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "numeric type".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Random number between 0 and 1
fn math_random(args: &[Value]) -> OQLResult<Value> {
    if !args.is_empty() {
        return Err(OQLError::Generic {
            message: "random() expects no arguments".to_string(),
        });
    }

    use rand::Rng;
    let mut rng = rand::thread_rng();
    Ok(Value::Float(rng.gen::<f64>()))
}

// ========== DATE/TIME FUNCTIONS ==========

thread_local! {
    /// The time the statement now running first asked for. `None` outside a
    /// statement, and inside one until it asks.
    static STATEMENT_TIME: std::cell::Cell<Option<Option<DateTime<Utc>>>> = const { std::cell::Cell::new(None) };
}

/// Told by the executor that a statement is starting on this thread.
pub fn statement_time_begins() {
    STATEMENT_TIME.with(|time| time.set(Some(None)));
}

/// Told by the executor that the statement is over.
pub fn statement_time_ends() {
    STATEMENT_TIME.with(|time| time.set(None));
}

/// The time, as one statement sees it: the same however many times it asks.
/// Two fields that default to `now()` in one insert are equal, and every
/// row of an update is stamped alike. Outside a statement it is the clock.
pub fn statement_time() -> DateTime<Utc> {
    STATEMENT_TIME.with(|time| match time.get() {
        Some(Some(fixed)) => fixed,
        Some(None) => {
            let now = timestamp_now();
            time.set(Some(Some(now)));
            now
        }
        None => timestamp_now(),
    })
}

/// Get current date and time
fn datetime_now(args: &[Value]) -> OQLResult<Value> {
    if !args.is_empty() {
        return Err(OQLError::Generic {
            message: "now() expects no arguments".to_string(),
        });
    }

    Ok(Value::DateTime(statement_time()))
}

/// Get current date (midnight)
fn datetime_today(args: &[Value]) -> OQLResult<Value> {
    if !args.is_empty() {
        return Err(OQLError::Generic {
            message: "today() expects no arguments".to_string(),
        });
    }

    let now = statement_time();
    let today = now.date_naive().and_hms_opt(0, 0, 0).unwrap();
    Ok(Value::DateTime(Utc.from_utc_datetime(&today)))
}

/// Get date N days ago
fn datetime_days_ago(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "days_ago() expects exactly 1 argument".to_string(),
        });
    }

    let days = match &args[0] {
        Value::Integer(i) => *i,
        _ => {
            return Err(OQLError::TypeError {
                expected: "integer".to_string(),
                actual: args[0].type_name().to_string(),
            })
        }
    };

    let now = statement_time();
    let past = now - Duration::days(days);
    Ok(Value::DateTime(past))
}

/// Get date N hours ago
fn datetime_hours_ago(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "hours_ago() expects exactly 1 argument".to_string(),
        });
    }

    let hours = match &args[0] {
        Value::Integer(i) => *i,
        _ => {
            return Err(OQLError::TypeError {
                expected: "integer".to_string(),
                actual: args[0].type_name().to_string(),
            })
        }
    };

    let now = statement_time();
    let past = now - Duration::hours(hours);
    Ok(Value::DateTime(past))
}

/// Get date N minutes ago
fn datetime_minutes_ago(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "minutes_ago() expects exactly 1 argument".to_string(),
        });
    }

    let minutes = match &args[0] {
        Value::Integer(i) => *i,
        _ => {
            return Err(OQLError::TypeError {
                expected: "integer".to_string(),
                actual: args[0].type_name().to_string(),
            })
        }
    };

    let now = statement_time();
    let past = now - Duration::minutes(minutes);
    Ok(Value::DateTime(past))
}

/// Format date as string
fn datetime_format(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 2 {
        return Err(OQLError::Generic {
            message: "format_date() expects exactly 2 arguments: format_date(datetime, format)"
                .to_string(),
        });
    }

    let datetime = match &args[0] {
        Value::DateTime(dt) => dt,
        Value::Null => return Ok(Value::Null),
        _ => {
            return Err(OQLError::TypeError {
                expected: "datetime".to_string(),
                actual: args[0].type_name().to_string(),
            })
        }
    };

    let format = match &args[1] {
        Value::String(s) => s,
        _ => {
            return Err(OQLError::TypeError {
                expected: "string".to_string(),
                actual: args[1].type_name().to_string(),
            })
        }
    };

    use std::fmt::Write;
    let mut failed = false;
    let text = crate::document::Text::build(|out| {
        failed = write!(out, "{}", datetime.format(format)).is_err();
    });
    if failed {
        return Err(OQLError::Generic {
            message: format!("format_date() cannot use the format {format:?}"),
        });
    }
    Ok(Value::String(text))
}

/// Parse date from string
fn datetime_parse(args: &[Value]) -> OQLResult<Value> {
    if args.len() < 1 || args.len() > 2 {
        return Err(OQLError::Generic {
            message: "parse_date() expects 1 or 2 arguments: parse_date(string) or parse_date(string, format)".to_string(),
        });
    }

    let date_str = match &args[0] {
        Value::String(s) => s,
        Value::Null => return Ok(Value::Null),
        _ => {
            return Err(OQLError::TypeError {
                expected: "string".to_string(),
                actual: args[0].type_name().to_string(),
            })
        }
    };

    // Try common formats if no format specified
    if args.len() == 1 {
        // Try ISO 8601 format first
        if let Ok(dt) = DateTime::parse_from_rfc3339(date_str) {
            return Ok(Value::DateTime(to_stored_precision(dt.with_timezone(&Utc))));
        }

        // Try other common formats
        let formats = ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d", "%m/%d/%Y", "%d/%m/%Y"];

        for format in &formats {
            if let Ok(naive_dt) = NaiveDateTime::parse_from_str(date_str, format) {
                return Ok(Value::DateTime(to_stored_precision(
                    Utc.from_utc_datetime(&naive_dt),
                )));
            }
        }

        return Err(OQLError::Generic {
            message: format!("Unable to parse date: {}", date_str),
        });
    } else {
        let format = match &args[1] {
            Value::String(s) => s,
            _ => {
                return Err(OQLError::TypeError {
                    expected: "string".to_string(),
                    actual: args[1].type_name().to_string(),
                })
            }
        };

        match NaiveDateTime::parse_from_str(date_str, format) {
            Ok(naive_dt) => Ok(Value::DateTime(to_stored_precision(
                Utc.from_utc_datetime(&naive_dt),
            ))),
            Err(_) => Err(OQLError::Generic {
                message: format!(
                    "Unable to parse date '{}' with format '{}'",
                    date_str, format
                ),
            }),
        }
    }
}

/// `truncate(text, 3)` is the first three characters; `truncate(when,
/// "month")` is the start of the month.
fn truncate_text_or_timestamp(args: &[Value]) -> OQLResult<Value> {
    match args {
        [Value::String(text), Value::Integer(length)] => {
            Ok(Value::String(text.chars().take((*length).max(0) as usize).collect::<String>().into()))
        }
        [Value::Null, Value::Integer(_)] => Ok(Value::Null),
        _ => text_or_datetime_truncate(args),
    }
}

/// Timestamps may arrive as text (RFC 3339 or a bare date), for example
/// from a collection that stores them in a `String` field. Time functions
/// read such text as the instant it denotes.
fn timestamps_from_text(args: &[Value]) -> Vec<Value> {
    args.iter()
        .map(|arg| match arg {
            Value::String(text) => crate::value_semantics::parse_timestamp(text)
                .map(Value::DateTime)
                .unwrap_or_else(|| arg.clone()),
            other => other.clone(),
        })
        .collect()
}

macro_rules! accept_timestamp_text {
    ($($wrapper:ident => $function:ident),* $(,)?) => {
        $(fn $wrapper(args: &[Value]) -> OQLResult<Value> {
            $function(&timestamps_from_text(args))
        })*
    };
}

accept_timestamp_text! {
    text_or_datetime_format => datetime_format,
    text_or_datetime_year => datetime_year,
    text_or_datetime_month => datetime_month,
    text_or_datetime_day => datetime_day,
    text_or_datetime_hour => datetime_hour,
    text_or_datetime_minute => datetime_minute,
    text_or_datetime_second => datetime_second,
    text_or_datetime_weekday => datetime_weekday,
    text_or_datetime_add_days => datetime_add_days,
    text_or_datetime_add_hours => datetime_add_hours,
    text_or_datetime_diff_days => datetime_diff_days,
    text_or_datetime_truncate => datetime_truncate,
}

/// Extract year from date
fn datetime_year(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "year() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::DateTime(dt) => Ok(Value::Integer(dt.year() as i64)),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "datetime".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Extract month from date
fn datetime_month(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "month() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::DateTime(dt) => Ok(Value::Integer(dt.month() as i64)),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "datetime".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Extract day from date
fn datetime_day(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "day() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::DateTime(dt) => Ok(Value::Integer(dt.day() as i64)),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "datetime".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Extract hour from date
fn datetime_hour(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "hour() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::DateTime(dt) => Ok(Value::Integer(dt.hour() as i64)),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "datetime".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Extract minute from date
fn datetime_minute(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "minute() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::DateTime(dt) => Ok(Value::Integer(dt.minute() as i64)),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "datetime".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Extract second from date
fn datetime_second(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "second() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::DateTime(dt) => Ok(Value::Integer(dt.second() as i64)),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "datetime".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Get weekday (0 = Sunday, 6 = Saturday)
fn datetime_weekday(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "weekday() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::DateTime(dt) => Ok(Value::Integer(dt.weekday().num_days_from_sunday() as i64)),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "datetime".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Add days to date
fn datetime_add_days(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 2 {
        return Err(OQLError::Generic {
            message: "add_days() expects exactly 2 arguments: add_days(datetime, days)".to_string(),
        });
    }

    let datetime = match &args[0] {
        Value::DateTime(dt) => dt,
        Value::Null => return Ok(Value::Null),
        _ => {
            return Err(OQLError::TypeError {
                expected: "datetime".to_string(),
                actual: args[0].type_name().to_string(),
            })
        }
    };

    let days = match &args[1] {
        Value::Integer(i) => *i,
        _ => {
            return Err(OQLError::TypeError {
                expected: "integer".to_string(),
                actual: args[1].type_name().to_string(),
            })
        }
    };

    let result = *datetime + Duration::days(days);
    Ok(Value::DateTime(result))
}

/// Add hours to date
fn datetime_add_hours(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 2 {
        return Err(OQLError::Generic {
            message: "add_hours() expects exactly 2 arguments: add_hours(datetime, hours)"
                .to_string(),
        });
    }

    let datetime = match &args[0] {
        Value::DateTime(dt) => dt,
        Value::Null => return Ok(Value::Null),
        _ => {
            return Err(OQLError::TypeError {
                expected: "datetime".to_string(),
                actual: args[0].type_name().to_string(),
            })
        }
    };

    let hours = match &args[1] {
        Value::Integer(i) => *i,
        _ => {
            return Err(OQLError::TypeError {
                expected: "integer".to_string(),
                actual: args[1].type_name().to_string(),
            })
        }
    };

    let result = *datetime + Duration::hours(hours);
    Ok(Value::DateTime(result))
}

/// Calculate difference in days between two dates
fn datetime_diff_days(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 2 {
        return Err(OQLError::Generic {
            message: "diff_days() expects exactly 2 arguments: diff_days(datetime1, datetime2)"
                .to_string(),
        });
    }

    let dt1 = match &args[0] {
        Value::DateTime(dt) => dt,
        Value::Null => return Ok(Value::Null),
        _ => {
            return Err(OQLError::TypeError {
                expected: "datetime".to_string(),
                actual: args[0].type_name().to_string(),
            })
        }
    };

    let dt2 = match &args[1] {
        Value::DateTime(dt) => dt,
        Value::Null => return Ok(Value::Null),
        _ => {
            return Err(OQLError::TypeError {
                expected: "datetime".to_string(),
                actual: args[1].type_name().to_string(),
            })
        }
    };

    let diff = *dt2 - *dt1;
    Ok(Value::Integer(diff.num_days()))
}

// ========== UTILITY FUNCTIONS ==========

/// Return first non-null value
fn utility_coalesce(args: &[Value]) -> OQLResult<Value> {
    if args.is_empty() {
        return Err(OQLError::Generic {
            message: "coalesce() expects at least 1 argument".to_string(),
        });
    }

    for arg in args {
        if !arg.is_null() {
            return Ok(arg.clone());
        }
    }

    Ok(Value::Null)
}

/// Return default value if first argument is null
fn utility_if_null(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 2 {
        return Err(OQLError::Generic {
            message: "if_null() expects exactly 2 arguments: if_null(value, default)".to_string(),
        });
    }

    if args[0].is_null() {
        Ok(args[1].clone())
    } else {
        Ok(args[0].clone())
    }
}

/// Convert value to string
fn utility_to_string(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "to_string() expects exactly 1 argument".to_string(),
        });
    }

    Ok(Value::String(args[0].to_string_repr().into()))
}

/// Convert value to integer
fn utility_to_int(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "to_int() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::Integer(i) => Ok(Value::Integer(*i)),
        Value::Float(f) => Ok(Value::Integer(*f as i64)),
        Value::String(s) => match s.parse::<i64>() {
            Ok(i) => Ok(Value::Integer(i)),
            Err(_) => Err(OQLError::Generic {
                message: format!("Cannot convert '{}' to integer", s),
            }),
        },
        Value::Boolean(b) => Ok(Value::Integer(if *b { 1 } else { 0 })),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "convertible type".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Convert value to float
fn utility_to_float(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "to_float() expects exactly 1 argument".to_string(),
        });
    }

    match &args[0] {
        Value::Integer(i) => Ok(Value::Float(*i as f64)),
        Value::Float(f) => Ok(Value::Float(*f)),
        Value::String(s) => match s.parse::<f64>() {
            Ok(f) => Ok(Value::Float(f)),
            Err(_) => Err(OQLError::Generic {
                message: format!("Cannot convert '{}' to float", s),
            }),
        },
        Value::Boolean(b) => Ok(Value::Float(if *b { 1.0 } else { 0.0 })),
        Value::Null => Ok(Value::Null),
        _ => Err(OQLError::TypeError {
            expected: "convertible type".to_string(),
            actual: args[0].type_name().to_string(),
        }),
    }
}

/// Get type name of value
fn utility_type_of(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "type_of() expects exactly 1 argument".to_string(),
        });
    }

    Ok(Value::String(args[0].type_name().into()))
}

/// Convert a value to a boolean: `true`/`false` text, zero and non-zero
/// numbers. Anything else has no boolean reading and yields null.
fn utility_to_bool(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "to_bool() expects exactly 1 argument".to_string(),
        });
    }
    Ok(match &args[0] {
        Value::Boolean(value) => Value::Boolean(*value),
        Value::Integer(value) => Value::Boolean(*value != 0),
        Value::Float(value) => Value::Boolean(*value != 0.0),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" => Value::Boolean(true),
            "false" | "no" | "0" => Value::Boolean(false),
            _ => Value::Null,
        },
        _ => Value::Null,
    })
}

/// Convert timestamp text (RFC 3339 or a bare date) to a timestamp. Text
/// that is not a timestamp yields null.
fn utility_to_datetime(args: &[Value]) -> OQLResult<Value> {
    if args.len() != 1 {
        return Err(OQLError::Generic {
            message: "to_datetime() expects exactly 1 argument".to_string(),
        });
    }
    Ok(match &args[0] {
        Value::DateTime(instant) => Value::DateTime(*instant),
        Value::String(text) => crate::value_semantics::parse_timestamp(text)
            .map(Value::DateTime)
            .unwrap_or(Value::Null),
        _ => Value::Null,
    })
}

fn two_timestamps(name: &str, args: &[Value]) -> OQLResult<Option<(DateTime<Utc>, DateTime<Utc>)>> {
    if args.len() != 2 {
        return Err(OQLError::Generic {
            message: format!("{name}() expects exactly 2 arguments: {name}(from, to)"),
        });
    }
    match timestamps_from_text(args).as_slice() {
        [Value::DateTime(from), Value::DateTime(to)] => Ok(Some((*from, *to))),
        // An absent timestamp has no distance to anything.
        [Value::Null, _] | [_, Value::Null] => Ok(None),
        [first, second] => Err(OQLError::TypeError {
            expected: "two timestamps".to_string(),
            actual: format!("{} and {}", first.type_name(), second.type_name()),
        }),
        _ => unreachable!("argument count was checked"),
    }
}

/// Whole days from the first timestamp until the second:
/// `.created_at.days_until(now())`.
fn datetime_days_until(args: &[Value]) -> OQLResult<Value> {
    Ok(two_timestamps("days_until", args)?
        .map(|(from, to)| Value::Integer((to - from).num_days()))
        .unwrap_or(Value::Null))
}

/// Whole seconds from the first timestamp until the second, for gaps too
/// short to count in days: `prev(.at).seconds_until(.at)`.
fn datetime_seconds_until(args: &[Value]) -> OQLResult<Value> {
    Ok(two_timestamps("seconds_until", args)?
        .map(|(from, to)| Value::Integer((to - from).num_seconds()))
        .unwrap_or(Value::Null))
}

/// Whole days since the second timestamp, as of the first:
/// `now().days_since(.created_at)`.
fn datetime_days_since(args: &[Value]) -> OQLResult<Value> {
    // `days_since(.joined)`: whole days from then until now.
    if let [earlier] = args {
        return Ok(match timestamps_from_text(std::slice::from_ref(earlier)).as_slice() {
            [Value::DateTime(earlier)] => Value::Integer((statement_time() - *earlier).num_days()),
            [Value::Null] => Value::Null,
            [other] => {
                return Err(OQLError::TypeError {
                    expected: "a timestamp".to_string(),
                    actual: other.type_name().to_string(),
                })
            }
            _ => unreachable!("one argument was given"),
        });
    }
    Ok(two_timestamps("days_since", args)?
        .map(|(as_of, earlier)| Value::Integer((as_of - earlier).num_days()))
        .unwrap_or(Value::Null))
}


// What makes common questions short to ask.

fn wrong_arguments(usage: &str) -> OQLError {
    OQLError::FunctionError {
        message: format!("expected {usage}"),
    }
}

/// A SQL pattern as a regular expression: `%` is any run of characters and
/// `_` is any one. Everything else stands for itself.
fn pattern_from_like(pattern: &str, ignoring_case: bool) -> String {
    let mut regex = String::from(if ignoring_case { "(?is)^" } else { "(?s)^" });
    for character in pattern.chars() {
        match character {
            '%' => regex.push_str(".*"),
            '_' => regex.push('.'),
            other => regex.push_str(&regex_syntax::escape(&other.to_string())),
        }
    }
    regex.push('$');
    regex
}

fn like(args: &[Value], ignoring_case: bool) -> OQLResult<Value> {
    let [text, Value::String(pattern)] = args else {
        return Err(wrong_arguments("like(text, pattern), with % for any run of characters and _ for one"));
    };
    let compiled = compiled_pattern(&pattern_from_like(pattern, ignoring_case))?;
    Ok(Value::Boolean(match text {
        Value::String(text) => compiled.is_match(text),
        _ => false,
    }))
}

/// `.name like "A%"`.
fn text_like(args: &[Value]) -> OQLResult<Value> {
    like(args, false)
}

/// `.name ilike "ada%"`: the same, whatever the case of the letters.
fn text_ilike(args: &[Value]) -> OQLResult<Value> {
    like(args, true)
}

/// `.tags contains_all ["vip", "early"]`: every one of them is in the list.
fn list_contains_all(args: &[Value]) -> OQLResult<Value> {
    match args {
        [Value::List(held), Value::List(wanted)] => Ok(Value::Boolean(
            wanted.iter().all(|one| held.iter().any(|item| crate::value_semantics::equal(item, one))),
        )),
        [Value::Null, _] => Ok(Value::Boolean(false)),
        _ => Err(wrong_arguments("contains_all(list, list)")),
    }
}

/// `.tags contains_any ["vip", "early"]`: at least one of them is.
fn list_contains_any(args: &[Value]) -> OQLResult<Value> {
    match args {
        [Value::List(held), Value::List(wanted)] => Ok(Value::Boolean(
            wanted.iter().any(|one| held.iter().any(|item| crate::value_semantics::equal(item, one))),
        )),
        [Value::Null, _] => Ok(Value::Boolean(false)),
        _ => Err(wrong_arguments("contains_any(list, list)")),
    }
}

fn as_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.to_string(),
        Value::Null => String::new(),
        other => other.to_string_repr(),
    }
}

/// `.tags.join(", ")`.
fn list_join(args: &[Value]) -> OQLResult<Value> {
    match args {
        [Value::List(items), Value::String(between)] => {
            Ok(Value::String(items.iter().map(as_text).collect::<Vec<_>>().join(between).into()))
        }
        [Value::List(items)] => Ok(Value::String(items.iter().map(as_text).collect::<String>().into())),
        [Value::Null, ..] => Ok(Value::Null),
        _ => Err(wrong_arguments("join(list, text between)")),
    }
}

/// A list or a text, back to front.
fn reverse(args: &[Value]) -> OQLResult<Value> {
    match args {
        [Value::List(items)] => Ok(Value::List(items.iter().rev().cloned().collect())),
        [Value::String(text)] => Ok(Value::String(text.chars().rev().collect::<String>().into())),
        [Value::Null] => Ok(Value::Null),
        _ => Err(wrong_arguments("reverse(list or text)")),
    }
}

/// Where something first is in a list or a text, counting from zero, or
/// null when it is not there.
fn index_of(args: &[Value]) -> OQLResult<Value> {
    match args {
        [Value::List(items), wanted] => Ok(items
            .iter()
            .position(|item| crate::value_semantics::equal(item, wanted))
            .map_or(Value::Null, |at| Value::Integer(at as i64))),
        [Value::String(text), Value::String(part)] => Ok(text
            .find(part.as_str())
            .map_or(Value::Null, |at| Value::Integer(text[..at].chars().count() as i64))),
        [Value::Null, _] => Ok(Value::Null),
        _ => Err(wrong_arguments("index_of(list, value) or index_of(text, part)")),
    }
}

/// `repeat("ab", 3)`.
fn string_repeat(args: &[Value]) -> OQLResult<Value> {
    match args {
        [Value::String(text), Value::Integer(times)] => {
            let times = (*times).clamp(0, 100_000) as usize;
            Ok(Value::String(text.repeat(times).into()))
        }
        [Value::Null, _] => Ok(Value::Null),
        _ => Err(wrong_arguments("repeat(text, how many times)")),
    }
}

/// Where a slice's bound falls in something `len` long: counted from the
/// end when negative, and kept inside it.
fn bound(at: &Value, len: usize, absent: usize) -> OQLResult<usize> {
    match at {
        Value::Null => Ok(absent),
        Value::Integer(at) if *at < 0 => Ok(len.saturating_sub(at.unsigned_abs() as usize)),
        Value::Integer(at) => Ok((*at as usize).min(len)),
        other => Err(OQLError::TypeError {
            expected: "a whole number".to_string(),
            actual: other.type_name().to_string(),
        }),
    }
}

/// `.tags[1:3]` and `slice(.tags, 1, 3)`: from the first place up to, and
/// not including, the second. Either may be left out, and a negative one
/// counts from the end.
fn slice(args: &[Value]) -> OQLResult<Value> {
    let (whole, from, to) = match args {
        [whole, from, to] => (whole, from, to),
        [whole, from] => (whole, from, &Value::Null),
        _ => return Err(wrong_arguments("slice(list or text, from, to)")),
    };
    match whole {
        Value::List(items) => {
            let (from, to) = (bound(from, items.len(), 0)?, bound(to, items.len(), items.len())?);
            Ok(Value::List(items.get(from..to.max(from)).unwrap_or_default().to_vec()))
        }
        Value::String(text) => {
            let characters: Vec<char> = text.chars().collect();
            let (from, to) = (
                bound(from, characters.len(), 0)?,
                bound(to, characters.len(), characters.len())?,
            );
            Ok(Value::String(characters.get(from..to.max(from)).unwrap_or_default().iter().collect::<String>().into()))
        }
        Value::Null => Ok(Value::Null),
        other => Err(OQLError::TypeError {
            expected: "a list or a text".to_string(),
            actual: other.type_name().to_string(),
        }),
    }
}

/// The names of an object's fields.
fn object_keys(args: &[Value]) -> OQLResult<Value> {
    match args {
        [Value::Object(fields)] => Ok(Value::List(fields.keys().cloned().map(|key| Value::String(key.into())).collect())),
        [Value::Null] => Ok(Value::Null),
        _ => Err(wrong_arguments("keys(object)")),
    }
}

/// A timestamp at the start of its year, month, week, day, hour or minute:
/// `.placed.truncate("month")`.
fn datetime_truncate(args: &[Value]) -> OQLResult<Value> {
    let (at, unit) = match args {
        [Value::DateTime(at), Value::String(unit)] => (*at, unit.as_str()),
        [Value::Null, _] => return Ok(Value::Null),
        _ => return Err(wrong_arguments("truncate(timestamp, \"year\" | \"month\" | \"week\" | \"day\" | \"hour\" | \"minute\")")),
    };
    let day = at.date_naive();
    let start = match unit {
        "year" => day.with_month(1).and_then(|day| day.with_day(1)).and_then(|day| day.and_hms_opt(0, 0, 0)),
        "month" => day.with_day(1).and_then(|day| day.and_hms_opt(0, 0, 0)),
        "week" => (day - Duration::days(i64::from(day.weekday().num_days_from_monday()))).and_hms_opt(0, 0, 0),
        "day" => day.and_hms_opt(0, 0, 0),
        "hour" => day.and_hms_opt(at.hour(), 0, 0),
        "minute" => day.and_hms_opt(at.hour(), at.minute(), 0),
        other => {
            return Err(OQLError::FunctionError {
                message: format!("truncate does not know the unit \"{other}\""),
            })
        }
    };
    Ok(start.map_or(Value::Null, |start| Value::DateTime(start.and_utc())))
}

/// The field a length of time is kept in: its seconds. A length of time is
/// an object with this one field, so that it can be added to a timestamp
/// and is what one timestamp less another gives.
pub const DURATION_SECONDS: &str = "$seconds";

/// A length of time of this many seconds.
pub fn duration(seconds: i64) -> Value {
    let mut fields = crate::document::Fields::default();
    fields.insert(DURATION_SECONDS.to_string(), Value::Integer(seconds));
    Value::Object(fields)
}

/// The seconds in a length of time, if the value is one.
pub fn duration_seconds_of(value: &Value) -> Option<i64> {
    match value {
        Value::Object(fields) if fields.len() == 1 => match fields.get(DURATION_SECONDS) {
            Some(Value::Integer(seconds)) => Some(*seconds),
            _ => None,
        },
        _ => None,
    }
}

fn duration_of(args: &[Value], name: &str, seconds_each: i64) -> OQLResult<Value> {
    match args {
        [Value::Integer(count)] => Ok(duration(count.saturating_mul(seconds_each))),
        [Value::Float(count)] => Ok(duration((count * seconds_each as f64) as i64)),
        [Value::Null] => Ok(Value::Null),
        _ => Err(wrong_arguments(&format!("{name}(how many)"))),
    }
}

/// `.joined + days(30)`.
fn duration_days(args: &[Value]) -> OQLResult<Value> {
    duration_of(args, "days", 86_400)
}

fn duration_weeks(args: &[Value]) -> OQLResult<Value> {
    duration_of(args, "weeks", 7 * 86_400)
}

fn duration_hours(args: &[Value]) -> OQLResult<Value> {
    duration_of(args, "hours", 3_600)
}

fn duration_minutes(args: &[Value]) -> OQLResult<Value> {
    duration_of(args, "minutes", 60)
}

fn duration_seconds(args: &[Value]) -> OQLResult<Value> {
    duration_of(args, "seconds", 1)
}

/// Whether a value counts as true where a yes or no is wanted: anything
/// but null and false. So `where { .email }` is the rows that have one.
fn truthy(args: &[Value]) -> OQLResult<Value> {
    match args {
        [value] => Ok(Value::Boolean(!matches!(value, Value::Null | Value::Boolean(false)))),
        _ => Err(wrong_arguments("truthy(value)")),
    }
}

/// A list with the element at one place changed: wholly, with no path, or
/// one field of it, by path. It is what `update { items[0].qty: 9 }` means.
fn list_set(args: &[Value]) -> OQLResult<Value> {
    let [Value::List(items), Value::Integer(at), Value::List(path), value] = args else {
        return Err(wrong_arguments("a list, a place in it, and a value"));
    };
    let place = if *at < 0 { items.len() as i64 + at } else { *at };
    if place < 0 || place as usize >= items.len() {
        return Err(OQLError::FunctionError {
            message: format!("the list has {} element(s), so there is none at [{at}]", items.len()),
        });
    }
    let mut items = items.clone();
    let mut target = &mut items[place as usize];
    for name in path {
        let Value::String(name) = name else {
            return Err(wrong_arguments("field names along the path"));
        };
        let Value::Object(fields) = target else {
            return Err(OQLError::FunctionError {
                message: format!("the element at [{at}] has no field '{name}': it is not an object"),
            });
        };
        target = fields.get_or_insert_with(name, || Value::Null);
    }
    *target = value.clone();
    Ok(Value::List(items))
}

fn duration_in(args: &[Value], name: &str, seconds_each: f64) -> OQLResult<Value> {
    match args {
        [Value::Null] => Ok(Value::Null),
        [length] => duration_seconds_of(length)
            .map(|seconds| Value::Float(seconds as f64 / seconds_each))
            .ok_or_else(|| wrong_arguments(&format!("{name}(a length of time)"))),
        _ => Err(wrong_arguments(&format!("{name}(a length of time)"))),
    }
}

/// `(now() - .joined).in_days()`: a length of time as a number of days.
fn duration_in_days(args: &[Value]) -> OQLResult<Value> {
    duration_in(args, "in_days", 86_400.0)
}

fn duration_in_hours(args: &[Value]) -> OQLResult<Value> {
    duration_in(args, "in_hours", 3_600.0)
}

fn duration_in_minutes(args: &[Value]) -> OQLResult<Value> {
    duration_in(args, "in_minutes", 60.0)
}

fn duration_in_seconds(args: &[Value]) -> OQLResult<Value> {
    duration_in(args, "in_seconds", 1.0)
}
