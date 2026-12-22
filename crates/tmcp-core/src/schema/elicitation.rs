//! Elicitation: the request params, the form schema, and the result.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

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

/// Parameters for a form-based elicitation request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElicitRequestFormParams {
    /// The elicitation mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<ElicitMode>,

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
    pub mode: ElicitMode,

    /// The message to present to the user explaining why the interaction is
    /// needed.
    pub message: String,

    /// The ID of the elicitation, which must be unique within the context of
    /// the server. Legacy revisions require it; modern revisions drop it.
    #[serde(rename = "elicitationId", skip_serializing_if = "Option::is_none")]
    pub elicitation_id: Option<String>,

    /// The URL that the user should navigate to.
    pub url: String,

    /// Request metadata reserved by the protocol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub _meta: Option<RequestMeta>,
}

/// The interaction mode of an elicitation request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ElicitMode {
    /// Collect structured input via a form.
    Form,
    /// Direct the user to a URL.
    Url,
}

/// The restricted JSON Schema describing requested form input.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElicitSchema {
    /// Optional JSON Schema dialect identifier.
    #[serde(rename = "$schema", skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// The schema type, always "object".
    #[serde(rename = "type")]
    pub schema_type: String,
    /// Property schemas for each requested field.
    pub properties: HashMap<String, PrimitiveSchemaDefinition>,
    /// Names of required properties.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required: Option<Vec<String>>,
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

/// The user's action in response to an elicitation request.
#[derive(Debug, Clone, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ElicitValue {
    /// A string value.
    String(String),
    /// A numeric value.
    Number(f64),
    /// A boolean value.
    Boolean(bool),
    /// A list of strings, from multi-select fields.
    StringArray(Vec<String>),
}

/// Restricted schema definitions that only allow primitive types.
#[derive(Debug, Clone, Serialize, Deserialize)]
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

/// Type tag for string schemas.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StringSchemaType {
    /// The "string" type.
    String,
}

/// Type tag for numeric schemas.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NumberSchemaType {
    /// The "number" type.
    Number,
    /// The "integer" type.
    Integer,
}

/// Type tag for boolean schemas.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BooleanSchemaType {
    /// The "boolean" type.
    Boolean,
}

/// Type tag for array schemas.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArraySchemaType {
    /// The "array" type.
    Array,
}

/// Schema for a string form field.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StringSchema {
    /// The schema type tag.
    #[serde(rename = "type")]
    pub schema_type: StringSchemaType,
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

/// Schema for a numeric form field.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NumberSchema {
    /// The schema type tag.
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
    pub minimum: Option<f64>,
    /// Maximum allowed value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maximum: Option<f64>,
    /// Default value for the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<f64>,
}

/// Schema for a boolean form field.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BooleanSchema {
    /// The schema type tag.
    #[serde(rename = "type")]
    pub schema_type: BooleanSchemaType,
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

/// One selectable option in a titled enum schema.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnumOption {
    /// The value submitted when this option is selected.
    #[serde(rename = "const")]
    pub value: String,
    /// Display title for the option.
    pub title: String,
}

/// Single-select enum schema whose options have no display titles.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UntitledSingleSelectEnumSchema {
    /// The schema type tag.
    #[serde(rename = "type")]
    pub schema_type: StringSchemaType,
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

/// Single-select enum schema whose options carry display titles.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TitledSingleSelectEnumSchema {
    /// The schema type tag.
    #[serde(rename = "type")]
    pub schema_type: StringSchemaType,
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

/// Schema for a single-select enum form field.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SingleSelectEnumSchema {
    /// Options without display titles.
    Untitled(UntitledSingleSelectEnumSchema),
    /// Options with display titles.
    Titled(TitledSingleSelectEnumSchema),
}

/// Item schema for a multi-select enum without display titles.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UntitledMultiSelectItems {
    /// The schema type tag.
    #[serde(rename = "type")]
    pub schema_type: StringSchemaType,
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
    pub schema_type: ArraySchemaType,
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

/// Multi-select enum schema whose options carry display titles.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TitledMultiSelectEnumSchema {
    /// The schema type tag.
    #[serde(rename = "type")]
    pub schema_type: ArraySchemaType,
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

/// Schema for a multi-select enum form field.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MultiSelectEnumSchema {
    /// Options without display titles.
    Untitled(UntitledMultiSelectEnumSchema),
    /// Options with display titles.
    Titled(TitledMultiSelectEnumSchema),
}

/// Deprecated enum schema using the legacy `enumNames` titling.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacyTitledEnumSchema {
    /// The schema type tag.
    #[serde(rename = "type")]
    pub schema_type: StringSchemaType,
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

/// Schema for an enumerated form field.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EnumSchema {
    /// Single-select enum.
    Single(SingleSelectEnumSchema),
    /// Multi-select enum.
    Multi(MultiSelectEnumSchema),
    /// Legacy `enumNames` titling.
    Legacy(LegacyTitledEnumSchema),
}
