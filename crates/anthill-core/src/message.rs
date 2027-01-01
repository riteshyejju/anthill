use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::str::FromStr;
use uuid::Uuid;

use crate::error::AnthillError;

/// Typed event kinds carried on `trail.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    #[serde(rename = "task.assign")]
    TaskAssign,
    #[serde(rename = "task.claim")]
    TaskClaim,
    #[serde(rename = "task.progress")]
    TaskProgress,
    #[serde(rename = "task.handoff")]
    TaskHandoff,
    #[serde(rename = "task.complete")]
    TaskComplete,
    #[serde(rename = "task.fail")]
    TaskFail,
    #[serde(rename = "control.cancel")]
    ControlCancel,
    #[serde(rename = "agent.question")]
    AgentQuestion,
    #[serde(rename = "agent.answer")]
    AgentAnswer,
    #[serde(rename = "file.lease")]
    FileLease,
    #[serde(rename = "agent.heartbeat")]
    AgentHeartbeat,
}

impl fmt::Display for MessageKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::TaskAssign => "task.assign",
            Self::TaskClaim => "task.claim",
            Self::TaskProgress => "task.progress",
            Self::TaskHandoff => "task.handoff",
            Self::TaskComplete => "task.complete",
            Self::TaskFail => "task.fail",
            Self::ControlCancel => "control.cancel",
            Self::AgentQuestion => "agent.question",
            Self::AgentAnswer => "agent.answer",
            Self::FileLease => "file.lease",
            Self::AgentHeartbeat => "agent.heartbeat",
        };
        f.write_str(s)
    }
}

impl FromStr for MessageKind {
    type Err = AnthillError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "task.assign" => Ok(Self::TaskAssign),
            "task.claim" => Ok(Self::TaskClaim),
            "task.progress" => Ok(Self::TaskProgress),
            "task.handoff" => Ok(Self::TaskHandoff),
            "task.complete" => Ok(Self::TaskComplete),
            "task.fail" => Ok(Self::TaskFail),
            "control.cancel" => Ok(Self::ControlCancel),
            "agent.question" => Ok(Self::AgentQuestion),
            "agent.answer" => Ok(Self::AgentAnswer),
            "file.lease" => Ok(Self::FileLease),
            "agent.heartbeat" => Ok(Self::AgentHeartbeat),
            other => Err(AnthillError::InvalidMessageKind(other.to_string())),
        }
    }
}

/// Unsequenced message submitted to the broker before `seq`, `id`, and `ts` are assigned.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewMessage {
    pub from: String,
    pub to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    pub kind: MessageKind,
    #[serde(default)]
    pub payload: Value,
}

impl NewMessage {
    pub fn into_envelope(self, seq: u64) -> Message {
        Message {
            seq,
            id: Uuid::now_v7().to_string(),
            ts: Utc::now(),
            from: self.from,
            to: self.to,
            task_id: self.task_id,
            reply_to: self.reply_to,
            kind: self.kind,
            payload: self.payload,
        }
    }
}

/// Immutable envelope written as one line of `trail.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub seq: u64,
    pub id: String,
    pub ts: DateTime<Utc>,
    pub from: String,
    pub to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    pub kind: MessageKind,
    #[serde(default)]
    pub payload: Value,
}

/// Persistent per-actor read cursor pointing to a safe newline boundary in `trail.jsonl`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub byte_offset: u64,
    pub last_seq: u64,
}
