//! The types of the Tasks extension (`io.modelcontextprotocol/tasks`).
//!
//! A server that runs a request for a long time answers it with a task
//! handle instead of a result, when the client declared the extension on the
//! request. The client then polls `tasks/get`, answers input requests through
//! `tasks/update`, and may cancel the task with `tasks/cancel`. The extension
//! is modern only: a legacy connection never receives a task.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{ErrorObject, InputRequests, ResultType};
use crate::macros::with_open_meta;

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

/// The state that every task carries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    /// The identifier of the task. It is unguessable: a server may treat it
    /// as a bearer token for the task's state.
    #[serde(rename = "taskId")]
    pub task_id: String,
    /// The current status.
    pub status: TaskStatus,
    /// A human-readable message about the current status.
    #[serde(rename = "statusMessage", skip_serializing_if = "Option::is_none")]
    pub status_message: Option<String>,
    /// When the task was created, in ISO 8601.
    #[serde(rename = "createdAt")]
    pub created_at: String,
    /// When the task last changed, in ISO 8601.
    #[serde(rename = "lastUpdatedAt")]
    pub last_updated_at: String,
    /// How long after its creation the server keeps the task, in
    /// milliseconds; `None` for no limit.
    #[serde(rename = "ttlMs")]
    pub ttl_ms: Option<u64>,
    /// The suggested interval between polls, in milliseconds.
    #[serde(rename = "pollIntervalMs", skip_serializing_if = "Option::is_none")]
    pub poll_interval_ms: Option<u64>,
}

/// A task with the details of its status: the outstanding input requests of
/// an `input_required` task, the result of a `completed` task, or the error
/// of a `failed` task.
///
/// It is the result of `tasks/get` and the params of `notifications/tasks`,
/// which carries the full state of a task whose status changed.
#[with_open_meta]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetailedTask {
    /// The state of the task.
    #[serde(flatten)]
    pub task: Task,
    /// The requests that the client must answer through `tasks/update`,
    /// when the task is `input_required`.
    #[serde(rename = "inputRequests", skip_serializing_if = "Option::is_none")]
    pub input_requests: Option<InputRequests>,
    /// The result that the request would have returned, when the task is
    /// `completed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Map<String, Value>>,
    /// The JSON-RPC error of the request, when the task is `failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorObject>,
}

impl DetailedTask {
    /// Return a task with no details beyond its state.
    pub fn new(task: Task) -> Self {
        Self {
            task,
            input_requests: None,
            result: None,
            error: None,
            _meta: None,
            _extra: Default::default(),
        }
    }
}

/// The result that answers a request with a task handle.
#[with_open_meta]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateTaskResult {
    /// Always `task`.
    #[serde(rename = "resultType", default = "task_result_type")]
    pub result_type: ResultType,
    /// The state of the new task.
    #[serde(flatten)]
    pub task: Task,
}

/// The result type of a task handle.
fn task_result_type() -> ResultType {
    ResultType::Task
}

impl CreateTaskResult {
    /// Return the handle of `task`.
    pub fn new(task: Task) -> Self {
        Self {
            result_type: ResultType::Task,
            task,
            _meta: None,
            _extra: Default::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn task_shapes_match_the_extension() {
        let wire = json!({
            "resultType": "task",
            "taskId": "t1",
            "status": "working",
            "createdAt": "2026-01-01T00:00:00Z",
            "lastUpdatedAt": "2026-01-01T00:00:00Z",
            "ttlMs": null,
            "pollIntervalMs": 500
        });
        let created: CreateTaskResult = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(created.result_type, ResultType::Task);
        assert_eq!(serde_json::to_value(&created).unwrap(), wire);

        let completed = json!({
            "taskId": "t1",
            "status": "completed",
            "createdAt": "2026-01-01T00:00:00Z",
            "lastUpdatedAt": "2026-01-01T00:00:01Z",
            "ttlMs": 60000,
            "result": {"content": []}
        });
        let task: DetailedTask = serde_json::from_value(completed.clone()).unwrap();
        assert_eq!(task.task.status, TaskStatus::Completed);
        assert!(task.task.status.is_terminal());
        assert_eq!(serde_json::to_value(&task).unwrap(), completed);
    }
}
