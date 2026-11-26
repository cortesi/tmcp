//! Conformance with the official MCP 2026-07-28 examples.
//!
//! Each example in `proto/examples-26-07-28/` decodes into the tmcp type for
//! its schema type and encodes back to the same JSON. An example directory
//! without a mapping fails the test, so new upstream examples are noticed.

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use serde::{Serialize, de::DeserializeOwned};
    use serde_json::{Map, Value};
    use tmcp_core::schema::*;

    /// The directory of the official examples.
    fn examples_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../proto/examples-26-07-28")
    }

    /// Compare two JSON values, with numbers equal by value.
    fn json_eq(left: &Value, right: &Value) -> bool {
        match (left, right) {
            (Value::Number(left), Value::Number(right)) => left.as_f64() == right.as_f64(),
            (Value::Array(left), Value::Array(right)) => {
                left.len() == right.len() && left.iter().zip(right).all(|(l, r)| json_eq(l, r))
            }
            (Value::Object(left), Value::Object(right)) => {
                left.len() == right.len()
                    && left.iter().all(|(key, value)| {
                        right.get(key).is_some_and(|other| json_eq(value, other))
                    })
            }
            _ => left == right,
        }
    }

    /// Decode `value` as `T`, encode it, and return the encoding.
    fn round_trip<T: DeserializeOwned + Serialize>(value: &Value) -> Result<Value, String> {
        let typed: T = serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
        serde_json::to_value(typed).map_err(|e| e.to_string())
    }

    /// Fold the method and params of a message into the tagged form of the
    /// request and notification enums, as the runtime does.
    fn tagged(method: &str, params: Option<&Value>) -> Value {
        let mut object = Map::new();
        object.insert("method".to_owned(), Value::from(method));
        if let Some(Value::Object(params)) = params {
            object.extend(params.clone());
        }
        Value::Object(object)
    }

    /// Split a tagged encoding back into its method and params.
    fn untagged(mut value: Value) -> (String, Option<Value>) {
        let object = value.as_object_mut().expect("tagged enums encode objects");
        let method = object
            .remove("method")
            .and_then(|method| method.as_str().map(str::to_owned))
            .expect("tagged enums encode a method");
        let params = (!object.is_empty()).then(|| Value::Object(object.clone()));
        (method, params)
    }

    /// Round-trip the method and params of a message through the enum `T`.
    fn round_trip_message<T: DeserializeOwned + Serialize>(
        example: &Value,
    ) -> Result<Value, String> {
        let method = example["method"].as_str().ok_or("no method")?;
        let encoded = round_trip::<T>(&tagged(method, example.get("params")))?;
        let (method, params) = untagged(encoded);
        let mut out = example.as_object().cloned().unwrap_or_default();
        out.insert("method".to_owned(), Value::from(method));
        match params {
            Some(params) => out.insert("params".to_owned(), params),
            None => out.remove("params"),
        };
        Ok(Value::Object(out))
    }

    /// Round-trip the params of a request or notification of `method`.
    fn round_trip_params<T: DeserializeOwned + Serialize>(
        method: &str,
        example: &Value,
    ) -> Result<Value, String> {
        let encoded = round_trip::<T>(&tagged(method, Some(example)))?;
        Ok(untagged(encoded).1.unwrap_or(Value::Object(Map::new())))
    }

    /// Round-trip the result of a response envelope through `T`.
    fn round_trip_result<T: DeserializeOwned + Serialize>(
        example: &Value,
    ) -> Result<Value, String> {
        let mut out = example.clone();
        out["result"] = round_trip::<T>(&example["result"])?;
        Ok(out)
    }

    /// Round-trip one example of the schema type `kind`.
    fn check(kind: &str, example: &Value) -> Option<Result<Value, String>> {
        let result = match kind {
            "CallToolRequest"
            | "CompleteRequest"
            | "DiscoverRequest"
            | "GetPromptRequest"
            | "ListPromptsRequest"
            | "ListResourceTemplatesRequest"
            | "ListResourcesRequest"
            | "ListToolsRequest"
            | "ReadResourceRequest"
            | "SubscriptionsListenRequest" => round_trip::<JSONRPCRequest>(example)
                .and_then(|_| round_trip_message::<ClientRequest>(example)),
            "CallToolRequestParams" => round_trip_params::<ClientRequest>("tools/call", example),
            "CompleteRequestParams" => {
                round_trip_params::<ClientRequest>("completion/complete", example)
            }
            "GetPromptRequestParams" => round_trip_params::<ClientRequest>("prompts/get", example),
            "PaginatedRequestParams" => round_trip_params::<ClientRequest>("tools/list", example),
            "CreateMessageRequest" | "ElicitRequest" => round_trip::<InputRequest>(example),
            "ListRootsRequest" => round_trip::<InputRequest>(example),
            "CreateMessageRequestParams" => round_trip::<CreateMessageParams>(example),
            "ElicitRequestFormParams" | "ElicitRequestURLParams" => {
                round_trip::<ElicitRequestParams>(example)
            }
            "CancelledNotification" => round_trip_message::<ClientNotification>(example),
            "LoggingMessageNotification"
            | "ProgressNotification"
            | "PromptListChangedNotification"
            | "ResourceListChangedNotification"
            | "ResourceUpdatedNotification"
            | "SubscriptionsAcknowledgedNotification"
            | "ToolListChangedNotification" => round_trip_message::<ServerNotification>(example),
            "CancelledNotificationParams" => {
                round_trip_params::<ClientNotification>("notifications/cancelled", example)
            }
            "LoggingMessageNotificationParams" => {
                round_trip_params::<ServerNotification>("notifications/message", example)
            }
            "ProgressNotificationParams" => {
                round_trip_params::<ServerNotification>("notifications/progress", example)
            }
            "ResourceUpdatedNotificationParams" => {
                round_trip_params::<ServerNotification>("notifications/resources/updated", example)
            }
            "CallToolResult" => round_trip::<CallToolResult>(example),
            "CompleteResult" => round_trip::<CompleteResult>(example),
            "CreateMessageResult" => round_trip::<CreateMessageResult>(example),
            "DiscoverResult" => round_trip::<DiscoverResult>(example),
            "ElicitResult" => round_trip::<ElicitResult>(example),
            "GetPromptResult" => round_trip::<GetPromptResult>(example),
            "InputRequiredResult" => round_trip::<InputRequiredResult>(example),
            "ListPromptsResult" => round_trip::<ListPromptsResult>(example),
            "ListResourceTemplatesResult" => round_trip::<ListResourceTemplatesResult>(example),
            "ListResourcesResult" => round_trip::<ListResourcesResult>(example),
            "ListRootsResult" => round_trip::<ListRootsResult>(example),
            "ListToolsResult" => round_trip::<ListToolsResult>(example),
            "ReadResourceResult" => round_trip::<ReadResourceResult>(example),
            "SubscriptionsListenResult" => round_trip::<JSONRPCResult>(example),
            "CallToolResultResponse" => round_trip_result::<CallToolResult>(example),
            "CompleteResultResponse" => round_trip_result::<CompleteResult>(example),
            "DiscoverResultResponse" => round_trip_result::<DiscoverResult>(example),
            "GetPromptResultResponse" => round_trip_result::<GetPromptResult>(example),
            "ListPromptsResultResponse" => round_trip_result::<ListPromptsResult>(example),
            "ListResourceTemplatesResultResponse" => {
                round_trip_result::<ListResourceTemplatesResult>(example)
            }
            "ListResourcesResultResponse" => round_trip_result::<ListResourcesResult>(example),
            "ListToolsResultResponse" => round_trip_result::<ListToolsResult>(example),
            "ReadResourceResultResponse" => round_trip_result::<ReadResourceResult>(example),
            "SubscriptionsListenResultResponse" => round_trip_result::<JSONRPCResult>(example),
            "HeaderMismatchError"
            | "MissingRequiredClientCapabilityError"
            | "UnsupportedProtocolVersionError" => round_trip::<JSONRPCErrorResponse>(example),
            "InternalError" | "InvalidParamsError" | "MethodNotFoundError" | "ParseError" => {
                round_trip::<ErrorObject>(example)
            }
            "AudioContent" | "EmbeddedResource" | "ImageContent" | "ResourceLink"
            | "TextContent" => round_trip::<ContentBlock>(example),
            // The tool use types carry their tag through the sampling content
            // enum.
            "ToolUseContent" | "ToolResultContent" => {
                round_trip::<SamplingMessageContentBlock>(example)
            }
            "BlobResourceContents" | "TextResourceContents" => {
                round_trip::<ResourceContents>(example)
            }
            "Resource" => round_trip::<Resource>(example),
            "Root" => round_trip::<Root>(example),
            "Tool" => round_trip::<Tool>(example),
            "ModelPreferences" => round_trip::<ModelPreferences>(example),
            "SamplingMessage" => round_trip::<SamplingMessage>(example),
            "ClientCapabilities" => round_trip::<ClientCapabilities>(example),
            "ServerCapabilities" => round_trip::<ServerCapabilities>(example),
            "BooleanSchema"
            | "NumberSchema"
            | "StringSchema"
            | "TitledMultiSelectEnumSchema"
            | "TitledSingleSelectEnumSchema"
            | "UntitledMultiSelectEnumSchema"
            | "UntitledSingleSelectEnumSchema" => round_trip::<PrimitiveSchemaDefinition>(example),
            "InputRequests" => round_trip::<InputRequests>(example),
            "InputResponses" => round_trip::<InputResponses>(example),
            _ => return None,
        };
        Some(result)
    }

    /// Return the JSON that the round trip of `example` must produce. The
    /// `ListRootsRequest` example carries a stray `id`, which an input
    /// request does not have.
    fn expected(kind: &str, example: &Value) -> Value {
        let mut expected = example.clone();
        if kind == "ListRootsRequest"
            && let Some(object) = expected.as_object_mut()
        {
            object.remove("id");
        }
        expected
    }

    #[test]
    fn every_official_example_round_trips() {
        let mut failures = Vec::new();
        let mut checked = 0;
        let mut kinds: Vec<_> = fs::read_dir(examples_dir())
            .expect("the examples directory exists")
            .map(|entry| entry.expect("a directory entry").path())
            .collect();
        kinds.sort();
        for dir in kinds {
            let kind = dir.file_name().unwrap().to_string_lossy().into_owned();
            let mut files: Vec<_> = fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            files.sort();
            for file in files {
                let example: Value =
                    serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
                let name = file.file_name().unwrap().to_string_lossy().into_owned();
                checked += 1;
                match check(&kind, &example) {
                    None => failures.push(format!("{kind}: no mapping")),
                    Some(Err(error)) => failures.push(format!("{kind}/{name}: {error}")),
                    Some(Ok(encoded)) if !json_eq(&encoded, &expected(&kind, &example)) => failures.push(format!(
                        "{kind}/{name}: round trip differs\n  example: {example}\n  encoded: {encoded}"
                    )),
                    Some(Ok(_)) => {}
                }
            }
        }
        assert!(checked >= 131, "found only {checked} examples");
        assert!(
            failures.is_empty(),
            "{} of {checked} examples failed:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    /// Validate `instance` against the definition `name` of the official
    /// 2026-07-28 JSON Schema, and return the validation errors.
    fn schema_errors(name: &str, instance: &Value) -> Vec<String> {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../proto/schema-26-07-28.json");
        let mut schema: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        schema["$ref"] = Value::from(format!("#/$defs/{name}"));
        let validator = jsonschema::validator_for(&schema).expect("the official schema compiles");
        validator
            .iter_errors(instance)
            .map(|error| format!("{name}: {error} at {}", error.instance_path()))
            .collect()
    }

    /// Return a modern result of `method` as tmcp sends it.
    fn modern(method: &str, value: impl Serialize) -> Value {
        let mut value = serde_json::to_value(value).unwrap();
        project_modern_result(
            method,
            &mut value,
            Some(&Implementation::new("srv", "1.0")),
            CacheHints::default(),
        );
        value
    }

    #[test]
    fn modern_output_matches_the_official_schema() {
        let tool = Tool::new("echo", ToolSchema::default()).with_description("Echo");
        let description = ServerDescription::new("srv")
            .with_tools(Some(true))
            .with_extension("io.modelcontextprotocol/tasks", Value::Object(Map::new()));
        let mut request = ClientRequest::call_tool("echo", None, None);
        let meta = request.meta_mut();
        meta.protocol_version = Some(ProtocolVersion::V2026_07_28);
        meta.client_capabilities = Some(Box::new(ClientCapabilities::default().with_elicitation()));
        meta.client_info = Some(Box::new(Implementation::new("client", "1.0")));
        let (method, params) = untagged(serde_json::to_value(&request).unwrap());
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });

        let mut requests = InputRequests::default();
        requests.insert(
            "ask",
            InputRequest::Elicit(Box::new(ElicitRequestParams::Form(
                ElicitRequestFormParams {
                    mode: None,
                    message: "name?".to_owned(),
                    requested_schema: ElicitSchema {
                        schema: None,
                        schema_type: "object".to_owned(),
                        properties: Default::default(),
                        required: None,
                    },
                    task: None,
                    _meta: None,
                },
            ))),
        );
        let cases = [
            (
                "ListToolsResult",
                modern("tools/list", ListToolsResult::new().with_tools(vec![tool])),
            ),
            (
                "CallToolResult",
                modern("tools/call", CallToolResult::new().with_text_content("hi")),
            ),
            (
                "DiscoverResult",
                modern(
                    "server/discover",
                    description.to_discover_result(vec![ProtocolVersion::V2026_07_28]),
                ),
            ),
            (
                "InputRequiredResult",
                modern(
                    "tools/call",
                    InputRequiredResult::new(Some(requests), Some("s".to_owned())),
                ),
            ),
            (
                "ReadResourceResult",
                modern("resources/read", ReadResourceResult::new()),
            ),
            (
                "ListPromptsResult",
                modern("prompts/list", ListPromptsResult::new()),
            ),
            ("CallToolRequest", request),
        ];
        // The validator rejects a legacy-shaped result, so the checks below
        // are live: a modern result must carry `resultType` and, when
        // cacheable, its cache hints.
        assert!(!schema_errors("CallToolResult", &serde_json::json!({"content": []})).is_empty());
        assert!(
            !schema_errors(
                "ListToolsResult",
                &serde_json::json!({"tools": [], "resultType": "complete"})
            )
            .is_empty()
        );

        let errors: Vec<_> = cases
            .iter()
            .flat_map(|(name, instance)| schema_errors(name, instance))
            .collect();
        assert!(errors.is_empty(), "{}", errors.join("\n"));
    }
}
