//! The server that the MCP conformance suite tests, over HTTP.
//!
//! The suite prescribes the names and the answers of the tools, prompts, and
//! resources. Together they use most of the server API: tools from macros,
//! both ways to ask the client for input, tasks, prompts, resources,
//! completion, and cache hints.
//!
//! Run with:
//!   cargo run --example conformance_server -- --port 3000

use std::{collections::HashMap, time::Duration};

use async_trait::async_trait;
use clap::Parser;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tmcp::{
    Error, Result, Server, ServerCtx, ServerHandler, TaskStore, ToolError, ToolResult,
    delegate_server_handler, mcp_server,
    schema::{
        ArgumentInfo, BlobResourceContents, BooleanSchema, CacheHints, CacheScope,
        CallToolResponse, CallToolResult, CompleteContext, CompleteResult, CompletionInfo,
        ContentBlock, CreateMessageParams, CreateMessageResult, Cursor, ElicitAction,
        ElicitRequestParams, ElicitResult, ElicitSchema, ElicitValue, EnumOption, GetPromptResult,
        InputRequest, InputRequests, InputRequiredResult, InputResponses, LegacyTitledEnumSchema,
        ListPromptsResult, ListResourceTemplatesResult, ListResourcesResult, ListRootsResult,
        LoggingLevel, NumberSchema, OneOrMany, Prompt, PromptArgument, PromptMessage,
        ReadResourceResult, Reference, Resource, ResourceContents, ResourceTemplate,
        SamplingMessageContentBlock, ServerDescription, ServerNotification, StringSchema, Task,
        TextResourceContents, TitledMultiSelectEnumSchema, TitledSingleSelectEnumSchema,
        UntitledMultiSelectEnumSchema, UntitledSingleSelectEnumSchema,
    },
    tool_params,
};
use tmcp_http::ServerHttpExt;
use tokio::{signal, time::sleep};
use tracing_subscriber::fmt;

/// A PNG image of one pixel.
const PIXEL_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==";
/// A WAV file without samples.
const SILENT_WAV: &str = "UklGRiYAAABXQVZFZm10IBAAAAABAAEAQB8AAAB9AAACABAAZGF0YQIAAAA=";

/// The tools of the server.
struct Tools {
    /// The tasks that the tools started.
    tasks: TaskStore,
}

/// Parameters of `test_header_param`.
#[tool_params]
struct HeaderParams {
    /// The region that runs the request. The client mirrors it into the
    /// `Mcp-Param-Region` header, for routing without the body.
    #[mcp(header = "Region")]
    region: String,
}

/// Parameters of `slow_compute`.
#[tool_params]
struct ComputeParams {
    /// How long the work takes.
    seconds: u64,
    /// A label for the result.
    #[serde(default)]
    label: Option<String>,
}

/// The state of `test_input_required_result_multi_round` between two rounds.
#[derive(Serialize, Deserialize)]
enum Round {
    /// The client was asked for a name.
    Name,
    /// The client was asked for a color.
    Color {
        /// The name from the round before.
        name: String,
    },
}

#[mcp_server(
    get_task_fn = get_task,
    update_task_fn = update_task,
    cancel_task_fn = cancel_task
)]
impl Tools {
    // Content

    #[tool(read_only)]
    /// Return text.
    async fn test_simple_text(&self) -> ToolResult {
        Ok(text("This is a simple text response for testing."))
    }

    #[tool(read_only)]
    /// Return an image.
    async fn test_image_content(&self) -> ToolResult {
        Ok(CallToolResult::new().with_content(ContentBlock::image(PIXEL_PNG, "image/png")))
    }

    #[tool(read_only)]
    /// Return audio.
    async fn test_audio_content(&self) -> ToolResult {
        Ok(CallToolResult::new().with_content(ContentBlock::audio(SILENT_WAV, "audio/wav")))
    }

    #[tool(read_only)]
    /// Return an embedded resource.
    async fn test_embedded_resource(&self) -> ToolResult {
        let resource = text_resource(
            "test://embedded-resource",
            "text/plain",
            "This is an embedded resource content.",
        );
        Ok(CallToolResult::new().with_content(ContentBlock::resource(resource)))
    }

    #[tool(read_only)]
    /// Return text, an image, and a resource.
    async fn test_multiple_content_types(&self) -> ToolResult {
        let resource = text_resource(
            "test://mixed-content-resource",
            "application/json",
            json!({"test": "data", "value": 123}).to_string(),
        );
        Ok(text("Multiple content types test:")
            .with_content(ContentBlock::image(PIXEL_PNG, "image/png"))
            .with_content(ContentBlock::resource(resource)))
    }

    #[tool(read_only)]
    /// Fail with a tool error.
    async fn test_error_handling(&self) -> ToolResult {
        Err(ToolError::internal(
            "This tool intentionally returns an error for testing",
        ))
    }

    #[tool(read_only, input_schema = contact_schema())]
    /// Accept a contact, under a schema that only JSON Schema 2020-12 can
    /// express.
    async fn json_schema_2020_12_tool(
        &self,
        name: Option<String>,
        address: Option<Value>,
    ) -> ToolResult {
        let contact = json!({"name": name, "address": address});
        Ok(text(format!("JSON Schema 2020-12 tool called: {contact}")))
    }

    #[tool(read_only)]
    /// Return the region that the request names in its body and in a header.
    async fn test_header_param(&self, params: HeaderParams) -> ToolResult {
        Ok(text(format!("Region: {}", params.region)))
    }

    // Notifications

    #[tool(read_only)]
    /// Report progress three times.
    async fn test_tool_with_progress(&self, ctx: &ServerCtx) -> ToolResult {
        for step in ["Started", "Halfway", "Finished"] {
            ctx.send_progress_with_total(step, 3.0);
        }
        Ok(text("The tool reported its progress."))
    }

    #[tool(read_only)]
    /// Write three log messages.
    async fn test_tool_with_logging(&self, ctx: &ServerCtx) -> ToolResult {
        for message in [
            "Tool execution started",
            "Tool processing data",
            "Tool execution completed",
        ] {
            ctx.send_log(LoggingLevel::Info, message)?;
        }
        Ok(text("The tool wrote its log."))
    }

    #[tool(read_only)]
    /// Write a log message, which only a request with a log level receives.
    async fn test_logging_tool(&self, ctx: &ServerCtx) -> ToolResult {
        ctx.send_log(LoggingLevel::Info, "A message of the logging tool")?;
        Ok(text("The tool wrote its log."))
    }

    #[tool]
    /// Announce a change of the tool list.
    async fn test_trigger_tool_change(&self, ctx: &ServerCtx) -> ToolResult {
        ctx.notify(ServerNotification::tool_list_changed())?;
        Ok(text("The server announced a change of its tools."))
    }

    #[tool]
    /// Announce a change of the prompt list.
    async fn test_trigger_prompt_change(&self, ctx: &ServerCtx) -> ToolResult {
        ctx.notify(ServerNotification::prompt_list_changed())?;
        Ok(text("The server announced a change of its prompts."))
    }

    // Client input, held: the handler waits for the answer.

    #[tool(flat)]
    /// Ask the client to sample a model.
    async fn test_sampling(
        &self,
        ctx: &ServerCtx,
        /// The prompt for the model
        prompt: String,
    ) -> ToolResult {
        let params = CreateMessageParams::user_message(prompt).with_max_tokens(100);
        let sample = ctx.create_message(params).await?;
        Ok(text(format!("LLM response: {}", sampled_text(&sample))))
    }

    #[tool]
    /// Sample a model, which a client without sampling cannot do.
    async fn test_missing_capability(&self, ctx: &ServerCtx) -> ToolResult {
        let params = CreateMessageParams::user_message("Say hello").with_max_tokens(10);
        let sample = ctx.create_message(params).await?;
        Ok(text(sampled_text(&sample)))
    }

    #[tool(flat)]
    /// Ask the user a question.
    async fn test_elicitation(
        &self,
        ctx: &ServerCtx,
        /// The question for the user
        message: String,
    ) -> ToolResult {
        let schema = ElicitSchema::new().with_required(
            "response",
            StringSchema::new().with_description("The answer of the user"),
        );
        let answer = ctx
            .elicit(ElicitRequestParams::form(message, schema))
            .await?;
        Ok(user_response(&answer))
    }

    #[tool]
    /// Ask the user a question while the response stream stays open.
    async fn test_streaming_elicitation(&self, ctx: &ServerCtx) -> ToolResult {
        let answer = ctx.elicit(confirm_form("ok", "Continue?")).await?;
        Ok(user_response(&answer))
    }

    #[tool]
    /// Ask for one value of each type, each with a default.
    async fn test_elicitation_sep1034_defaults(&self, ctx: &ServerCtx) -> ToolResult {
        let schema = ElicitSchema::new()
            .with_optional("name", StringSchema::new().with_default("John Doe"))
            .with_optional("age", NumberSchema::integer().with_default(30))
            .with_optional("score", NumberSchema::new().with_default(95.5))
            .with_optional(
                "status",
                UntitledSingleSelectEnumSchema::new(["active", "inactive", "pending"])
                    .with_default("active"),
            )
            .with_optional("verified", BooleanSchema::new().with_default(true));
        let form = ElicitRequestParams::form("Review the default values", schema);
        Ok(user_response(&ctx.elicit(form).await?))
    }

    #[tool]
    /// Ask for a choice in each form that a schema can express.
    async fn test_elicitation_sep1330_enums(&self, ctx: &ServerCtx) -> ToolResult {
        let names = ["option1", "option2", "option3"];
        let schema = ElicitSchema::new()
            .with_optional("untitledSingle", UntitledSingleSelectEnumSchema::new(names))
            .with_optional(
                "titledSingle",
                TitledSingleSelectEnumSchema::new([
                    EnumOption::new("value1", "First Option"),
                    EnumOption::new("value2", "Second Option"),
                    EnumOption::new("value3", "Third Option"),
                ]),
            )
            .with_optional(
                "legacyEnum",
                LegacyTitledEnumSchema::new([
                    EnumOption::new("opt1", "Option One"),
                    EnumOption::new("opt2", "Option Two"),
                    EnumOption::new("opt3", "Option Three"),
                ]),
            )
            .with_optional(
                "untitledMulti",
                UntitledMultiSelectEnumSchema::new(names)
                    .with_min_items(1)
                    .with_max_items(3),
            )
            .with_optional(
                "titledMulti",
                TitledMultiSelectEnumSchema::new([
                    EnumOption::new("value1", "First Choice"),
                    EnumOption::new("value2", "Second Choice"),
                    EnumOption::new("value3", "Third Choice"),
                ])
                .with_min_items(1)
                .with_max_items(3),
            );
        let form = ElicitRequestParams::form("Make your choices", schema);
        Ok(user_response(&ctx.elicit(form).await?))
    }

    // Client input, explicit: the handler returns what it needs, and runs
    // again with the answers. It holds nothing between the two calls.

    #[tool]
    /// Ask for a name, and greet it.
    async fn test_input_required_result_elicitation(&self, ctx: &ServerCtx) -> ToolResult {
        let Some(answer) = ctx.input::<ElicitResult>("user_name")? else {
            Err(InputRequiredResult::new().elicit("user_name", name_form()))?
        };
        Ok(text(format!("Hello, {}!", accepted_text(answer, "name")?)))
    }

    #[tool]
    /// Ask the model of the client a question.
    async fn test_input_required_result_sampling(&self, ctx: &ServerCtx) -> ToolResult {
        let Some(sample) = ctx.input::<CreateMessageResult>("capital_question")? else {
            let question = CreateMessageParams::user_message("What is the capital of France?")
                .with_max_tokens(100);
            Err(InputRequiredResult::new().create_message("capital_question", question))?
        };
        Ok(text(sampled_text(&sample)))
    }

    #[tool]
    /// Ask for the roots of the client.
    async fn test_input_required_result_list_roots(&self, ctx: &ServerCtx) -> ToolResult {
        let Some(answer) = ctx.input::<ListRootsResult>("client_roots")? else {
            Err(InputRequiredResult::new().list_roots("client_roots"))?
        };
        let uris: Vec<_> = answer.roots.into_iter().map(|root| root.uri).collect();
        Ok(text(format!("Client roots: {}", uris.join(", "))))
    }

    #[tool]
    /// Ask for a confirmation, with state for the next round.
    async fn test_input_required_result_request_state(
        &self,
        ctx: &ServerCtx,
    ) -> Result<CallToolResult> {
        confirm_with_state(ctx, "state-ok")
    }

    #[tool]
    /// Ask for a confirmation, with state that the client must not change.
    async fn test_input_required_result_tampered_state(
        &self,
        ctx: &ServerCtx,
    ) -> Result<CallToolResult> {
        confirm_with_state(ctx, "integrity-ok")
    }

    #[tool]
    /// Ask for a name, a greeting, and the roots in one round.
    async fn test_input_required_result_multiple_inputs(
        &self,
        ctx: &ServerCtx,
    ) -> Result<CallToolResult> {
        let (Some(name), Some(greeting), Some(answer)) = (
            ctx.input::<ElicitResult>("user_name")?,
            ctx.input::<CreateMessageResult>("greeting")?,
            ctx.input::<ListRootsResult>("client_roots")?,
        ) else {
            let greeting =
                CreateMessageParams::user_message("Generate a greeting").with_max_tokens(50);
            return Err(InputRequiredResult::new()
                .elicit("user_name", name_form())
                .create_message("greeting", greeting)
                .list_roots("client_roots")
                .with_state(&"multiple-inputs")?
                .into());
        };
        Ok(text(format!(
            "{} {}: {} roots",
            sampled_text(&greeting),
            accepted_text(name, "name")?,
            answer.roots.len()
        )))
    }

    #[tool]
    /// Ask for a name and then for a color. The state carries the name.
    async fn test_input_required_result_multi_round(
        &self,
        ctx: &ServerCtx,
    ) -> Result<CallToolResult> {
        let name = match input_state(ctx)? {
            Some(Round::Color { name }) => match ctx.input::<ElicitResult>("step2")? {
                Some(answer) => {
                    let color = accepted_text(answer, "color")?;
                    return Ok(text(format!("{name} likes {color}.")));
                }
                None => Some(name),
            },
            Some(Round::Name) => ctx
                .input::<ElicitResult>("step1")?
                .map(|answer| accepted_text(answer, "name"))
                .transpose()?,
            None => None,
        };
        let request = InputRequiredResult::new();
        let request = match name {
            Some(name) => request
                .elicit("step2", text_form("color", "What is your favorite color?"))
                .with_state(&Round::Color { name })?,
            None => request
                .elicit("step1", name_form())
                .with_state(&Round::Name)?,
        };
        Err(request.into())
    }

    #[tool]
    /// Ask for each input that the client can give.
    async fn test_input_required_result_capabilities(&self, ctx: &ServerCtx) -> ToolResult {
        if ctx.input_responses().is_some() {
            return Ok(text("The client answered."));
        }
        let client = ctx.client_capabilities().cloned().unwrap_or_default();
        let mut request = InputRequiredResult::new();
        if client.elicitation.is_some() {
            request = request.elicit("user_name", name_form());
        }
        if client.sampling.is_some() {
            let greeting =
                CreateMessageParams::user_message("Generate a greeting").with_max_tokens(50);
            request = request.create_message("greeting", greeting);
        }
        if request.input_requests.is_empty() {
            return Ok(text("The client can give no input."));
        }
        Err(request.into())
    }

    // Tasks

    #[tool(read_only, flat)]
    /// Greet a name, always at once.
    async fn greet(
        &self,
        /// The name to greet
        name: String,
    ) -> ToolResult {
        Ok(text(format!("Hello, {name}!")))
    }

    #[tool(read_only)]
    /// Work for some seconds: as a task when the client accepts one.
    async fn slow_compute(
        &self,
        ctx: &ServerCtx,
        params: ComputeParams,
    ) -> Result<CallToolResponse> {
        let work = async move {
            sleep(Duration::from_secs(params.seconds)).await;
            let label = params.label.as_deref().unwrap_or("slow_compute");
            Ok(text(format!("{label} took {} seconds.", params.seconds)))
        };
        if ctx.accepts_tasks() {
            Ok(self.tasks.spawn(ctx, |_| work)?.into())
        } else {
            Ok(work.await?.into())
        }
    }

    #[tool]
    /// Run a task that completes with a tool error. It needs a client that
    /// accepts tasks.
    async fn failing_job(&self, ctx: &ServerCtx) -> Result<CallToolResponse> {
        let task = self.tasks.spawn(ctx, async |_| {
            sleep(Duration::from_secs(1)).await;
            Ok(text("The job failed.").with_is_error(true))
        })?;
        Ok(task.into())
    }

    #[tool]
    /// Run a task that fails with a protocol error.
    async fn protocol_error_job(&self, ctx: &ServerCtx) -> Result<CallToolResponse> {
        let task = self.tasks.spawn(ctx, async |_| {
            Err::<CallToolResult, _>(Error::InternalError("the job broke".to_owned()))
        })?;
        Ok(task.into())
    }

    #[tool(destructive, flat)]
    /// Delete a file after the user confirms it.
    async fn confirm_delete(
        &self,
        ctx: &ServerCtx,
        /// The file to delete
        filename: String,
    ) -> Result<CallToolResponse> {
        let form = confirm_form("confirm", format!("Delete {filename}?"));
        let report = move |answer: &ElicitResult| {
            let outcome = if confirmed(answer, "confirm") {
                "Deleted"
            } else {
                "Kept"
            };
            text(format!("{outcome} {filename}."))
        };
        if !ctx.accepts_tasks() {
            return Ok(report(&ctx.elicit(form).await?).into());
        }
        let task = self.tasks.spawn(ctx, async move |task| {
            let mut requests = InputRequests::default();
            requests.insert("confirm", InputRequest::Elicit(Box::new(form)));
            let answers = task.ask(requests).await?;
            Ok(report(&task_answer(&answers, "confirm")?))
        })?;
        Ok(task.into())
    }

    #[tool]
    /// Run a task that waits for two answers at once.
    async fn multi_input(&self, ctx: &ServerCtx) -> Result<CallToolResponse> {
        let task = self.tasks.spawn(ctx, async |task| {
            let confirm = confirm_form("confirm", "Shall the task continue?");
            let mut requests = InputRequests::default();
            requests.insert("name", InputRequest::Elicit(Box::new(name_form())));
            requests.insert("confirm", InputRequest::Elicit(Box::new(confirm)));
            let answers = task.ask(requests).await?;
            let name = accepted_text(task_answer(&answers, "name")?, "name")?;
            let confirmed = confirmed(&task_answer(&answers, "confirm")?, "confirm");
            Ok(text(format!("{name} confirmed: {confirmed}")))
        })?;
        Ok(task.into())
    }

    #[tool]
    /// Ask for a name first, and then greet it in a task.
    async fn test_tool_with_task(&self, ctx: &ServerCtx) -> Result<CallToolResponse> {
        let Some(answer) = ctx.input::<ElicitResult>("user_name")? else {
            return Err(InputRequiredResult::new()
                .elicit("user_name", name_form())
                .into());
        };
        let name = accepted_text(answer, "name")?;
        let task = self
            .tasks
            .spawn(ctx, async move |_| Ok(text(format!("Hello, {name}!"))))?;
        Ok(task.into())
    }

    /// Return the state of a task.
    async fn get_task(&self, ctx: &ServerCtx, task_id: String) -> Result<Task> {
        self.tasks.get(ctx, &task_id)
    }

    /// Answer the input requests of a task.
    async fn update_task(
        &self,
        ctx: &ServerCtx,
        task_id: String,
        input_responses: InputResponses,
    ) -> Result<()> {
        self.tasks.update(ctx, &task_id, input_responses)
    }

    /// Cancel a task.
    async fn cancel_task(&self, ctx: &ServerCtx, task_id: String) -> Result<()> {
        self.tasks.cancel(ctx, &task_id)
    }
}

/// The server: the tools, with prompts, resources, and completion.
struct ConformanceServer {
    /// Handles every request that the server does not handle itself.
    tools: Tools,
}

#[delegate_server_handler(self.tools)]
#[async_trait]
impl ServerHandler for ConformanceServer {
    async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
        Ok(ServerDescription::new("conformance_server")
            .with_version(env!("CARGO_PKG_VERSION"))
            .with_instructions("The fixtures of the MCP conformance suite.")
            .with_tools_list_changed()
            .with_prompts_list_changed()
            .with_resources_subscribe()
            .with_completions()
            .with_logging()
            .with_tasks())
    }

    async fn list_prompts(
        &self,
        _ctx: &ServerCtx,
        _cursor: Option<Cursor>,
    ) -> Result<ListPromptsResult> {
        let argument = |name: &str, description: &str| {
            PromptArgument::new(name)
                .with_description(description)
                .with_required(true)
        };
        Ok(ListPromptsResult::new().with_prompts([
            Prompt::new("test_simple_prompt").with_description("A prompt without arguments"),
            Prompt::new("test_prompt_with_arguments")
                .with_description("A prompt with two arguments")
                .with_argument(argument("arg1", "The first argument"))
                .with_argument(argument("arg2", "The second argument")),
            Prompt::new("test_prompt_with_embedded_resource")
                .with_description("A prompt with an embedded resource")
                .with_argument(argument("resourceUri", "The URI of the resource")),
            Prompt::new("test_prompt_with_image").with_description("A prompt with an image"),
            Prompt::new("test_input_required_result_prompt")
                .with_description("A prompt that asks the user for its context"),
        ]))
    }

    async fn get_prompt(
        &self,
        ctx: &ServerCtx,
        name: String,
        arguments: Option<HashMap<String, String>>,
    ) -> Result<GetPromptResult> {
        let argument = |name: &str| {
            arguments
                .as_ref()
                .and_then(|arguments| arguments.get(name))
                .ok_or_else(|| Error::InvalidParams(format!("the argument `{name}` is missing")))
        };
        let prompt = GetPromptResult::new();
        Ok(match name.as_str() {
            "test_simple_prompt" => prompt.with_message(PromptMessage::user_text(
                "This is a simple prompt for testing.",
            )),
            "test_prompt_with_arguments" => {
                let (arg1, arg2) = (argument("arg1")?, argument("arg2")?);
                prompt.with_message(PromptMessage::user_text(format!(
                    "Prompt with arguments: arg1='{arg1}', arg2='{arg2}'"
                )))
            }
            "test_prompt_with_embedded_resource" => {
                let resource = text_resource(
                    argument("resourceUri")?,
                    "text/plain",
                    "Embedded resource content for testing.",
                );
                prompt
                    .with_message(PromptMessage::user(ContentBlock::resource(resource)))
                    .with_message(PromptMessage::user_text(
                        "Please process the embedded resource above.",
                    ))
            }
            "test_prompt_with_image" => prompt
                .with_message(PromptMessage::user(ContentBlock::image(
                    PIXEL_PNG,
                    "image/png",
                )))
                .with_message(PromptMessage::user_text("Please analyze the image above.")),
            "test_input_required_result_prompt" => {
                let Some(answer) = ctx.input::<ElicitResult>("user_context")? else {
                    let form = text_form("context", "What context should the prompt use?");
                    return Err(InputRequiredResult::new()
                        .elicit("user_context", form)
                        .into());
                };
                let context = accepted_text(answer, "context")?;
                prompt.with_message(PromptMessage::user_text(format!(
                    "Prompt with context: {context}"
                )))
            }
            _ => return Err(Error::PromptNotFound(name)),
        })
    }

    async fn list_resources(
        &self,
        _ctx: &ServerCtx,
        _cursor: Option<Cursor>,
    ) -> Result<ListResourcesResult> {
        Ok(ListResourcesResult::new().with_resources([
            Resource::new("static-text", "test://static-text")
                .with_description("A text that never changes")
                .with_mime_type("text/plain"),
            Resource::new("static-binary", "test://static-binary")
                .with_description("An image that never changes")
                .with_mime_type("image/png"),
            Resource::new("watched-resource", "test://watched-resource")
                .with_description("A text to subscribe to")
                .with_mime_type("text/plain"),
        ]))
    }

    async fn list_resource_templates(
        &self,
        _ctx: &ServerCtx,
        _cursor: Option<Cursor>,
    ) -> Result<ListResourceTemplatesResult> {
        let template = ResourceTemplate::new("template-data", "test://template/{id}/data")
            .with_description("The data of an ID")
            .with_mime_type("application/json");
        Ok(ListResourceTemplatesResult::new().with_resource_template(template))
    }

    async fn read_resource(&self, _ctx: &ServerCtx, uri: String) -> Result<ReadResourceResult> {
        let contents = match uri.as_str() {
            "test://static-text" => text_resource(
                &uri,
                "text/plain",
                "This is the content of the static text resource.",
            ),
            "test://static-binary" => ResourceContents::Blob(
                BlobResourceContents::new(&uri, PIXEL_PNG).with_mime_type("image/png"),
            ),
            "test://watched-resource" => {
                let contents = text_resource(&uri, "text/plain", "Watched resource content.");
                // The content can change at any time, so a client must ask
                // again.
                return Ok(ReadResourceResult::new()
                    .with_content(contents)
                    .with_cache(0, CacheScope::Private));
            }
            _ => {
                let id = uri
                    .strip_prefix("test://template/")
                    .and_then(|rest| rest.strip_suffix("/data"))
                    .ok_or_else(|| Error::ResourceNotFound { uri: uri.clone() })?;
                let data = json!({
                    "id": id,
                    "templateTest": true,
                    "data": format!("Data for ID: {id}"),
                });
                text_resource(&uri, "application/json", data.to_string())
            }
        };
        Ok(ReadResourceResult::new().with_content(contents))
    }

    async fn complete(
        &self,
        _ctx: &ServerCtx,
        reference: Reference,
        argument: ArgumentInfo,
        _context: Option<CompleteContext>,
    ) -> Result<CompleteResult> {
        let candidates: &[&str] = match reference {
            Reference::Prompt(prompt) if prompt.name == "test_prompt_with_arguments" => {
                &["paris", "park", "party"]
            }
            Reference::Prompt(_) => &[],
            Reference::Resource(_) => &["1", "2", "3"],
        };
        let values: Vec<_> = candidates
            .iter()
            .filter(|candidate| candidate.starts_with(&argument.value))
            .map(ToString::to_string)
            .collect();
        Ok(CompleteResult {
            completion: CompletionInfo {
                total: Some(values.len() as i64),
                has_more: Some(false),
                values,
            },
            _meta: None,
            _extra: Default::default(),
        })
    }
}

/// Return a tool result with one text.
fn text(text: impl Into<String>) -> CallToolResult {
    CallToolResult::new().with_text_content(text)
}

/// Return the contents of a text resource.
fn text_resource(uri: &str, mime_type: &str, text: impl Into<String>) -> ResourceContents {
    ResourceContents::Text(TextResourceContents::new(uri, text).with_mime_type(mime_type))
}

/// Return a form with one required text field.
fn text_form(field: &str, message: &str) -> ElicitRequestParams {
    ElicitRequestParams::form(
        message,
        ElicitSchema::new().with_required(field, StringSchema::new()),
    )
}

/// Return a form that asks for a name.
fn name_form() -> ElicitRequestParams {
    text_form("name", "What is your name?")
}

/// Return a form with one required yes-or-no field.
fn confirm_form(field: &str, message: impl Into<String>) -> ElicitRequestParams {
    ElicitRequestParams::form(
        message,
        ElicitSchema::new().with_required(field, BooleanSchema::new()),
    )
}

/// Return the text in `field` of a form that the user accepted.
fn accepted_text(answer: ElicitResult, field: &str) -> Result<String> {
    match answer.content.and_then(|mut content| content.remove(field)) {
        Some(ElicitValue::String(value)) if answer.action == ElicitAction::Accept => Ok(value),
        _ => Err(Error::InvalidParams(format!("the user gave no `{field}`"))),
    }
}

/// Return whether the user accepted a form with a yes in `field`.
fn confirmed(answer: &ElicitResult, field: &str) -> bool {
    let value = answer
        .content
        .as_ref()
        .and_then(|content| content.get(field));
    answer.action == ElicitAction::Accept && matches!(value, Some(ElicitValue::Boolean(true)))
}

/// Report the answer of the user to a form.
fn user_response(answer: &ElicitResult) -> CallToolResult {
    let answer = json!(answer);
    text(format!(
        "User response: action={}, content={}",
        answer["action"].as_str().unwrap_or_default(),
        answer["content"]
    ))
}

/// Return the text of a sampled message.
fn sampled_text(sample: &CreateMessageResult) -> String {
    let text = |block: &SamplingMessageContentBlock| match block {
        SamplingMessageContentBlock::Text(content) => Some(content.text.clone()),
        _ => None,
    };
    let content: &OneOrMany<_> = &sample.message.content;
    content.iter().filter_map(text).collect()
}

/// Decode the state that a retry of the request carries.
fn input_state<S: DeserializeOwned>(ctx: &ServerCtx) -> Result<Option<S>> {
    ctx.request_state()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| Error::InputExpired(format!("the request state is invalid: {error}")))
}

/// Ask for a confirmation with `outcome` as the state, and return the state
/// that comes back.
fn confirm_with_state(ctx: &ServerCtx, outcome: &str) -> Result<CallToolResult> {
    match (
        input_state::<String>(ctx)?,
        ctx.input::<ElicitResult>("confirm")?,
    ) {
        (Some(state), Some(answer)) if confirmed(&answer, "ok") => Ok(text(state)),
        _ => Err(InputRequiredResult::new()
            .elicit("confirm", confirm_form("ok", "Please confirm"))
            .with_state(&outcome)?
            .into()),
    }
}

/// Return the answer to the form that a task asked under `key`.
fn task_answer(answers: &InputResponses, key: &str) -> Result<ElicitResult> {
    answers
        .elicit(key)
        .ok_or_else(|| Error::InvalidParams(format!("the form `{key}` has no answer")))?
        .map_err(|error| Error::InvalidParams(format!("the answer to `{key}`: {error}")))
}

/// A schema with a definition, an anchor, a combinator, and a condition.
fn contact_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "$defs": {
            "address": {
                "$anchor": "addressDef",
                "type": "object",
                "properties": {
                    "street": {"type": "string"},
                    "city": {"type": "string"}
                }
            }
        },
        "properties": {
            "name": {"type": "string"},
            "address": {"$ref": "#/$defs/address"},
            "contactMethod": {"type": "string", "enum": ["phone", "email"]},
            "phone": {"type": "string"},
            "email": {"type": "string"}
        },
        "allOf": [{"anyOf": [{"required": ["phone"]}, {"required": ["email"]}]}],
        "if": {
            "properties": {"contactMethod": {"const": "phone"}},
            "required": ["contactMethod"]
        },
        "then": {"required": ["phone"]},
        "else": {"required": ["email"]},
        "additionalProperties": false
    })
}

/// Command-line arguments.
#[derive(Parser)]
#[command(about = "MCP server for the server scenarios of the conformance suite")]
struct Args {
    /// The port to listen on; 0 picks a free one
    #[arg(short, long, default_value_t = 3000)]
    port: u16,
}

#[tokio::main]
async fn main() -> Result<()> {
    fmt::init();
    let args = Args::parse();
    // A modern client can send each request to a new handler, so the handlers
    // share the tasks.
    let tasks = TaskStore::new().with_poll_interval(Duration::from_millis(200));
    let server = Server::new(move || ConformanceServer {
        tools: Tools {
            tasks: tasks.clone(),
        },
    })
    .with_cache_hints(CacheHints {
        ttl_ms: 60_000,
        scope: CacheScope::Public,
    })
    .serve_http(format!("127.0.0.1:{}", args.port))
    .await?;
    println!("{}", server.endpoint_addr().unwrap_or_default());
    signal::ctrl_c().await?;
    server.stop().await
}
