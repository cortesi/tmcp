//! Tool results: the wire type, its semantic extraction, and the response to
//! a tool call.

use std::borrow::Cow;

use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{DeserializeOwned, Error as DeError},
};
use serde_json::Value;
use thiserror::Error;

use super::*;
use crate::macros::with_open_meta;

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
    #[serde(
        rename = "structuredContent",
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    /// Structured payload returned by the tool, if any. A JSON `null` is a
    /// payload.
    pub structured_content: Option<Value>,
}

/// Decode a field that is present, `null` included, as `Some`.
pub(super) fn present<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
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

    /// Create a tool result with structured content, and with the same JSON as
    /// text for a client that reads only the content.
    ///
    /// A legacy revision allows only an object as structured content. A
    /// legacy client gets any other value as the text alone.
    pub fn structured(content: impl Serialize) -> Result<Self, serde_json::Error> {
        serde_json::to_value(content).map(ToolResponse::into_call_tool_result)
    }

    /// Create a tool error result whose text is `message`.
    ///
    /// It has no structured content, which would have to match the output
    /// schema of the tool.
    pub fn error(message: impl Into<String>) -> Self {
        Self::new().with_is_error(true).with_text_content(message)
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

    /// Attach structured content to the result, and leave the content as it is.
    /// See [`Self::structured`] for a result with both.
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
        CallToolResult::new()
            .with_text_content(self.to_string())
            .with_structured_content(self)
    }
}

impl Default for CallToolResult {
    fn default() -> Self {
        Self::new()
    }
}

/// The response to a `tools/call` request: a result, or the handle of a
/// task of the Tasks extension.
///
/// On the wire, `resultType: "task"` marks a task handle.
#[derive(Debug, Clone)]
pub enum CallToolResponse {
    /// The tool completed immediately.
    Result(CallToolResult),
    /// The tool created a task for out-of-band completion.
    Task(Task),
}

impl Serialize for CallToolResponse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        /// A task handle with its discriminator.
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Handle<'a> {
            /// Always `task`.
            result_type: ResultType,
            /// The task.
            #[serde(flatten)]
            task: &'a Task,
        }
        match self {
            Self::Result(result) => result.serialize(serializer),
            Self::Task(task) => Handle {
                result_type: ResultType::Task,
                task,
            }
            .serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for CallToolResponse {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut value = Value::deserialize(deserializer)?;
        match ResultType::of(&value).map_err(DeError::custom)? {
            ResultType::Complete => serde_json::from_value(value).map(Self::Result),
            ResultType::Task => {
                if let Some(object) = value.as_object_mut() {
                    object.remove("resultType");
                }
                serde_json::from_value(value).map(Self::Task)
            }
            ResultType::InputRequired => Err(DeError::custom("the result is input_required")),
        }
        .map_err(DeError::custom)
    }
}

impl CallToolResponse {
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

impl<T: ToolResponse> From<T> for CallToolResponse {
    fn from(value: T) -> Self {
        Self::Result(value.into_call_tool_result())
    }
}

impl From<Task> for CallToolResponse {
    fn from(task: Task) -> Self {
        Self::Task(task)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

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

    #[test]
    fn call_tool_result_content_defaults_when_omitted() {
        let result: CallToolResult =
            serde_json::from_value(json!({"structuredContent": {"answer": 42}})).unwrap();
        assert!(result.content.is_empty());
        assert_eq!(result.structured_content, Some(json!({"answer": 42})));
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
        assert_eq!(result.text(), Some(r#"{"value":42}"#));
        assert_eq!(result.is_error, None);
    }

    #[test]
    fn test_call_tool_result_error() {
        assert_eq!(
            serde_json::to_value(CallToolResult::error("oops")).unwrap(),
            json!({"content": [{"type": "text", "text": "oops"}], "isError": true})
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
    fn test_call_tool_result_structured_content() {
        let structured = serde_json::json!({"type": "table"});
        let result = CallToolResult::new().with_structured_content(structured.clone());
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["structuredContent"], structured);
    }

    #[test]
    fn a_null_structured_content_is_a_payload() {
        let wire = json!({"content": [], "structuredContent": null});
        let result: CallToolResult = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(result.structured_content, Some(Value::Null));
        assert_eq!(serde_json::to_value(&result).unwrap(), wire);
        assert_eq!(result.structured_as::<Option<u8>>().unwrap(), None);

        let result: CallToolResult = serde_json::from_value(json!({"content": []})).unwrap();
        assert_eq!(result.structured_content, None);
    }

    #[test]
    fn a_response_decodes_by_its_result_type() {
        let handle = json!({
            "resultType": "task",
            "taskId": "t1",
            "status": "completed",
            "result": {"content": []},
            "createdAt": "2026-01-01T00:00:00Z",
            "lastUpdatedAt": "2026-01-01T00:00:00Z",
            "ttlMs": null
        });
        let response: CallToolResponse = serde_json::from_value(handle.clone()).unwrap();
        assert!(matches!(response, CallToolResponse::Task(_)));
        assert_eq!(serde_json::to_value(&response).unwrap(), handle);

        for result in [
            json!({"content": []}),
            json!({"content": [], "resultType": "complete"}),
        ] {
            let response: CallToolResponse = serde_json::from_value(result).unwrap();
            assert!(response.into_result().is_some());
        }
        for invalid in [json!(5), json!("other"), json!("input_required")] {
            let result = json!({"content": [], "resultType": invalid});
            assert!(serde_json::from_value::<CallToolResponse>(result).is_err());
        }
    }
}
