use std::{borrow::Cow, collections::HashMap, fmt::Display, mem, sync::Arc};

use schemars::generate::SchemaSettings;
use serde::{
    Deserialize, Serialize,
    de::{DeserializeOwned, Error as DeError},
};
use serde_json::{Value, json};
use thiserror::Error;

use super::*;
use crate::macros::{with_basename, with_meta, with_open_meta};

/// The server's response to a tools/list request from the client.
#[with_open_meta]
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ListToolsResult {
    /// Tool entries returned by the server.
    pub tools: Vec<Tool>,
    #[serde(rename = "nextCursor", skip_serializing_if = "Option::is_none")]
    /// Cursor for the next page of results.
    pub next_cursor: Option<Cursor>,
    /// How long the client may treat the result as fresh, in milliseconds.
    #[serde(rename = "ttlMs", skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
    /// Who may cache the result.
    #[serde(rename = "cacheScope", skip_serializing_if = "Option::is_none")]
    pub cache_scope: Option<CacheScope>,
}

impl ListToolsResult {
    /// Create an empty tools list result.
    pub fn new() -> Self {
        Self {
            tools: Vec::new(),
            next_cursor: None,
            ttl_ms: None,
            cache_scope: None,
            _meta: None,
            _extra: Default::default(),
        }
    }

    /// Add a single tool to the result.
    pub fn with_tool(mut self, tool: Tool) -> Self {
        self.tools.push(tool);
        self
    }

    /// Add multiple tools to the result.
    pub fn with_tools(mut self, tools: impl IntoIterator<Item = Tool>) -> Self {
        self.tools.extend(tools);
        self
    }

    /// Set the pagination cursor for the next page.
    pub fn with_cursor(mut self, cursor: impl Into<Cursor>) -> Self {
        self.next_cursor = Some(cursor.into());
        self
    }
    /// Set the cache hints of the result: freshness in milliseconds, and who
    /// may cache it.
    pub fn with_cache(mut self, ttl_ms: u64, scope: CacheScope) -> Self {
        self.ttl_ms = Some(ttl_ms);
        self.cache_scope = Some(scope);
        self
    }
}

/// The server's response to a tool call.
#[with_open_meta]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallToolResult {
    /// Content returned by the tool call.
    #[serde(default)]
    pub content: Vec<ContentBlock>,
    #[serde(rename = "isError", skip_serializing_if = "Option::is_none")]
    /// Whether the tool call resulted in an error.
    pub is_error: Option<bool>,
    #[serde(rename = "structuredContent", skip_serializing_if = "Option::is_none")]
    /// Structured payload returned by the tool, if any.
    pub structured_content: Option<Value>,
}

/// Strategy for extracting the semantic value from a tool result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolResultMode {
    /// Prefer structured content and otherwise preserve the natural content
    /// shape.
    Auto,
    /// Require structured content.
    Structured,
    /// Prefer structured content and otherwise parse exactly one text block as
    /// JSON.
    StructuredOrJsonText,
    /// Prefer structured content and otherwise parse the first text block as
    /// JSON.
    StructuredOrFirstJsonText,
    /// Prefer structured content, one text block, or the complete content
    /// sequence.
    StructuredOrText,
    /// Parse exactly one text block as JSON.
    JsonText,
    /// Parse the first text block as JSON.
    FirstJsonText,
    /// Require exactly one text block and return it as a JSON string.
    Text,
    /// Return the complete content sequence.
    Content,
}

/// Semantic value extracted from a tool result.
#[derive(Debug)]
pub enum ExtractedToolResult<'a> {
    /// A structured, parsed, or synthesized JSON value.
    Json(Cow<'a, Value>),
    /// The single non-text block produced by automatic extraction.
    ContentBlock(&'a ContentBlock),
    /// The complete content sequence.
    Content(&'a [ContentBlock]),
}

/// Failure to extract the requested semantic shape from a tool result.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ToolResultExtractError {
    /// Structured content was required but absent.
    #[error("tool result did not include structured content")]
    MissingStructuredContent,
    /// Text content was required but absent.
    #[error("tool result did not include text content")]
    MissingTextContent,
    /// A mode required exactly one content block.
    #[error(
        "tool result contained {content_count} content blocks; expected exactly one text block"
    )]
    ExpectedSingleTextContent {
        /// Number of content blocks in the result.
        content_count: usize,
    },
    /// A mode required text but found another content type.
    #[error("tool result content block was not text")]
    ExpectedTextContent,
    /// A text block was not valid JSON.
    #[error("tool result text was not valid JSON: {message}")]
    InvalidJsonText {
        /// Parser diagnostic.
        message: String,
    },
}

/// Failure to extract and deserialize a typed tool result.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ToolResultDecodeError {
    /// Semantic extraction failed.
    #[error(transparent)]
    Extract(#[from] ToolResultExtractError),
    /// The selected mode produced protocol content rather than JSON.
    #[error("tool result mode produced protocol content rather than JSON")]
    UnexpectedContent,
    /// The extracted JSON value did not match the requested Rust type.
    #[error("tool result JSON could not be deserialized: {message}")]
    Deserialize {
        /// Deserializer diagnostic.
        message: String,
    },
}

/// A prepared tool-result extraction and validation contract.
#[derive(Clone)]
pub struct PreparedToolResultContract {
    /// Extraction mode supplied by the consumer.
    mode: ToolResultMode,
    /// Original output schema used by schema-guided consumers.
    output_schema: Option<Value>,
    /// Validator or compilation error prepared from the output schema.
    prepared_schema: Option<Result<ToolSchemaValidator, ToolSchemaCompileError>>,
}

/// Failure to apply a prepared tool-result contract.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PreparedToolResultError {
    /// The output schema could not be compiled.
    #[error(transparent)]
    SchemaCompile(#[from] ToolSchemaCompileError),
    /// The tool result could not be extracted in the selected mode.
    #[error(transparent)]
    Extract(#[from] ToolResultExtractError),
    /// The extracted JSON value did not match the output schema.
    #[error(transparent)]
    SchemaValidation(#[from] ToolSchemaValidationError),
}

impl PreparedToolResultContract {
    /// Prepare result extraction and compile the optional output schema.
    pub fn new(mode: ToolResultMode, output_schema: Option<Value>) -> Self {
        let prepared_schema = output_schema
            .as_ref()
            .map(|schema| ToolSchema(schema.clone()).compile());
        Self {
            mode,
            output_schema,
            prepared_schema,
        }
    }

    /// Borrow the original output schema.
    pub fn output_schema(&self) -> Option<&Value> {
        self.output_schema.as_ref()
    }

    /// Extract a tool result and validate JSON output when required.
    ///
    /// `Text` and `Content` never apply the output schema. Protocol `isError`
    /// state remains the caller's responsibility.
    pub fn extract<'a>(
        &self,
        result: &'a CallToolResult,
    ) -> Result<ExtractedToolResult<'a>, PreparedToolResultError> {
        let mode = if self.mode == ToolResultMode::Auto && self.output_schema.is_some() {
            ToolResultMode::StructuredOrJsonText
        } else {
            self.mode
        };

        if matches!(mode, ToolResultMode::Text | ToolResultMode::Content) {
            return result.extract(mode).map_err(Into::into);
        }

        let validator = match self.prepared_schema.as_ref() {
            Some(Ok(validator)) => Some(validator),
            Some(Err(error)) => return Err(error.clone().into()),
            None => None,
        };
        let extracted = result.extract(mode)?;
        if let (Some(validator), ExtractedToolResult::Json(value)) = (validator, &extracted) {
            validator.validate(value.as_ref())?;
        }
        Ok(extracted)
    }
}

impl CallToolResult {
    /// Create an empty tool result.
    pub fn new() -> Self {
        Self {
            content: Vec::new(),
            is_error: None,
            structured_content: None,
            _meta: None,
            _extra: Default::default(),
        }
    }

    /// Create a tool result with structured content.
    pub fn structured(content: impl Serialize) -> Result<Self, serde_json::Error> {
        Ok(Self::new().with_structured_content(serde_json::to_value(content)?))
    }

    /// Create a tool error result with a structured error payload.
    ///
    /// `code` is a static identifier such as
    /// [`crate::TOOL_ERROR_INVALID_INPUT`], matching the
    /// [`crate::ToolError`] code convention.
    pub fn error(code: &'static str, message: impl Into<String>) -> Self {
        let message = message.into();
        // Clients that read only text content still see why the call failed.
        Self::new()
            .with_is_error(true)
            .with_text_content(message.clone())
            .with_structured_content(json!({
                "code": code,
                "message": message,
            }))
    }

    /// Append a content item to the result.
    pub fn with_content(mut self, content: ContentBlock) -> Self {
        self.content.push(content);
        self
    }

    /// Append a text content item to the result.
    pub fn with_text_content(mut self, text: impl Into<String>) -> Self {
        self.content.push(ContentBlock::Text(TextContent {
            text: text.into(),
            annotations: None,
            _meta: None,
        }));
        self
    }

    /// Serialize data to JSON and append it as a text content item.
    pub fn with_json_text(self, data: impl Serialize) -> Result<Self, serde_json::Error> {
        let text = serde_json::to_string(&data)?;
        Ok(self.with_text_content(text))
    }

    /// Set whether this result represents an error.
    ///
    /// Tool results are successful by default (when `is_error` is `None`),
    /// so this method only needs to be called when the tool execution failed
    /// but you still want to return content describing the failure.
    pub fn with_is_error(mut self, is_error: bool) -> Self {
        self.is_error = Some(is_error);
        self
    }

    /// Return whether this result represents an MCP tool error.
    pub fn is_error(&self) -> bool {
        self.is_error.unwrap_or(false)
    }

    /// Attach structured content to the result.
    pub fn with_structured_content(mut self, content: Value) -> Self {
        self.structured_content = Some(content);
        self
    }

    /// Get the first text content block, if any.
    ///
    /// This is a convenience method for the common pattern of extracting
    /// a single text response from a tool call.
    pub fn text(&self) -> Option<&str> {
        self.content.iter().find_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
    }

    /// Get all text content concatenated together.
    ///
    /// Multiple text blocks are joined with newlines. Returns an empty
    /// string if there are no text content blocks.
    pub fn all_text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Parse the first text content block as JSON.
    ///
    /// This is useful when tools return structured JSON data in their
    /// text response.
    ///
    /// # Errors
    ///
    /// Returns an error if there is no text content or if JSON parsing fails.
    pub fn json<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        let text = self
            .text()
            .ok_or_else(|| DeError::custom("no text content in tool result"))?;
        serde_json::from_str(text)
    }

    /// Deserialize the structured content into a typed value.
    ///
    /// # Errors
    ///
    /// Returns an error if there is no structured content or deserialization
    /// fails.
    pub fn structured_as<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        let value = self
            .structured_content
            .as_ref()
            .ok_or_else(|| DeError::custom("no structured content in tool result"))?;
        serde_json::from_value(value.clone())
    }

    /// Borrow structured content, if present.
    pub fn structured_content(&self) -> Option<&Value> {
        self.structured_content.as_ref()
    }

    /// Return a human-oriented error message for an error result.
    pub fn error_message(&self) -> Option<String> {
        if !self.is_error() {
            return None;
        }
        if let Some(message) = self
            .structured_content
            .as_ref()
            .and_then(|content| content.get("message"))
            .and_then(Value::as_str)
        {
            return Some(message.to_owned());
        }
        if !self.content.is_empty() {
            return Some(self.all_text());
        }
        Some("tool returned an error".to_owned())
    }

    /// Extract the semantic result shape selected by `mode`.
    ///
    /// Protocol-level `isError` state is deliberately left to the caller.
    pub fn extract(
        &self,
        mode: ToolResultMode,
    ) -> Result<ExtractedToolResult<'_>, ToolResultExtractError> {
        match mode {
            ToolResultMode::Auto => self.extract_auto(),
            ToolResultMode::Structured => self.extract_structured(),
            ToolResultMode::StructuredOrJsonText => self
                .extract_structured()
                .or_else(|_| self.extract_json_text()),
            ToolResultMode::StructuredOrFirstJsonText => self
                .extract_structured()
                .or_else(|_| self.extract_first_json_text()),
            ToolResultMode::StructuredOrText => {
                if self.structured_content.is_some() {
                    self.extract_structured()
                } else if let [ContentBlock::Text(text)] = self.content.as_slice() {
                    Ok(ExtractedToolResult::Json(Cow::Owned(Value::String(
                        text.text.clone(),
                    ))))
                } else {
                    Ok(ExtractedToolResult::Content(&self.content))
                }
            }
            ToolResultMode::JsonText => self.extract_json_text(),
            ToolResultMode::FirstJsonText => self.extract_first_json_text(),
            ToolResultMode::Text => {
                let text = self.single_text()?;
                Ok(ExtractedToolResult::Json(Cow::Owned(Value::String(
                    text.to_owned(),
                ))))
            }
            ToolResultMode::Content => Ok(ExtractedToolResult::Content(&self.content)),
        }
    }

    /// Extract JSON and deserialize it into an owned Rust value.
    pub fn extract_as<T: DeserializeOwned>(
        &self,
        mode: ToolResultMode,
    ) -> Result<T, ToolResultDecodeError> {
        let ExtractedToolResult::Json(value) = self.extract(mode)? else {
            return Err(ToolResultDecodeError::UnexpectedContent);
        };
        T::deserialize(value.as_ref()).map_err(|error| ToolResultDecodeError::Deserialize {
            message: error.to_string(),
        })
    }

    /// Extract structured content.
    fn extract_structured(&self) -> Result<ExtractedToolResult<'_>, ToolResultExtractError> {
        self.structured_content
            .as_ref()
            .map(|value| ExtractedToolResult::Json(Cow::Borrowed(value)))
            .ok_or(ToolResultExtractError::MissingStructuredContent)
    }

    /// Extract exactly one text block and parse it as JSON.
    fn extract_json_text(&self) -> Result<ExtractedToolResult<'_>, ToolResultExtractError> {
        parse_json_text(self.single_text()?)
    }

    /// Extract the first text block and parse it as JSON.
    fn extract_first_json_text(&self) -> Result<ExtractedToolResult<'_>, ToolResultExtractError> {
        let text = self
            .content
            .iter()
            .find_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .ok_or(ToolResultExtractError::MissingTextContent)?;
        parse_json_text(text)
    }

    /// Extract the natural automatic result shape.
    fn extract_auto(&self) -> Result<ExtractedToolResult<'_>, ToolResultExtractError> {
        if self.structured_content.is_some() {
            return self.extract_structured();
        }
        match self.content.as_slice() {
            [] => Ok(ExtractedToolResult::Json(Cow::Owned(Value::Null))),
            [ContentBlock::Text(text)] => match serde_json::from_str(&text.text) {
                Ok(value) => Ok(ExtractedToolResult::Json(Cow::Owned(value))),
                Err(_) => Ok(ExtractedToolResult::Json(Cow::Owned(Value::String(
                    text.text.clone(),
                )))),
            },
            [block] => Ok(ExtractedToolResult::ContentBlock(block)),
            blocks => Ok(ExtractedToolResult::Content(blocks)),
        }
    }

    /// Require exactly one text content block.
    fn single_text(&self) -> Result<&str, ToolResultExtractError> {
        match self.content.as_slice() {
            [] => Err(ToolResultExtractError::MissingTextContent),
            [ContentBlock::Text(text)] => Ok(&text.text),
            [_] => Err(ToolResultExtractError::ExpectedTextContent),
            blocks => Err(ToolResultExtractError::ExpectedSingleTextContent {
                content_count: blocks.len(),
            }),
        }
    }
}

/// Parse one text block into an owned JSON result.
fn parse_json_text(text: &str) -> Result<ExtractedToolResult<'static>, ToolResultExtractError> {
    serde_json::from_str(text)
        .map(|value| ExtractedToolResult::Json(Cow::Owned(value)))
        .map_err(|error| ToolResultExtractError::InvalidJsonText {
            message: error.to_string(),
        })
}

/// Convert a response type into a tool result with structured content.
pub trait ToolResponse {
    /// Convert this response into a tool result.
    fn into_call_tool_result(self) -> CallToolResult;
}

impl<T: ToolResponse> From<T> for CallToolResult {
    fn from(value: T) -> Self {
        value.into_call_tool_result()
    }
}

impl ToolResponse for Value {
    fn into_call_tool_result(self) -> CallToolResult {
        CallToolResult::new().with_structured_content(self)
    }
}

impl Default for CallToolResult {
    fn default() -> Self {
        Self::new()
    }
}

/// The response to a `tools/call` request: a result, or the handle of a
/// task of the Tasks extension (`resultType: "task"`).
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum CallToolResponse {
    /// The tool completed immediately.
    Result(CallToolResult),
    /// The tool created a task for out-of-band completion.
    Task(CreateTaskResult),
}

impl<'de> Deserialize<'de> for CallToolResponse {
    /// Decode by `resultType`: a task handle says `task`, and anything else
    /// is a tool result.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if ResultType::of(&value) == ResultType::Task {
            serde_json::from_value(value)
                .map(Self::Task)
                .map_err(DeError::custom)
        } else {
            serde_json::from_value(value)
                .map(Self::Result)
                .map_err(DeError::custom)
        }
    }
}

impl CallToolResponse {
    /// Create an immediate tool-call response.
    pub fn result(result: CallToolResult) -> Self {
        Self::Result(result)
    }

    /// Create a task-created tool-call response.
    pub fn task(result: CreateTaskResult) -> Self {
        Self::Task(result)
    }

    /// Borrow the immediate tool result, if this response completed
    /// immediately.
    pub fn as_result(&self) -> Option<&CallToolResult> {
        match self {
            Self::Result(result) => Some(result),
            Self::Task(_) => None,
        }
    }

    /// Consume the response and return the immediate tool result, if present.
    pub fn into_result(self) -> Option<CallToolResult> {
        match self {
            Self::Result(result) => Some(result),
            Self::Task(_) => None,
        }
    }
}

impl From<CallToolResult> for CallToolResponse {
    fn from(result: CallToolResult) -> Self {
        Self::Result(result)
    }
}

impl From<CreateTaskResult> for CallToolResponse {
    fn from(result: CreateTaskResult) -> Self {
        Self::Task(result)
    }
}

/// Additional properties describing a Tool to clients.
///
/// NOTE: all properties in ToolAnnotations are hints.
/// They are not guaranteed to provide a faithful description of
/// tool behavior (including descriptive properties like `title`).
///
/// Clients should never make tool use decisions based on ToolAnnotations
/// received from untrusted servers.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Optional display title for the tool.
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Hint that the tool is read-only.
    pub read_only_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Hint that the tool is destructive.
    pub destructive_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Hint that the tool is idempotent.
    pub idempotent_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Hint that the tool is open-world.
    pub open_world_hint: Option<bool>,
}

/// Definition for a tool the client can call.
#[with_meta]
#[with_basename]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tool {
    #[serde(rename = "inputSchema")]
    /// JSON Schema describing tool input.
    pub input_schema: ToolSchema,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Optional tool description.
    pub description: Option<String>,
    #[serde(rename = "outputSchema", skip_serializing_if = "Option::is_none")]
    /// JSON Schema describing tool output.
    pub output_schema: Option<ToolSchema>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Optional annotations describing tool behavior.
    pub annotations: Option<ToolAnnotations>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Optional icons for the tool.
    pub icons: Option<Vec<Icon>>,
}

impl Tool {
    /// Create a new tool with the provided name and input schema.
    pub fn new(name: impl Into<String>, input_schema: ToolSchema) -> Self {
        Self {
            input_schema,
            description: None,
            output_schema: None,
            annotations: None,
            icons: None,
            name: name.into(),
            title: None,
            _meta: None,
        }
    }

    /// Create a tool from a schemars JsonSchema type.
    ///
    /// This derives the input schema from the type's JSON Schema
    /// representation. If the schema has a description at the root level,
    /// it will be used as the tool's description.
    ///
    /// # Example
    ///
    /// ```ignore
    /// #[derive(JsonSchema)]
    /// /// Tool that echoes input back.
    /// struct EchoParams {
    ///     /// The message to echo
    ///     message: String,
    /// }
    ///
    /// let tool = Tool::from_schema::<EchoParams>("echo");
    /// // Tool has name "echo" and schema derived from EchoParams
    /// ```
    pub fn from_schema<T: schemars::JsonSchema>(name: impl Into<String>) -> Self {
        let schema = ToolSchema::from_json_schema::<T>();
        let description = schema.description().map(|s| s.to_string());
        let title = schema.title().map(|s| s.to_string());

        let mut tool = Self::new(name, schema);
        if let Some(desc) = description {
            tool.description = Some(desc);
        }
        if let Some(t) = title {
            tool.title = Some(t);
        }
        tool
    }

    /// Replace the input schema with one derived from a schemars JsonSchema
    /// type.
    ///
    /// This is useful when you want to set the schema after construction,
    /// or when combining with other builder methods.
    pub fn with_schema<T: schemars::JsonSchema>(mut self) -> Self {
        self.input_schema = ToolSchema::from_json_schema::<T>();
        self
    }

    /// Return the parameters that a modern HTTP request mirrors into
    /// headers, or why the tool's `x-mcp-header` annotations are invalid.
    ///
    /// An annotation must be a non-empty HTTP token, unique among the tool's
    /// annotations without regard to case. It must sit on a string, integer,
    /// or boolean property that the root reaches through `properties` keys
    /// alone: not through `items`, a composition or conditional keyword, or
    /// `$ref`.
    pub fn header_params(&self) -> Result<Vec<HeaderParam>, ToolHeaderError> {
        tool_headers::header_params(&self.name, &self.input_schema.0)
    }

    /// Set the tool description.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set the output schema for the tool.
    pub fn with_output_schema(mut self, schema: ToolSchema) -> Self {
        self.output_schema = Some(schema);
        self
    }

    /// Set the annotation title hint.
    pub fn with_annotation_title(mut self, title: impl Into<String>) -> Self {
        self.annotations.get_or_insert_with(Default::default).title = Some(title.into());
        self
    }

    /// Set the read-only hint.
    pub fn with_read_only_hint(mut self, read_only: bool) -> Self {
        self.annotations
            .get_or_insert_with(Default::default)
            .read_only_hint = Some(read_only);
        self
    }

    /// Set the destructive hint.
    pub fn with_destructive_hint(mut self, destructive: bool) -> Self {
        self.annotations
            .get_or_insert_with(Default::default)
            .destructive_hint = Some(destructive);
        self
    }

    /// Set the idempotent hint.
    pub fn with_idempotent_hint(mut self, idempotent: bool) -> Self {
        self.annotations
            .get_or_insert_with(Default::default)
            .idempotent_hint = Some(idempotent);
        self
    }

    /// Set the open-world hint.
    pub fn with_open_world_hint(mut self, open_world: bool) -> Self {
        self.annotations
            .get_or_insert_with(Default::default)
            .open_world_hint = Some(open_world);
        self
    }

    /// Replace the annotations entirely.
    pub fn with_annotations(mut self, annotations: ToolAnnotations) -> Self {
        self.annotations = Some(annotations);
        self
    }

    /// Set the icons for the tool.
    pub fn with_icons(mut self, icons: impl IntoIterator<Item = Icon>) -> Self {
        self.icons = Some(icons.into_iter().collect());
        self
    }
}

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

/// Check that `value` nests at most `MAX_SCHEMA_DEPTH` deep and holds at
/// most `MAX_SCHEMA_OBJECTS` objects, so that a hostile schema cannot exhaust
/// the stack or the memory of the compiler.
fn check_schema_bounds(value: &Value) -> Result<(), ToolSchemaCompileError> {
    let mut objects = 0usize;
    let mut stack = vec![(value, 1usize)];
    while let Some((value, depth)) = stack.pop() {
        if depth > MAX_SCHEMA_DEPTH {
            return Err(ToolSchemaCompileError {
                message: format!("the schema nests deeper than {MAX_SCHEMA_DEPTH} levels"),
            });
        }
        match value {
            Value::Object(map) => {
                objects += 1;
                if objects > MAX_SCHEMA_OBJECTS {
                    return Err(ToolSchemaCompileError {
                        message: format!("the schema has more than {MAX_SCHEMA_OBJECTS} objects"),
                    });
                }
                stack.extend(map.values().map(|child| (child, depth + 1)));
            }
            Value::Array(items) => stack.extend(items.iter().map(|child| (child, depth + 1))),
            _ => {}
        }
    }
    Ok(())
}

impl ToolSchema {
    /// Compile this schema for repeated validation.
    ///
    /// A schema without `$schema` is JSON Schema 2020-12; one with `$schema`
    /// uses that dialect, and an unknown dialect fails. A `$ref` resolves only
    /// within the schema: the compiler fetches nothing from the network or
    /// the file system, and an unresolved reference fails. The schema may nest
    /// at most 64 levels deep and hold at most 10,000 objects.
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

    /// Replace the properties map.
    pub fn with_properties(mut self, properties: HashMap<String, Value>) -> Self {
        if let Some(obj) = self.0.as_object_mut() {
            obj.insert(
                "properties".to_string(),
                Value::Object(properties.into_iter().collect()),
            );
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

    /// Add multiple required property names.
    pub fn with_required_properties(
        mut self,
        names: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        if let Some(obj) = self.0.as_object_mut() {
            let required = obj
                .entry("required")
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(arr) = required.as_array_mut() {
                arr.extend(names.into_iter().map(|n| Value::String(n.into())));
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

/// Collapse `anyOf: [T, null]` into `T` with a nullable `type`.
///
/// Only a `T` that its `type` and the keywords of that type describe
/// collapses. An enum, a `$ref`, or a combination of schemas also constrains
/// null, so its `anyOf` stays.
fn simplify_nullable_anyof(map: &serde_json::Map<String, Value>) -> Option<Value> {
    let any_of = map.get("anyOf")?.as_array()?;
    let other = match any_of.as_slice() {
        [null, other] | [other, null] if is_null_schema(null) => other.as_object()?,
        _ => return None,
    };
    if ["enum", "const", "$ref", "oneOf", "anyOf", "allOf", "not"]
        .iter()
        .any(|keyword| other.contains_key(*keyword))
    {
        return None;
    }

    let mut types = match other.get("type")? {
        Value::Array(types) => types.clone(),
        single => vec![single.clone()],
    };
    let null = Value::from("null");
    if !types.contains(&null) {
        types.push(null);
    }
    let mut replacement = other.clone();
    replacement.insert("type".to_owned(), Value::Array(types));
    for (key, value) in map.iter().filter(|(key, _)| *key != "anyOf") {
        replacement
            .entry(key.clone())
            .or_insert_with(|| value.clone());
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

/// Check whether a schema entry accepts only null.
fn is_null_schema(value: &Value) -> bool {
    value.get("type").is_some_and(|ty| ty == "null")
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
    use serde_json::json;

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

    use super::*;

    #[derive(Debug, PartialEq, Deserialize)]
    struct ExtractedAnswer {
        answer: u64,
    }

    fn extracted_json(result: &CallToolResult, mode: ToolResultMode) -> Value {
        match result.extract(mode).expect("extract result") {
            ExtractedToolResult::Json(value) => value.into_owned(),
            ExtractedToolResult::ContentBlock(_) | ExtractedToolResult::Content(_) => {
                panic!("expected JSON result")
            }
        }
    }

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn tool_annotations_wire_format_is_camel_case() {
        let annotations = ToolAnnotations {
            title: Some("t".to_string()),
            read_only_hint: Some(true),
            destructive_hint: Some(false),
            idempotent_hint: Some(true),
            open_world_hint: Some(false),
        };
        let value = serde_json::to_value(&annotations).unwrap();
        assert_eq!(
            value,
            json!({
                "title": "t",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false,
            })
        );
        let parsed: ToolAnnotations = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.read_only_hint, Some(true));
        assert_eq!(parsed.open_world_hint, Some(false));
    }

    #[test]
    fn call_tool_result_content_defaults_when_omitted() {
        let result: CallToolResult =
            serde_json::from_value(json!({"structuredContent": {"answer": 42}})).unwrap();
        assert!(result.content.is_empty());
        assert_eq!(result.structured_content, Some(json!({"answer": 42})));
    }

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
    fn test_call_tool_result_text() {
        // Empty result returns None
        let result = CallToolResult::new();
        assert!(result.text().is_none());

        // Single text content
        let result = CallToolResult::new().with_text_content("hello world");
        assert_eq!(result.text(), Some("hello world"));

        // Multiple text blocks returns first
        let result = CallToolResult::new()
            .with_text_content("first")
            .with_text_content("second");
        assert_eq!(result.text(), Some("first"));
    }

    #[test]
    fn test_call_tool_result_all_text() {
        // Empty result returns empty string
        let result = CallToolResult::new();
        assert_eq!(result.all_text(), "");

        // Single text content
        let result = CallToolResult::new().with_text_content("hello world");
        assert_eq!(result.all_text(), "hello world");

        // Multiple text blocks joined with newlines
        let result = CallToolResult::new()
            .with_text_content("line one")
            .with_text_content("line two")
            .with_text_content("line three");
        assert_eq!(result.all_text(), "line one\nline two\nline three");
    }

    #[test]
    fn test_call_tool_result_json() {
        #[derive(Debug, PartialEq, serde::Deserialize, serde::Serialize)]
        struct Response {
            value: i32,
            message: String,
        }

        // Test with_json_text
        let data = Response {
            value: 42,
            message: "hello".to_string(),
        };
        let result = CallToolResult::new().with_json_text(&data).unwrap();
        assert_eq!(result.text(), Some(r#"{"value":42,"message":"hello"}"#));

        // Valid JSON (deserialization test)
        let result =
            CallToolResult::new().with_text_content(r#"{"value": 42, "message": "hello"}"#);
        let parsed: Response = result.json().unwrap();
        assert_eq!(parsed.value, 42);
        assert_eq!(parsed.message, "hello");

        // No text content
        let result = CallToolResult::new();
        let err = result.json::<Response>().unwrap_err();
        assert!(err.to_string().contains("no text content"));

        // Invalid JSON
        let result = CallToolResult::new().with_text_content("not json");
        assert!(result.json::<Response>().is_err());
    }

    #[test]
    fn test_call_tool_result_structured() {
        #[derive(serde::Serialize)]
        struct Payload {
            value: i32,
        }

        let result = CallToolResult::structured(Payload { value: 42 }).unwrap();
        assert_eq!(result.structured_content, Some(json!({ "value": 42 })));
        assert_eq!(result.is_error, None);
    }

    #[test]
    fn test_call_tool_result_error() {
        let result = CallToolResult::error("BAD_INPUT", "oops");
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content,
            Some(json!({ "code": "BAD_INPUT", "message": "oops" }))
        );
    }

    #[test]
    fn call_tool_result_auto_preserves_natural_shapes() {
        let structured = CallToolResult::new().with_structured_content(Value::Null);
        let ExtractedToolResult::Json(Cow::Borrowed(value)) =
            structured.extract(ToolResultMode::Auto).unwrap()
        else {
            panic!("structured content should be borrowed");
        };
        assert_eq!(value, &Value::Null);

        assert_eq!(
            extracted_json(&CallToolResult::new(), ToolResultMode::Auto),
            Value::Null
        );
        assert_eq!(
            extracted_json(
                &CallToolResult::new().with_text_content(r#"{"answer":42}"#),
                ToolResultMode::Auto,
            ),
            json!({"answer": 42})
        );
        assert_eq!(
            extracted_json(
                &CallToolResult::new().with_text_content("plain text"),
                ToolResultMode::Auto,
            ),
            json!("plain text")
        );

        let image = CallToolResult::new().with_content(ContentBlock::image("AA==", "image/png"));
        assert!(matches!(
            image.extract(ToolResultMode::Auto).unwrap(),
            ExtractedToolResult::ContentBlock(ContentBlock::Image(_))
        ));

        let mixed = CallToolResult::new()
            .with_text_content("one")
            .with_content(ContentBlock::audio("AA==", "audio/wav"));
        let ExtractedToolResult::Content(blocks) = mixed.extract(ToolResultMode::Auto).unwrap()
        else {
            panic!("multiple blocks should remain content");
        };
        assert_eq!(blocks.len(), 2);
    }

    #[test]
    fn call_tool_result_strict_modes_enforce_their_shapes() {
        let structured = CallToolResult::new()
            .with_text_content(r#"{"ignored":true}"#)
            .with_structured_content(json!({"answer": 42}));
        assert_eq!(
            extracted_json(&structured, ToolResultMode::Structured),
            json!({"answer": 42})
        );
        assert_eq!(
            extracted_json(&structured, ToolResultMode::StructuredOrJsonText),
            json!({"answer": 42})
        );

        let json_text = CallToolResult::new().with_text_content(r#"{"answer":42}"#);
        assert_eq!(
            extracted_json(&json_text, ToolResultMode::StructuredOrJsonText),
            json!({"answer": 42})
        );
        assert_eq!(
            extracted_json(&json_text, ToolResultMode::JsonText),
            json!({"answer": 42})
        );
        assert_eq!(
            extracted_json(
                &CallToolResult::new().with_text_content("hello"),
                ToolResultMode::Text,
            ),
            json!("hello")
        );

        let sidecars = CallToolResult::new()
            .with_content(ContentBlock::image("AA==", "image/png"))
            .with_text_content(r#"{"answer":42}"#)
            .with_content(ContentBlock::audio("AA==", "audio/wav"));
        assert_eq!(
            extracted_json(&sidecars, ToolResultMode::FirstJsonText),
            json!({"answer": 42})
        );
        assert_eq!(
            extracted_json(&sidecars, ToolResultMode::StructuredOrFirstJsonText),
            json!({"answer": 42})
        );
        assert_eq!(
            sidecars.extract(ToolResultMode::JsonText).unwrap_err(),
            ToolResultExtractError::ExpectedSingleTextContent { content_count: 3 }
        );
    }

    #[test]
    fn call_tool_result_structured_or_text_preserves_sidecars() {
        let structured = CallToolResult::new().with_structured_content(json!({"answer": 42}));
        assert_eq!(
            extracted_json(&structured, ToolResultMode::StructuredOrText),
            json!({"answer": 42})
        );

        let text = CallToolResult::new().with_text_content("hello");
        assert_eq!(
            extracted_json(&text, ToolResultMode::StructuredOrText),
            json!("hello")
        );

        for block in [
            ContentBlock::image("AA==", "image/png"),
            ContentBlock::audio("AA==", "audio/wav"),
            ContentBlock::resource(ResourceContents::text("file:///note", "note")),
        ] {
            let result = CallToolResult::new().with_content(block);
            let ExtractedToolResult::Content(content) =
                result.extract(ToolResultMode::StructuredOrText).unwrap()
            else {
                panic!("non-text sidecar should remain content");
            };
            assert_eq!(content.len(), 1);
        }

        let empty = CallToolResult::new();
        assert!(matches!(
            empty.extract(ToolResultMode::StructuredOrText).unwrap(),
            ExtractedToolResult::Content([])
        ));
        assert!(matches!(
            empty.extract(ToolResultMode::Content).unwrap(),
            ExtractedToolResult::Content([])
        ));
    }

    #[test]
    fn call_tool_result_reports_extraction_and_decode_errors() {
        assert_eq!(
            CallToolResult::new()
                .extract(ToolResultMode::Structured)
                .unwrap_err(),
            ToolResultExtractError::MissingStructuredContent
        );
        assert_eq!(
            CallToolResult::new()
                .extract(ToolResultMode::Text)
                .unwrap_err(),
            ToolResultExtractError::MissingTextContent
        );
        assert_eq!(
            CallToolResult::new()
                .with_content(ContentBlock::image("AA==", "image/png"))
                .extract(ToolResultMode::Text)
                .unwrap_err(),
            ToolResultExtractError::ExpectedTextContent
        );
        assert!(matches!(
            CallToolResult::new()
                .with_text_content("not json")
                .extract(ToolResultMode::JsonText),
            Err(ToolResultExtractError::InvalidJsonText { .. })
        ));

        let result = CallToolResult::new()
            .with_is_error(true)
            .with_text_content(r#"{"answer":42}"#);
        assert_eq!(
            result
                .extract_as::<ExtractedAnswer>(ToolResultMode::JsonText)
                .unwrap(),
            ExtractedAnswer { answer: 42 }
        );
        assert!(matches!(
            CallToolResult::new()
                .with_text_content(r#"{"answer":"wrong"}"#)
                .extract_as::<ExtractedAnswer>(ToolResultMode::JsonText),
            Err(ToolResultDecodeError::Deserialize { .. })
        ));
        assert_eq!(
            CallToolResult::new()
                .with_content(ContentBlock::image("AA==", "image/png"))
                .extract_as::<ExtractedAnswer>(ToolResultMode::Content)
                .unwrap_err(),
            ToolResultDecodeError::UnexpectedContent
        );
    }

    #[test]
    fn call_tool_result_preserves_extension_fields() {
        let result: CallToolResult = serde_json::from_value(json!({
            "content": [],
            "structuredContent": { "answer": 42 },
            "_meta": { "com.example/trace": "abc" },
            "x-result": { "trace": "abc" }
        }))
        .expect("call result");

        assert_eq!(result.structured_content(), Some(&json!({ "answer": 42 })));
        assert_eq!(
            result
                ._meta
                .as_ref()
                .and_then(|meta| meta.get("com.example/trace")),
            Some(&json!("abc"))
        );
        assert_eq!(result._extra["x-result"], json!({ "trace": "abc" }));

        let encoded = serde_json::to_value(result).expect("serialize");
        assert_eq!(encoded["x-result"], json!({ "trace": "abc" }));
    }

    #[test]
    fn list_tools_result_preserves_result_extension_fields() {
        let result: ListToolsResult = serde_json::from_value(json!({
            "tools": [],
            "nextCursor": "next",
            "_meta": { "com.example/page": 1 },
            "x-page": true
        }))
        .expect("list result");

        assert_eq!(
            result.next_cursor.as_ref().map(|cursor| cursor.0.as_str()),
            Some("next")
        );
        assert_eq!(result._extra["x-page"], json!(true));

        let encoded = serde_json::to_value(result).expect("serialize");
        assert_eq!(encoded["_meta"]["com.example/page"], json!(1));
        assert_eq!(encoded["x-page"], json!(true));
    }

    #[test]
    fn test_tool_from_schema() {
        use schemars::JsonSchema;

        /// A tool that echoes messages back.
        #[allow(dead_code)] // Fields are read via JsonSchema derivation
        #[derive(JsonSchema)]
        struct EchoParams {
            /// The message to echo
            message: String,
            /// Number of times to repeat
            count: Option<i32>,
        }

        // Tool::from_schema creates a tool with the derived schema
        let tool = Tool::from_schema::<EchoParams>("echo");
        assert_eq!(tool.name, "echo");

        // The schema should have the properties
        let props = tool.input_schema.properties().unwrap();
        assert!(props.contains_key("message"));
        assert!(props.contains_key("count"));

        // Description is extracted from the type's doc comment
        // (schemars includes doc comments in the description field)
        // Note: schemars may or may not include this depending on
        // version/config
    }

    #[test]
    fn test_tool_schema_keeps_ref_definitions() {
        use schemars::JsonSchema;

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
    fn test_tool_with_schema() {
        use schemars::JsonSchema;

        #[allow(dead_code)] // Fields are read via JsonSchema derivation
        #[derive(JsonSchema)]
        struct MyParams {
            name: String,
        }

        // Start with default schema, then replace with typed schema
        let tool = Tool::new("test", ToolSchema::default())
            .with_description("A test tool")
            .with_schema::<MyParams>();

        assert_eq!(tool.name, "test");
        assert_eq!(tool.description.as_deref(), Some("A test tool"));

        // The schema now has the MyParams properties
        let props = tool.input_schema.properties().unwrap();
        assert!(props.contains_key("name"));
    }

    #[test]
    fn test_tool_with_title() {
        let tool = Tool::new("test", ToolSchema::default())
            .with_title("Test Tool")
            .with_description("A test tool");

        assert_eq!(tool.title.as_deref(), Some("Test Tool"));
        assert_eq!(tool.description.as_deref(), Some("A test tool"));
    }

    #[test]
    fn test_tool_schema_empty() {
        let schema = ToolSchema::default();
        assert_eq!(schema.schema_type(), Some("object"));
        assert!(schema.properties().is_none());
        assert!(schema.0.get("$schema").is_none());
    }

    #[test]
    fn prepared_contract_promotes_auto_and_validates_json() {
        let schema = json!({
            "type": "object",
            "properties": {"answer": {"type": "integer"}},
            "required": ["answer"],
            "additionalProperties": false
        });
        let contract = PreparedToolResultContract::new(ToolResultMode::Auto, Some(schema.clone()));
        assert_eq!(contract.output_schema(), Some(&schema));

        let valid = CallToolResult::new().with_text_content(r#"{"answer":42}"#);
        let ExtractedToolResult::Json(value) = contract.extract(&valid).unwrap() else {
            panic!("expected JSON result");
        };
        assert_eq!(value.as_ref(), &json!({"answer": 42}));

        let invalid = CallToolResult::new().with_text_content(r#"{"answer":"wrong"}"#);
        assert!(matches!(
            contract.extract(&invalid),
            Err(PreparedToolResultError::SchemaValidation(_))
        ));

        let plain_text = CallToolResult::new().with_text_content("plain text");
        assert!(matches!(
            contract.extract(&plain_text),
            Err(PreparedToolResultError::Extract(
                ToolResultExtractError::InvalidJsonText { .. }
            ))
        ));
    }

    #[test]
    fn prepared_contract_retains_compile_error_but_excludes_text_and_content() {
        let invalid_schema = json!({"type": 42});
        let structured = CallToolResult::new().with_structured_content(json!({"answer": 42}));
        let contract = PreparedToolResultContract::new(
            ToolResultMode::Structured,
            Some(invalid_schema.clone()),
        );
        assert!(matches!(
            contract.extract(&structured),
            Err(PreparedToolResultError::SchemaCompile(_))
        ));

        let text = CallToolResult::new().with_text_content("plain text");
        let text_contract =
            PreparedToolResultContract::new(ToolResultMode::Text, Some(invalid_schema.clone()));
        let ExtractedToolResult::Json(value) = text_contract.extract(&text).unwrap() else {
            panic!("expected text result");
        };
        assert_eq!(value.as_ref(), &json!("plain text"));

        let content_contract =
            PreparedToolResultContract::new(ToolResultMode::Content, Some(invalid_schema));
        assert!(matches!(
            content_contract.extract(&text).unwrap(),
            ExtractedToolResult::Content(_)
        ));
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
        use schemars::JsonSchema;

        #[derive(JsonSchema)]
        #[allow(dead_code)] // Variants are read via JsonSchema derivation
        enum Plain {
            Alpha,
            Beta,
        }

        #[derive(JsonSchema)]
        #[allow(dead_code)] // Fields are read via JsonSchema derivation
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
        use schemars::JsonSchema;

        #[derive(JsonSchema)]
        #[allow(dead_code)] // Variants are read via JsonSchema derivation
        enum Documented {
            /// Run in fast mode.
            Fast,
            /// Run in thorough mode.
            Thorough,
        }

        #[derive(JsonSchema)]
        #[allow(dead_code)] // Fields are read via JsonSchema derivation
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
    fn an_optional_field_accepts_each_value_of_its_type_and_null() {
        use std::collections::HashMap;

        #[derive(schemars::JsonSchema)]
        #[expect(dead_code, reason = "only the schema of the type is used")]
        enum Documented {
            /// Run in fast mode.
            Fast,
            /// Run in thorough mode.
            Thorough,
        }

        #[derive(schemars::JsonSchema)]
        #[expect(dead_code, reason = "only the schema of the type is used")]
        enum Plain {
            Alpha,
            Beta,
        }

        #[derive(schemars::JsonSchema)]
        #[serde(untagged)]
        #[expect(dead_code, reason = "only the schema of the type is used")]
        enum Either {
            Text(String),
            Number(i64),
        }

        #[derive(schemars::JsonSchema)]
        #[expect(dead_code, reason = "only the schema of the type is used")]
        struct Params {
            documented: Option<Documented>,
            plain: Option<Plain>,
            either: Option<Either>,
            nested: Option<HashMap<String, Option<Plain>>>,
            next: Option<Box<Self>>,
        }

        let validator = ToolSchema::from_json_schema::<Params>()
            .compile()
            .expect("compile schema");
        for valid in [
            json!({}),
            json!({"documented": "Fast", "plain": "Alpha", "either": "a", "next": {}}),
            json!({"documented": null, "plain": null, "either": null, "nested": null, "next": null}),
            json!({"either": 1, "nested": {"a": "Beta", "b": null}, "next": {"plain": "Beta"}}),
        ] {
            validator
                .validate(&valid)
                .unwrap_or_else(|error| panic!("{valid}: {error}"));
        }
        for invalid in [
            json!({"documented": "Slow"}),
            json!({"plain": "Gamma"}),
            json!({"either": true}),
            json!({"next": {"plain": "Gamma"}}),
        ] {
            assert!(validator.validate(&invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn test_tool_schema_from_json_schema_no_dialect() {
        use schemars::JsonSchema;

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
