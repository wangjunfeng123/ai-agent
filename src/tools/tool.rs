use anyhow::Ok;
use async_openai::types::chat::{ChatCompletionTool, ChatCompletionTools, FunctionObjectArgs};
use serde_json::Value;

use crate::agent::ExecutionContext;

// 定义了工具的模版，实现trait
#[async_trait::async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;

    fn description(&self) -> &str;

    fn parameters(&self) -> Value;

    async fn execute(&self, args_json: &str, _context: &ExecutionContext)
    -> anyhow::Result<String>;

    fn definition(&self) -> anyhow::Result<ChatCompletionTools> {
        let function = FunctionObjectArgs::default()
            .name(self.name())
            .description(self.description())
            .parameters(self.parameters())
            .build()
            .map_err(|e| anyhow::anyhow!("failed to build definition for {}-{e}", self.name()))?;

        Ok(ChatCompletionTools::Function(ChatCompletionTool {
            function,
        }))
    }

    // 是否需要确认
    fn require_confirmation(&self) -> bool {
        false
    }

    // 确认信息模板
    fn confirmation_message_template(&self) -> &str {
        "This agent want to execute '{name}' with arguments: {arguments}.  Do you approve?"
    }

    fn get_confirmation_message(&self, arguments: &Value) -> String {
        self.confirmation_message_template()
            .replace("{name}", self.name())
            .replace("{arguments}", &arguments.to_string())
    }
}
