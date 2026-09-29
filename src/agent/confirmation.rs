use serde::{Deserialize, Serialize};

use crate::agent::event::ToolCall;

/// 待审批的工具调用
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingToolCall {
    pub confirmation_message: String,
    pub tool_call: ToolCall,
}

/// 工具调用结果
/// 可以指定新的参数
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolConfirmation {
    pub tool_call_id: String,
    pub reason: Option<String>,
    pub approved: bool,
    pub modified_arguments: Option<serde_json::Map<String, serde_json::Value>>,
}
