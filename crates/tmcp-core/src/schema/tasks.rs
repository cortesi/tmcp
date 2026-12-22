//! The types of the Tasks extension (`io.modelcontextprotocol/tasks`).
//!
//! A server that runs a request for a long time answers it with a task
//! handle instead of a result, when the client declared the extension on the
//! request. The client then polls `tasks/get`, answers input requests through
//! `tasks/update`, and may cancel the task with `tasks/cancel`. The extension
//! is modern only: a legacy connection never receives a task.

use std::result::Result as StdResult;

use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Map, Value};

use super::{CallToolResult, ErrorObject, InputRequests};
use crate::{Result, macros::with_open_meta};

/// The identifier of the Tasks extension, for capability declarations.
pub const TASKS_EXTENSION: &str = "io.modelcontextprotocol/tasks";

/// The status of a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    /// The request is in progress.
    Working,
    /// The task waits for the client to answer its input requests.
    InputRequired,
    /// The request finished, and the task holds its result.
    Completed,
    /// The request failed with a JSON-RPC error, which the task holds.
    Failed,
    /// The task was cancelled before it finished.
    Cancelled,
}

impl TaskStatus {
    /// Return whether the status is final: completed, failed, or cancelled.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// The status of a task, with the data that belongs to it.
///
/// On the wire, `status` names the variant, and the data sits beside it. A
/// payload whose data does not belong to its status does not decode.
#[derive(Debug, Clone, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum TaskState {
    /// The request is in progress.
    Working,
    /// The task waits for the client to answer its input requests.
    InputRequired {
        /// The requests that the client must answer through `tasks/update`.
        input_requests: InputRequests,
    },
    /// The request finished.
    Completed {
        /// The result that the request would have returned.
        result: Map<String, Value>,
    },
    /// The request failed.
    Failed {
        /// The JSON-RPC error of the request.
        error: ErrorObject,
    },
    /// The task was cancelled before it finished.
    Cancelled,
}

impl TaskState {
    /// Return the state of a task whose tool call finished with `result`.
    ///
    /// # Errors
    ///
    /// Returns an error if `result` cannot be serialized.
    pub fn completed(result: CallToolResult) -> Result<Self> {
        let result = serde_json::to_value(result).and_then(serde_json::from_value)?;
        Ok(Self::Completed { result })
    }
}

impl<'de> Deserialize<'de> for TaskState {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> StdResult<Self, D::Error> {
        /// The fields of every status.
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Wire {
            /// The status.
            status: TaskStatus,
            /// The data of `input_required`.
            #[serde(default)]
            input_requests: Option<InputRequests>,
            /// The data of `completed`.
            #[serde(default)]
            result: Option<Map<String, Value>>,
            /// The data of `failed`.
            #[serde(default)]
            error: Option<ErrorObject>,
        }
        let wire = Wire::deserialize(deserializer)?;
        match (wire.status, wire.input_requests, wire.result, wire.error) {
            (TaskStatus::Working, None, None, None) => Ok(Self::Working),
            (TaskStatus::InputRequired, Some(input_requests), None, None) => {
                Ok(Self::InputRequired { input_requests })
            }
            (TaskStatus::Completed, None, Some(result), None) => Ok(Self::Completed { result }),
            (TaskStatus::Failed, None, None, Some(error)) => Ok(Self::Failed { error }),
            (TaskStatus::Cancelled, None, None, None) => Ok(Self::Cancelled),
            (status, ..) => Err(de::Error::custom(format!(
                "the task fields do not match the status {status:?}"
            ))),
        }
    }
}

/// A task: the handle that answers a request, the result of `tasks/get`, and
/// the params of `notifications/tasks`.
#[with_open_meta]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    /// The identifier of the task. It is unguessable: a server may treat it
    /// as a bearer token for the task's state.
    pub task_id: String,
    /// The current status, with its data.
    #[serde(flatten)]
    pub state: TaskState,
    /// A human-readable message about the current status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_message: Option<String>,
    /// When the task was created, in ISO 8601.
    pub created_at: String,
    /// When the task last changed, in ISO 8601.
    pub last_updated_at: String,
    /// How long after its creation the server keeps the task, in
    /// milliseconds; `None` for no limit.
    pub ttl_ms: Option<u64>,
    /// The suggested interval between polls, in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poll_interval_ms: Option<u64>,
}

impl Task {
    /// Create a task that the server keeps without a limit, with the time of
    /// its creation and of its last change in ISO 8601.
    pub fn new(
        task_id: impl Into<String>,
        state: TaskState,
        created_at: impl Into<String>,
        last_updated_at: impl Into<String>,
    ) -> Self {
        Self {
            task_id: task_id.into(),
            state,
            status_message: None,
            created_at: created_at.into(),
            last_updated_at: last_updated_at.into(),
            ttl_ms: None,
            poll_interval_ms: None,
            _meta: None,
            _extra: Map::new(),
        }
    }

    /// Return the current status.
    pub fn status(&self) -> TaskStatus {
        match self.state {
            TaskState::Working => TaskStatus::Working,
            TaskState::InputRequired { .. } => TaskStatus::InputRequired,
            TaskState::Completed { .. } => TaskStatus::Completed,
            TaskState::Failed { .. } => TaskStatus::Failed,
            TaskState::Cancelled => TaskStatus::Cancelled,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Return the wire form of a task with `fields` beside the common ones.
    fn wire(fields: Value) -> Value {
        let mut task = json!({
            "taskId": "t1",
            "createdAt": "2026-01-01T00:00:00Z",
            "lastUpdatedAt": "2026-01-01T00:00:01Z",
            "ttlMs": null,
            "pollIntervalMs": 500,
            "_meta": {"k": 1},
            "x-vendor": 1
        });
        let Value::Object(fields) = fields else {
            panic!("the fields are an object")
        };
        task.as_object_mut().unwrap().extend(fields);
        task
    }

    #[test]
    fn a_task_round_trips_in_every_status() {
        for (fields, status) in [
            (json!({"status": "working"}), TaskStatus::Working),
            (
                json!({"status": "input_required", "inputRequests": {"r": {"method": "roots/list"}}}),
                TaskStatus::InputRequired,
            ),
            (
                json!({"status": "completed", "result": {"content": []}}),
                TaskStatus::Completed,
            ),
            (
                json!({"status": "failed", "error": {"code": -32603, "message": "broken"}}),
                TaskStatus::Failed,
            ),
            (json!({"status": "cancelled"}), TaskStatus::Cancelled),
        ] {
            let wire = wire(fields);
            let task: Task = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(task.status(), status);
            assert_eq!(task._meta.as_ref().unwrap()["k"], 1);
            assert_eq!(serde_json::to_value(&task).unwrap(), wire);
        }
    }

    #[test]
    fn a_payload_that_disagrees_with_its_status_does_not_decode() {
        for fields in [
            json!({"status": "completed"}),
            json!({"status": "failed", "result": {}}),
            json!({"status": "input_required"}),
            json!({"status": "working", "result": {}}),
            json!({"status": "paused"}),
        ] {
            assert!(
                serde_json::from_value::<Task>(wire(fields.clone())).is_err(),
                "{fields}"
            );
        }
    }
}
