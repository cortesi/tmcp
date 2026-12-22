//! Elicitation: the request params, the form schema, and the result.
//!
//! The fixed discriminators of the wire (`mode`, `type`) are private fields:
//! the constructors set them, and the decoder checks them.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Deserializer, Serialize, de::Error as DeError};
use serde_json::{Number, Value};

use super::RequestMeta;
use crate::macros::with_open_meta;

/// Parameters for an elicitation/create request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ElicitRequestParams {
    /// Form-based elicitation collecting structured user input.
    Form(ElicitRequestFormParams),
    /// URL-based elicitation directing the user to a web page.
    Url(ElicitRequestURLParams),
}

impl ElicitRequestParams {
    /// Ask the user to fill in the form that `schema` describes.
    pub fn form(message: impl Into<String>, schema: ElicitSchema) -> Self {
        Self::Form(ElicitRequestFormParams {
            mode: Some(FormMode::Form),
            message: message.into(),
            requested_schema: schema,
            _meta: None,
        })
    }

    /// Ask the user to open `url`.
    pub fn url(message: impl Into<String>, url: impl Into<String>) -> Self {
        Self::Url(ElicitRequestURLParams {
            mode: UrlMode::Url,
            message: message.into(),
            elicitation_id: None,
            url: url.into(),
            _meta: None,
        })
    }

    /// Set the ID of a URL elicitation, which revision 2025-11-25 requires
    /// and no other has. A form stays as it is.
    pub fn with_elicitation_id(mut self, id: impl Into<String>) -> Self {
        if let Self::Url(params) = &mut self {
            params.elicitation_id = Some(id.into());
        }
        self
    }
}

/// Parameters for a form-based elicitation request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElicitRequestFormParams {
    /// The elicitation mode. A peer may leave it out for a form.
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<FormMode>,

    /// The message to present to the user describing what information is being
    /// requested.
    pub message: String,

    /// A restricted subset of JSON Schema.
    #[serde(rename = "requestedSchema")]
    pub requested_schema: ElicitSchema,

    /// Request metadata reserved by the protocol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub _meta: Option<RequestMeta>,
}

/// Parameters for a URL-based elicitation request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElicitRequestURLParams {
    /// The elicitation mode.
    mode: UrlMode,

    /// The message to present to the user explaining why the interaction is
    /// needed.
    pub message: String,

    /// The ID of the elicitation, which must be unique within the context of
    /// the server. Only revision 2025-11-25 has it.
    #[serde(rename = "elicitationId", skip_serializing_if = "Option::is_none")]
    pub elicitation_id: Option<String>,

    /// The URL that the user should navigate to.
    pub url: String,

    /// Request metadata reserved by the protocol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub _meta: Option<RequestMeta>,
}

/// The `mode` of a form elicitation.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum FormMode {
    /// The only value.
    Form,
}

/// The `mode` of a URL elicitation.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum UrlMode {
    /// The only value.
    Url,
}

/// The `type` of a form schema.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ObjectType {
    /// The only value.
    #[default]
    Object,
}

/// The `type` of a string field.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum StringType {
    /// The only value.
    #[default]
    String,
}

/// The `type` of a boolean field.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum BooleanType {
    /// The only value.
    #[default]
    Boolean,
}

/// The `type` of a multi-select field.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ArrayType {
    /// The only value.
    #[default]
    Array,
}

/// The restricted JSON Schema describing requested form input: an object
/// whose properties are the fields of the form.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ElicitSchema {
    /// Optional JSON Schema dialect identifier.
    #[serde(rename = "$schema", skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// The schema type.
    #[serde(rename = "type")]
    schema_type: ObjectType,
    /// Property schemas for each requested field, by name. The order in which
    /// the server added them is not kept.
    pub properties: BTreeMap<String, PrimitiveSchemaDefinition>,
    /// Names of required properties.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required: Option<Vec<String>>,
}

impl ElicitSchema {
    /// Create the schema of a form without fields.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add the field `name`, which the user must fill in.
    pub fn with_required(
        mut self,
        name: impl Into<String>,
        field: impl Into<PrimitiveSchemaDefinition>,
    ) -> Self {
        let name = name.into();
        self.required.get_or_insert_default().push(name.clone());
        self.with_optional(name, field)
    }

    /// Add the field `name`, which the user may leave empty.
    pub fn with_optional(
        mut self,
        name: impl Into<String>,
        field: impl Into<PrimitiveSchemaDefinition>,
    ) -> Self {
        self.properties.insert(name.into(), field.into());
        self
    }
}

/// The client's response to an elicitation request.
#[with_open_meta]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElicitResult {
    /// The user action in response to the elicitation.
    pub action: ElicitAction,

    /// The submitted form data, only present when action is "accept".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<HashMap<String, ElicitValue>>,
}

impl ElicitResult {
    /// The user submitted the form with `content`, or agreed to open the URL
    /// when `content` is empty.
    pub fn accept(content: impl IntoIterator<Item = (String, ElicitValue)>) -> Self {
        let content: HashMap<_, _> = content.into_iter().collect();
        Self {
            content: (!content.is_empty()).then_some(content),
            ..Self::without_content(ElicitAction::Accept)
        }
    }

    /// The user explicitly declined.
    pub fn decline() -> Self {
        Self::without_content(ElicitAction::Decline)
    }

    /// The user dismissed the request without choosing.
    pub fn cancel() -> Self {
        Self::without_content(ElicitAction::Cancel)
    }

    /// Return a result with only an action.
    fn without_content(action: ElicitAction) -> Self {
        Self {
            action,
            content: None,
            _meta: None,
            _extra: Default::default(),
        }
    }
}

/// The user's action in response to an elicitation request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ElicitAction {
    /// The user submitted the form.
    Accept,
    /// The user explicitly declined.
    Decline,
    /// The user dismissed the request without choosing.
    Cancel,
}

/// A single value submitted in an elicitation form.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ElicitValue {
    /// A string value.
    String(String),
    /// A numeric value, as the client wrote it.
    Number(Number),
    /// A boolean value.
    Boolean(bool),
    /// A list of strings, from multi-select fields.
    StringArray(Vec<String>),
}

/// Convert a Rust value into the variant of [`ElicitValue`] that holds it.
macro_rules! value_conversion {
    ($($from:ty => $variant:ident),* $(,)?) => {
        $(impl From<$from> for ElicitValue {
            fn from(value: $from) -> Self {
                Self::$variant(value.into())
            }
        })*
    };
}

value_conversion! {
    &str => String,
    String => String,
    i64 => Number,
    bool => Boolean,
    Vec<String> => StringArray,
}

/// Restricted schema definitions that only allow primitive types.
///
/// Decoding ignores the keywords that a field schema does not have.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum PrimitiveSchemaDefinition {
    /// An enumerated choice schema.
    Enum(EnumSchema),
    /// A string schema.
    String(StringSchema),
    /// A number or integer schema.
    Number(NumberSchema),
    /// A boolean schema.
    Boolean(BooleanSchema),
}

impl<'de> Deserialize<'de> for PrimitiveSchemaDefinition {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let schema = Value::deserialize(deserializer)?;
        let has = |keyword: &str| schema.get(keyword).is_some();
        match schema["type"].as_str() {
            Some("string") if has("enumNames") => {
                LegacyTitledEnumSchema::deserialize(schema).map(Into::into)
            }
            Some("string") if has("enum") => {
                UntitledSingleSelectEnumSchema::deserialize(schema).map(Into::into)
            }
            Some("string") if has("oneOf") => {
                TitledSingleSelectEnumSchema::deserialize(schema).map(Into::into)
            }
            Some("string") => StringSchema::deserialize(schema).map(Into::into),
            Some("number" | "integer") => NumberSchema::deserialize(schema).map(Into::into),
            Some("boolean") => BooleanSchema::deserialize(schema).map(Into::into),
            Some("array") if schema["items"].get("anyOf").is_some() => {
                TitledMultiSelectEnumSchema::deserialize(schema).map(Into::into)
            }
            Some("array") => UntitledMultiSelectEnumSchema::deserialize(schema).map(Into::into),
            _ => Err(DeError::custom(
                "a form field has no type that a form allows",
            )),
        }
        .map_err(D::Error::custom)
    }
}

/// Schema for an enumerated form field.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum EnumSchema {
    /// Single-select enum.
    Single(SingleSelectEnumSchema),
    /// Multi-select enum.
    Multi(MultiSelectEnumSchema),
    /// Legacy `enumNames` titling.
    Legacy(LegacyTitledEnumSchema),
}

/// Schema for a single-select enum form field.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum SingleSelectEnumSchema {
    /// Options without display titles.
    Untitled(UntitledSingleSelectEnumSchema),
    /// Options with display titles.
    Titled(TitledSingleSelectEnumSchema),
}

/// Schema for a multi-select enum form field.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum MultiSelectEnumSchema {
    /// Options without display titles.
    Untitled(UntitledMultiSelectEnumSchema),
    /// Options with display titles.
    Titled(TitledMultiSelectEnumSchema),
}

/// Define the builders that every field schema has, with the type of its
/// default value and the function that stores it.
macro_rules! field_builders {
    ($default:ty) => {
        field_builders!($default, Some);
    };
    ($default:ty, $store:expr) => {
        /// Set the display title of the field.
        pub fn with_title(mut self, title: impl Into<String>) -> Self {
            self.title = Some(title.into());
            self
        }

        /// Set the description of the field.
        pub fn with_description(mut self, description: impl Into<String>) -> Self {
            self.description = Some(description.into());
            self
        }

        /// Set the value of the field before the user changes it.
        pub fn with_default(mut self, default: impl Into<$default>) -> Self {
            self.default = $store(default.into());
            self
        }
    };
}

/// Define the builders of the number of selections of a multi-select field.
macro_rules! selection_builders {
    () => {
        /// Set the smallest number of selections.
        pub fn with_min_items(mut self, min_items: u32) -> Self {
            self.min_items = Some(min_items);
            self
        }

        /// Set the largest number of selections.
        pub fn with_max_items(mut self, max_items: u32) -> Self {
            self.max_items = Some(max_items);
            self
        }
    };
}

/// Convert a field schema into the variant of [`PrimitiveSchemaDefinition`]
/// that holds it.
macro_rules! field_conversion {
    ($($schema:ty => $wrap:expr),* $(,)?) => {
        $(impl From<$schema> for PrimitiveSchemaDefinition {
            fn from(schema: $schema) -> Self {
                $wrap(schema)
            }
        })*
    };
}

field_conversion! {
    StringSchema => Self::String,
    NumberSchema => Self::Number,
    BooleanSchema => Self::Boolean,
    UntitledSingleSelectEnumSchema =>
        |schema| Self::Enum(EnumSchema::Single(SingleSelectEnumSchema::Untitled(schema))),
    TitledSingleSelectEnumSchema =>
        |schema| Self::Enum(EnumSchema::Single(SingleSelectEnumSchema::Titled(schema))),
    UntitledMultiSelectEnumSchema =>
        |schema| Self::Enum(EnumSchema::Multi(MultiSelectEnumSchema::Untitled(schema))),
    TitledMultiSelectEnumSchema =>
        |schema| Self::Enum(EnumSchema::Multi(MultiSelectEnumSchema::Titled(schema))),
    LegacyTitledEnumSchema => |schema| Self::Enum(EnumSchema::Legacy(schema)),
}

/// Schema for a string form field.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StringSchema {
    /// The schema type tag.
    #[serde(rename = "type")]
    schema_type: StringType,
    /// Display title for the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Description of the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Minimum string length.
    #[serde(rename = "minLength", skip_serializing_if = "Option::is_none")]
    pub min_length: Option<u32>,
    /// Maximum string length.
    #[serde(rename = "maxLength", skip_serializing_if = "Option::is_none")]
    pub max_length: Option<u32>,
    /// Expected string format.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<StringFormat>,
    /// Default value for the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

impl StringSchema {
    /// Create the schema of a text field.
    pub fn new() -> Self {
        Self::default()
    }

    field_builders!(String);

    /// Set the smallest length of the text.
    pub fn with_min_length(mut self, min_length: u32) -> Self {
        self.min_length = Some(min_length);
        self
    }

    /// Set the largest length of the text.
    pub fn with_max_length(mut self, max_length: u32) -> Self {
        self.max_length = Some(max_length);
        self
    }

    /// Set the format of the text.
    pub fn with_format(mut self, format: StringFormat) -> Self {
        self.format = Some(format);
        self
    }
}

/// Expected format of a string form field.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StringFormat {
    /// An email address.
    Email,
    /// A URI.
    Uri,
    /// A calendar date.
    Date,
    /// A date and time.
    DateTime,
}

/// Type tag for numeric schemas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NumberSchemaType {
    /// The "number" type.
    Number,
    /// The "integer" type.
    Integer,
}

/// Return the JSON number of `value`: an integer when it is whole, so that the
/// bounds and the default of an integer field are integers on the wire. An
/// infinity bounds nothing, and has no number.
fn number(value: f64) -> Option<Number> {
    /// The largest range in which `f64` has every integer.
    const EXACT: f64 = (1_i64 << 53) as f64;
    if value.fract() == 0.0 && value.abs() <= EXACT {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "a whole number in the exact range"
        )]
        let whole = value as i64;
        Some(whole.into())
    } else {
        Number::from_f64(value)
    }
}

/// Schema for a numeric form field.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NumberSchema {
    /// Whether the field takes any number or only integers.
    #[serde(rename = "type")]
    pub schema_type: NumberSchemaType,
    /// Display title for the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Description of the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Minimum allowed value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum: Option<Number>,
    /// Maximum allowed value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maximum: Option<Number>,
    /// Default value for the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<Number>,
}

impl NumberSchema {
    /// Create the schema of a field for a number.
    pub fn new() -> Self {
        Self::of_type(NumberSchemaType::Number)
    }

    /// Create the schema of a field for an integer.
    pub fn integer() -> Self {
        Self::of_type(NumberSchemaType::Integer)
    }

    field_builders!(f64, number);

    /// Set the smallest value.
    pub fn with_minimum(mut self, minimum: impl Into<f64>) -> Self {
        self.minimum = number(minimum.into());
        self
    }

    /// Set the largest value.
    pub fn with_maximum(mut self, maximum: impl Into<f64>) -> Self {
        self.maximum = number(maximum.into());
        self
    }

    /// Create the schema of a numeric field of `schema_type`.
    fn of_type(schema_type: NumberSchemaType) -> Self {
        Self {
            schema_type,
            title: None,
            description: None,
            minimum: None,
            maximum: None,
            default: None,
        }
    }
}

impl Default for NumberSchema {
    fn default() -> Self {
        Self::new()
    }
}

/// Schema for a boolean form field.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BooleanSchema {
    /// The schema type tag.
    #[serde(rename = "type")]
    schema_type: BooleanType,
    /// Display title for the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Description of the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Default value for the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<bool>,
}

impl BooleanSchema {
    /// Create the schema of a yes-or-no field.
    pub fn new() -> Self {
        Self::default()
    }

    field_builders!(bool);
}

/// One selectable option in a titled enum schema.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnumOption {
    /// The value submitted when this option is selected.
    #[serde(rename = "const")]
    pub value: String,
    /// Display title for the option.
    pub title: String,
}

impl EnumOption {
    /// Create an option that submits `value` and shows `title`.
    pub fn new(value: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            title: title.into(),
        }
    }
}

/// Collect strings from any string type.
fn strings(values: impl IntoIterator<Item = impl Into<String>>) -> Vec<String> {
    values.into_iter().map(Into::into).collect()
}

/// Single-select enum schema whose options have no display titles.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UntitledSingleSelectEnumSchema {
    /// The schema type tag.
    #[serde(rename = "type")]
    schema_type: StringType,
    /// Display title for the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Description of the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Allowed values.
    #[serde(rename = "enum")]
    pub values: Vec<String>,
    /// Default value for the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

impl UntitledSingleSelectEnumSchema {
    /// Create the schema of a field for one of `values`.
    pub fn new(values: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            schema_type: StringType::String,
            title: None,
            description: None,
            values: strings(values),
            default: None,
        }
    }

    field_builders!(String);
}

/// Single-select enum schema whose options carry display titles.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TitledSingleSelectEnumSchema {
    /// The schema type tag.
    #[serde(rename = "type")]
    schema_type: StringType,
    /// Display title for the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Description of the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Selectable options with display titles.
    #[serde(rename = "oneOf")]
    pub options: Vec<EnumOption>,
    /// Default value for the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

impl TitledSingleSelectEnumSchema {
    /// Create the schema of a field for one of `options`.
    pub fn new(options: impl IntoIterator<Item = EnumOption>) -> Self {
        Self {
            schema_type: StringType::String,
            title: None,
            description: None,
            options: options.into_iter().collect(),
            default: None,
        }
    }

    field_builders!(String);
}

/// Item schema for a multi-select enum without display titles.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UntitledMultiSelectItems {
    /// The schema type tag.
    #[serde(rename = "type")]
    schema_type: StringType,
    /// Allowed values.
    #[serde(rename = "enum")]
    pub values: Vec<String>,
}

/// Item schema for a multi-select enum with display titles.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TitledMultiSelectItems {
    /// Selectable options with display titles.
    #[serde(rename = "anyOf")]
    pub options: Vec<EnumOption>,
}

/// Multi-select enum schema whose options have no display titles.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UntitledMultiSelectEnumSchema {
    /// The schema type tag.
    #[serde(rename = "type")]
    schema_type: ArrayType,
    /// Display title for the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Description of the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Minimum number of selections.
    #[serde(rename = "minItems", skip_serializing_if = "Option::is_none")]
    pub min_items: Option<u32>,
    /// Maximum number of selections.
    #[serde(rename = "maxItems", skip_serializing_if = "Option::is_none")]
    pub max_items: Option<u32>,
    /// Schema for the selectable items.
    pub items: UntitledMultiSelectItems,
    /// Default selections for the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<Vec<String>>,
}

impl UntitledMultiSelectEnumSchema {
    /// Create the schema of a field for any number of `values`.
    pub fn new(values: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            schema_type: ArrayType::Array,
            title: None,
            description: None,
            min_items: None,
            max_items: None,
            items: UntitledMultiSelectItems {
                schema_type: StringType::String,
                values: strings(values),
            },
            default: None,
        }
    }

    field_builders!(Vec<String>);
    selection_builders!();
}

/// Multi-select enum schema whose options carry display titles.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TitledMultiSelectEnumSchema {
    /// The schema type tag.
    #[serde(rename = "type")]
    schema_type: ArrayType,
    /// Display title for the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Description of the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Minimum number of selections.
    #[serde(rename = "minItems", skip_serializing_if = "Option::is_none")]
    pub min_items: Option<u32>,
    /// Maximum number of selections.
    #[serde(rename = "maxItems", skip_serializing_if = "Option::is_none")]
    pub max_items: Option<u32>,
    /// Schema for the selectable items.
    pub items: TitledMultiSelectItems,
    /// Default selections for the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<Vec<String>>,
}

impl TitledMultiSelectEnumSchema {
    /// Create the schema of a field for any number of `options`.
    pub fn new(options: impl IntoIterator<Item = EnumOption>) -> Self {
        Self {
            schema_type: ArrayType::Array,
            title: None,
            description: None,
            min_items: None,
            max_items: None,
            items: TitledMultiSelectItems {
                options: options.into_iter().collect(),
            },
            default: None,
        }
    }

    field_builders!(Vec<String>);
    selection_builders!();
}

/// Deprecated enum schema using the legacy `enumNames` titling, the only
/// titled enum that revision 2025-06-18 has.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacyTitledEnumSchema {
    /// The schema type tag.
    #[serde(rename = "type")]
    schema_type: StringType,
    /// Display title for the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Description of the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Allowed values.
    #[serde(rename = "enum")]
    pub values: Vec<String>,
    /// Display titles parallel to `values`.
    #[serde(rename = "enumNames", skip_serializing_if = "Option::is_none")]
    pub enum_names: Option<Vec<String>>,
    /// Default value for the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

impl LegacyTitledEnumSchema {
    /// Create the schema of a field for one of `options`.
    pub fn new(options: impl IntoIterator<Item = EnumOption>) -> Self {
        let (values, names) = options
            .into_iter()
            .map(|option| (option.value, option.title))
            .unzip();
        Self {
            schema_type: StringType::String,
            title: None,
            description: None,
            values,
            enum_names: Some(names),
            default: None,
        }
    }

    field_builders!(String);
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_form_writes_its_discriminators() {
        let schema = ElicitSchema::new()
            .with_required("ok", BooleanSchema::new().with_title("Go on?"))
            .with_optional(
                "count",
                NumberSchema::integer().with_minimum(1).with_default(2),
            );
        let wire = json!({
            "mode": "form",
            "message": "ok?",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "ok": {"type": "boolean", "title": "Go on?"},
                    "count": {"type": "integer", "minimum": 1, "default": 2}
                },
                "required": ["ok"]
            }
        });
        let params = ElicitRequestParams::form("ok?", schema);
        assert_eq!(serde_json::to_value(&params).unwrap(), wire);
        let back: ElicitRequestParams = serde_json::from_value(wire).unwrap();
        assert!(matches!(back, ElicitRequestParams::Form(_)));
    }

    #[test]
    fn a_url_request_carries_an_id_only_when_set() {
        let params = ElicitRequestParams::url("sign in", "https://example.com");
        let wire = json!({"mode": "url", "message": "sign in", "url": "https://example.com"});
        assert_eq!(serde_json::to_value(&params).unwrap(), wire);
        let params = serde_json::to_value(params.with_elicitation_id("e1")).unwrap();
        assert_eq!(params["elicitationId"], "e1");
        assert!(matches!(
            serde_json::from_value(params).unwrap(),
            ElicitRequestParams::Url(_)
        ));
    }

    #[test]
    fn a_wrong_discriminator_does_not_decode() {
        let form = |mode: &str, root: &str| {
            json!({
                "mode": mode,
                "message": "m",
                "requestedSchema": {"type": root, "properties": {}}
            })
        };
        assert!(serde_json::from_value::<ElicitRequestParams>(form("form", "object")).is_ok());
        assert!(serde_json::from_value::<ElicitRequestParams>(form("url", "object")).is_err());
        assert!(serde_json::from_value::<ElicitRequestParams>(form("form", "string")).is_err());
    }

    #[test]
    fn every_field_kind_round_trips() {
        let options = || {
            [
                EnumOption::new("a", "First"),
                EnumOption::new("b", "Second"),
            ]
        };
        let fields: [(PrimitiveSchemaDefinition, _); 7] = [
            (
                StringSchema::new()
                    .with_format(StringFormat::Email)
                    .with_min_length(3)
                    .with_max_length(9)
                    .into(),
                json!({"type": "string", "format": "email", "minLength": 3, "maxLength": 9}),
            ),
            (
                NumberSchema::new().with_maximum(1.5).into(),
                json!({"type": "number", "maximum": 1.5}),
            ),
            (
                UntitledSingleSelectEnumSchema::new(["a", "b"])
                    .with_default("a")
                    .into(),
                json!({"type": "string", "enum": ["a", "b"], "default": "a"}),
            ),
            (
                TitledSingleSelectEnumSchema::new(options())
                    .with_description("d")
                    .into(),
                json!({
                    "type": "string",
                    "description": "d",
                    "oneOf": [{"const": "a", "title": "First"}, {"const": "b", "title": "Second"}]
                }),
            ),
            (
                UntitledMultiSelectEnumSchema::new(["a", "b"])
                    .with_min_items(1)
                    .into(),
                json!({
                    "type": "array",
                    "minItems": 1,
                    "items": {"type": "string", "enum": ["a", "b"]}
                }),
            ),
            (
                TitledMultiSelectEnumSchema::new(options())
                    .with_max_items(1)
                    .into(),
                json!({
                    "type": "array",
                    "maxItems": 1,
                    "items": {
                        "anyOf": [{"const": "a", "title": "First"}, {"const": "b", "title": "Second"}]
                    }
                }),
            ),
            (
                LegacyTitledEnumSchema::new(options()).into(),
                json!({"type": "string", "enum": ["a", "b"], "enumNames": ["First", "Second"]}),
            ),
        ];
        for (field, wire) in fields {
            assert_eq!(serde_json::to_value(&field).unwrap(), wire);
            let back: PrimitiveSchemaDefinition = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(&back).unwrap(), wire);
        }
    }

    #[test]
    fn unknown_keywords_do_not_change_the_kind_of_a_field() {
        for (mut field, extra) in [
            (json!({"type": "string", "minLength": 1}), "pattern"),
            (json!({"type": "integer", "minimum": 1}), "multipleOf"),
            (json!({"type": "boolean"}), "x-vendor"),
            (json!({"type": "string", "enum": ["a"]}), "x-vendor"),
            (
                json!({"type": "string", "oneOf": [{"const": "a", "title": "A"}]}),
                "x-vendor",
            ),
            (
                json!({"type": "string", "enum": ["a"], "enumNames": ["A"]}),
                "x-vendor",
            ),
            (
                json!({"type": "array", "items": {"type": "string", "enum": ["a"]}}),
                "uniqueItems",
            ),
        ] {
            let plain = field.clone();
            field[extra] = json!("^a");
            let decoded: PrimitiveSchemaDefinition =
                serde_json::from_value(field).unwrap_or_else(|error| panic!("{plain}: {error}"));
            assert_eq!(serde_json::to_value(decoded).unwrap(), plain);
        }
        for invalid in [
            json!({"type": "object"}),
            json!({"type": "string", "enum": [1]}),
        ] {
            assert!(serde_json::from_value::<PrimitiveSchemaDefinition>(invalid).is_err());
        }
    }

    #[test]
    fn numbers_keep_their_wire_form() {
        let wire = json!({
            "action": "accept",
            "content": {"age": 5, "big": 9_007_199_254_740_993_i64, "ratio": 0.5}
        });
        let result: ElicitResult = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(
            serde_json::to_string(&result.content.as_ref().unwrap()["age"]).unwrap(),
            "5"
        );
        assert_eq!(serde_json::to_value(result).unwrap(), wire);

        let wire = json!({"type": "integer", "default": 2, "maximum": 9_007_199_254_740_993_i64});
        let schema: NumberSchema = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(schema).unwrap(), wire);
        let unbounded = NumberSchema::new().with_maximum(f64::INFINITY);
        assert_eq!(
            serde_json::to_value(unbounded).unwrap(),
            json!({"type": "number"})
        );
    }

    #[test]
    fn results_carry_content_only_when_accepted() {
        let accepted = ElicitResult::accept([
            ("ok".to_owned(), true.into()),
            ("name".to_owned(), "a".into()),
        ]);
        assert_eq!(
            serde_json::to_value(&accepted).unwrap(),
            json!({"action": "accept", "content": {"ok": true, "name": "a"}})
        );
        assert_eq!(
            serde_json::to_value(ElicitResult::decline()).unwrap(),
            json!({"action": "decline"})
        );
        assert_eq!(
            serde_json::to_value(ElicitResult::cancel()).unwrap(),
            json!({"action": "cancel"})
        );
    }
}
