use std::{collections::HashMap, sync::Arc, time::Duration};

use async_openai::types::chat::{
    ChatCompletionMessageToolCall, ChatCompletionMessageToolCalls,
    ChatCompletionRequestAssistantMessageArgs, ChatCompletionRequestMessage,
    ChatCompletionRequestSystemMessageArgs, ChatCompletionRequestToolMessageArgs,
    ChatCompletionRequestUserMessageArgs, ChatCompletionTool, ChatCompletionToolChoiceOption,
    ChatCompletionTools, CreateChatCompletionRequestArgs, FunctionCall, FunctionObjectArgs,
    ToolChoiceOptions,
};
use backon::{ExponentialBuilder, Retryable};
use schemars::JsonSchema;
use serde_json::Value;

use crate::{
    agent::{
        ContentItem, Event, ExecutionContext, ToolResultStatus,
        callback::{AfterToolCallBack, BeforeLlmCallback, BeforeToolCallBack, ToolCallView},
        confirmation::{PendingToolCall, ToolConfirmation},
        event::ToolCall,
        llm_request::LlmRequest,
    },
    content::FINAL_ANSWER,
    session::manager::{ConsistencySessionManager, SessionManager},
    tools::ToolBox,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStatus {
    // 完成
    Complete,
    // 等待确认
    PendingConfirmation,
}

#[derive(Debug)]
pub struct AgentResult {
    pub output: Option<String>,
    pub context: ExecutionContext,
    pub status: AgentStatus,
    pub pending_tool_calls: Vec<PendingToolCall>,
}

// 结构化输出，方便让程序能解析
// 把结构化输出参数，包装成一次工具调用；当llm再次工具调用的时候，我们就知道是
// 泛型T
//  不同的任务，接受数据的格式是不同的；所以使用泛型
#[derive(Debug)]
pub struct StructuredAgentResult<T> {
    pub output: T,
    pub context: ExecutionContext,
    pub status: AgentStatus,
}

pub struct Agent {
    // model模型
    model: String,
    // instructions提示词
    instructions: Option<String>,
    // toolbox工具列表
    toolbox: Arc<ToolBox>,
    // max_steps最大步数，防止死循环
    max_steps: u32,
    // before_tool_callbacks工具之前的调用
    before_tool_callbacks: Vec<Arc<dyn BeforeToolCallBack>>,
    // after_tool_callbacks工具之后的调用
    after_tool_callbacks: Vec<Arc<dyn AfterToolCallBack>>,
    // before llm request
    before_llm_callbacks: Vec<Arc<dyn BeforeLlmCallback>>,
    session_manager: Box<dyn SessionManager>,
}

impl Agent {
    pub fn new(
        model: impl Into<String>,
        instructions: Option<impl Into<String>>,
        toolbox: Arc<ToolBox>,
    ) -> Self {
        Self {
            model: model.into(),
            instructions: instructions.map(Into::into),
            toolbox,
            max_steps: 10,
            before_tool_callbacks: Vec::new(),
            after_tool_callbacks: Vec::new(),
            before_llm_callbacks: Vec::new(),
            session_manager: Box::new(ConsistencySessionManager::new()),
        }
    }

    pub fn with_max_step(mut self, max_steps: u32) -> Self {
        self.max_steps = max_steps;
        self
    }

    pub fn with_before_tool_callback(mut self, callback: Arc<dyn BeforeToolCallBack>) -> Self {
        self.before_tool_callbacks.push(callback);
        self
    }

    pub fn with_after_tool_callback(mut self, callback: Arc<dyn AfterToolCallBack>) -> Self {
        self.after_tool_callbacks.push(callback);
        self
    }

    pub fn with_before_llm_callback(mut self, cb: Arc<dyn BeforeLlmCallback>) -> Self {
        self.before_llm_callbacks.push(cb);
        self
    }

    pub fn with_session_manager(mut self, session_manager: impl SessionManager + 'static) -> Self {
        self.session_manager = Box::new(session_manager);
        self
    }

    pub async fn run(
        &self,
        user_input: Option<&str>,
        session_id: &str,
        tool_confirmations: Option<Vec<ToolConfirmation>>,
    ) -> anyhow::Result<AgentResult> {
        let session = self.session_manager.get_or_create(session_id, None).await?;
        let mut context = ExecutionContext::new(session);

        // 0. 用户请求保存到events
        if let Some(user_input) = user_input {
            context.add_event(Event::new(
                context.execution_id.clone(),
                "user".to_string(),
                vec![ContentItem::Message {
                    role: "user".to_string(),
                    content: user_input.to_string(),
                }],
            ));
        }

        // 工具调用结果存入state
        if let Some(confirmations) = tool_confirmations {
            let value = serde_json::to_value(confirmations)?;
            context
                .state_mut()
                .insert("tool_confirmations".to_string(), value);
        }

        let client = async_openai::Client::new();

        let tool_definition: Vec<ChatCompletionTools> = self
            .toolbox
            .values()
            .filter_map(|t| match t.definition() {
                Ok(def) => Some(def),
                Err(e) => {
                    tracing::error!("skip tool {},failed to get tool definition {e}", t.name());
                    None
                }
            })
            .collect();

        loop {
            if context.current_step >= self.max_steps {
                anyhow::bail!(
                    "Agent executeded the maximum of {} steps without a final answer",
                    self.max_steps
                );
            }

            let llm_request = self.prepare_llm_request(&mut context).await?;
            let messages = self.build_message(&llm_request)?;

            let request = CreateChatCompletionRequestArgs::default()
                .model(self.model.clone())
                .messages(messages)
                .tools(tool_definition.clone())
                .max_tokens(204890u32)
                .build()?;

            // 增加重试机制，延迟5050ms在执行
            let resp = (|| async { client.chat().create(request.clone()).await })
                .retry(
                    ExponentialBuilder::default()
                        .with_max_times(3)
                        .with_min_delay(Duration::from_millis(5050)),
                )
                .await?;
            tracing::info!("llm response={:#?}", resp);

            // token 用量统计
            if let Some(usage) = &resp.usage {
                context.usage.add(
                    usage.prompt_tokens,
                    usage.completion_tokens,
                    usage.total_tokens,
                );
            }

            let msg = resp
                .choices
                .into_iter()
                .next()
                .ok_or_else(|| anyhow::anyhow!("no message to resp"))?
                .message;

            if let Some(tool_calls) = msg.tool_calls {
                self.record_tool_calls(&mut context, &tool_calls);
                self.execute_tool_calls(&mut context, &tool_calls).await;
                if let Some(raw_pending) = context.state_mut().get("pending_tool_calls").cloned() {
                    let pending_tool_calls: Vec<PendingToolCall> =
                        serde_json::from_value(raw_pending)?;
                    self.session_manager.save(context.session.clone()).await?;

                    return Ok(AgentResult {
                        output: None,
                        context,
                        status: AgentStatus::PendingConfirmation,
                        pending_tool_calls,
                    });
                }
            } else {
                // 程序进入这个分支，收尾
                let content = msg
                    .content
                    .ok_or_else(|| anyhow::anyhow!("no content to resp"))?;
                context.add_event(Event::new(
                    context.execution_id.clone(),
                    "agent",
                    vec![ContentItem::Message {
                        role: "assiast".to_string(),
                        content: content.clone(),
                    }],
                ));
                context.final_result = Some(content.clone());

                self.session_manager.save(context.session.clone()).await?;

                return Ok(AgentResult {
                    output: Some(content),
                    context,
                    status: AgentStatus::Complete,
                    pending_tool_calls: Vec::new(),
                });
            }
            context.increment_step();
        }
    }

    // run_structured数据结构化结果
    // 这个方法必须调用工具
    pub async fn run_structured<T>(
        &self,
        user_input: &str,
        session_id: &str,
    ) -> anyhow::Result<StructuredAgentResult<T>>
    where
        T: schemars::JsonSchema + serde::de::DeserializeOwned,
    {
        let session = self.session_manager.get_or_create(session_id, None).await?;
        let mut context = ExecutionContext::new(session);

        // 保存用户输入到Event
        context.add_event(Event::new(
            context.execution_id.clone(),
            "user".to_string(),
            vec![ContentItem::Message {
                role: "user".to_string(),
                content: user_input.to_string(),
            }],
        ));

        let client = async_openai::Client::new();

        let mut tool_definition: Vec<ChatCompletionTools> = self
            .toolbox
            .values()
            .filter_map(|t| match t.definition() {
                Ok(def) => Some(def),
                Err(e) => {
                    tracing::error!("skip tool {}, failed to get tool definition {e}", t.name());
                    None
                }
            })
            .collect();
        // 加入final_answer工具到工具列表
        tool_definition.push(final_answer_too_definition::<T>()?);

        loop {
            if context.current_step >= self.max_steps {
                anyhow::bail!(
                    "Agent executeded the maximum of {} steps without a final answer",
                    self.max_steps
                );
            }

            let llm_request = self.prepare_llm_request(&mut context).await?;
            let messages = self.build_message(&llm_request)?;

            let request = CreateChatCompletionRequestArgs::default()
                .model(self.model.clone())
                .messages(messages)
                .tools(tool_definition.clone())
                // 工具调用真的能让大模型的调用变得更好吗
                .tool_choice(ChatCompletionToolChoiceOption::Mode(
                    ToolChoiceOptions::Required,
                ))
                .max_tokens(204890u32)
                .build()?;

            let resp = (|| async { client.chat().create(request.clone()).await })
                .retry(
                    ExponentialBuilder::default()
                        .with_max_times(3)
                        .with_min_delay(Duration::from_millis(50)),
                )
                .await?;
            tracing::info!("llm response={:#?}", resp);

            // token 用量统计
            if let Some(usage) = &resp.usage {
                context.usage.add(
                    usage.prompt_tokens,
                    usage.completion_tokens,
                    usage.total_tokens,
                );
            }

            let msg = resp
                .choices
                .into_iter()
                .next()
                .ok_or_else(|| anyhow::anyhow!("no message to resp"))?
                .message;

            let tool_calls = msg.tool_calls.ok_or_else(|| {
                anyhow::anyhow!("model return no tool call despite tool_choice=required")
            })?;

            self.record_tool_calls(&mut context, &tool_calls);
            let final_call = tool_calls.iter().find_map(|tool_call| match tool_call {
                ChatCompletionMessageToolCalls::Function(f) if f.function.name == FINAL_ANSWER => {
                    Some(f)
                }
                _ => None,
            });

            // 如果工具调用时final_answer,说明大模型要给出答案了
            if let Some(final_call) = final_call {
                let args = final_call.function.arguments.clone();
                let parsed: T = serde_json::from_str(&args)?;

                context.add_event(Event::new(
                    context.execution_id.clone(),
                    "tool",
                    vec![ContentItem::ToolResult {
                        tool_call_id: final_call.id.clone(),
                        name: FINAL_ANSWER.to_string(),
                        status: ToolResultStatus::Success,
                        content: args.clone(),
                    }],
                ));

                context.final_result = Some(args);
                self.session_manager.save(context.session.clone()).await?;
                return Ok(StructuredAgentResult {
                    output: parsed,
                    context,
                    status: AgentStatus::Complete,
                });
            } else {
                self.execute_tool_calls(&mut context, &tool_calls).await;
                context.increment_step();
            }
        }
    }

    /// 构建llmrequest,这个方法主要是用于大模型调用前上下文的精简压缩，
    /// 防止上下文越搞越大，无法管理；
    async fn prepare_llm_request(
        &self,
        context: &mut ExecutionContext,
    ) -> anyhow::Result<LlmRequest> {
        if let (Some(raw_pending), Some(raw_confirmations)) = (
            context.state_mut().remove("pending_tool_calls"),
            context.state_mut().remove("tool_confirmations"),
        ) {
            let confirmation_result = self
                .process_confirmations(context, raw_pending, raw_confirmations)
                .await?;

            if !confirmation_result.is_empty() {
                context.add_event(Event::new(
                    context.execution_id.clone(),
                    "tool",
                    confirmation_result,
                ));
            }
        }

        let mut request = LlmRequest {
            instructions: Vec::new(),
            constents: context
                .events()
                .iter()
                .flat_map(|ev| ev.content.iter().cloned())
                .collect(),
        };
        for cb in &self.before_llm_callbacks {
            // 执行回调，可能会压缩request中的数据
            cb.call(context, &mut request).await;
        }
        Ok(request)
    }

    async fn process_confirmations(
        &self,
        context: &mut ExecutionContext,
        raw_pending: serde_json::Value,
        raw_confirmations: serde_json::Value,
    ) -> anyhow::Result<Vec<ContentItem>> {
        let pending_calls: Vec<PendingToolCall> = serde_json::from_value(raw_pending)?;
        let confirmations: Vec<ToolConfirmation> = serde_json::from_value(raw_confirmations)?;
        let confirmation_map: HashMap<String, ToolConfirmation> = confirmations
            .into_iter()
            .map(|c| (c.tool_call_id.clone(), c))
            .collect();

        let mut result = Vec::with_capacity(pending_calls.len());

        for pending in pending_calls {
            let tool_call_id = pending.tool_call.tool_call_id;
            let name = pending.tool_call.name;
            let confirmation = confirmation_map.get(&name);

            let (status, content) = match confirmation {
                Some(c) if c.approved => {
                    let mut arguments = pending
                        .tool_call
                        .arguments
                        .as_object()
                        .cloned()
                        .unwrap_or_default();
                    if let Some(overrides) = &c.modified_arguments {
                        arguments.extend(overrides.clone());
                    }
                    let args_json = Value::Object(arguments).to_string();

                    match self.toolbox.get(&name) {
                        Some(tool) => match tool.execute(&args_json, context).await {
                            Ok(ret) => (ToolResultStatus::Success, ret),
                            Err(err) => (
                                ToolResultStatus::Error,
                                format!("Tool execution error:{err}"),
                            ),
                        },
                        None => (
                            ToolResultStatus::Error,
                            format!("tool execution error :unknow tool {name}"),
                        ),
                    }
                }
                Some(c) => {
                    let reason = c
                        .reason
                        .clone()
                        .unwrap_or_else(|| "tool execution was rejected by user.".to_string());
                    (ToolResultStatus::Error, reason)
                }
                None => (
                    ToolResultStatus::Error,
                    format!("tool execution was not approved"),
                ),
            };
            result.push(ContentItem::ToolResult {
                tool_call_id,
                name,
                status,
                content,
            });
        }

        Ok(result)
    }

    /// 构建上下文中的messages，组装到对应的request
    /// 第一次发起调用的时候，context.events.ContentItem 是没有工具类型的调用的
    fn build_message(
        &self,
        request: &LlmRequest,
    ) -> anyhow::Result<Vec<ChatCompletionRequestMessage>> {
        let mut messages = Vec::new();
        // 系统提示词
        if let Some(system) = &self.instructions {
            messages.push(
                ChatCompletionRequestSystemMessageArgs::default()
                    .content(system.as_str())
                    .build()?
                    .into(),
            );
        };
        for instruction in &request.instructions {
            messages.push(
                ChatCompletionRequestSystemMessageArgs::default()
                    .content(instruction.as_str())
                    .build()?
                    .into(),
            );
        }

        // 提取Event中的信息，改为提取request【经过回调处理后的信息】中的信息
        for item in &request.constents {
            match item {
                ContentItem::Message { role, content } => {
                    let message: ChatCompletionRequestMessage = if role == "user" {
                        ChatCompletionRequestUserMessageArgs::default()
                            .content(content.clone())
                            .build()?
                            .into()
                    } else {
                        ChatCompletionRequestAssistantMessageArgs::default()
                            .content(content.clone())
                            .build()?
                            .into()
                    };
                    messages.push(message);
                }
                ContentItem::ToolCall(ToolCall {
                    tool_call_id,
                    name,
                    arguments,
                }) => {
                    let tool_call =
                        ChatCompletionMessageToolCalls::Function(ChatCompletionMessageToolCall {
                            id: tool_call_id.clone(),
                            function: FunctionCall {
                                name: name.clone(),
                                arguments: arguments.to_string(),
                            },
                        });
                    // 同一轮模型中，可能产生多次工具调用
                    // tool call要合并进一条assistant,
                    // 否则llm认为是不同的助理消息
                    if let Some(ChatCompletionRequestMessage::Assistant(last)) = messages.last_mut()
                    {
                        last.tool_calls.get_or_insert_with(Vec::new).push(tool_call);
                    } else {
                        messages.push(
                            ChatCompletionRequestAssistantMessageArgs::default()
                                .tool_calls(vec![tool_call])
                                .build()?
                                .into(),
                        );
                    }
                }
                ContentItem::ToolResult {
                    tool_call_id,
                    content,
                    ..
                } => {
                    messages.push(
                        ChatCompletionRequestToolMessageArgs::default()
                            .tool_call_id(tool_call_id.clone())
                            .content(content.clone())
                            .build()?
                            .into(),
                    );
                }
            }
        }
        Ok(messages)
    }

    // 记录工具的调用
    fn record_tool_calls(
        &self,
        context: &mut ExecutionContext,
        tool_calls: &[ChatCompletionMessageToolCalls],
    ) {
        let mut call_items = Vec::new();
        for tool_call in tool_calls {
            if let ChatCompletionMessageToolCalls::Function(fun) = tool_call {
                let arguments: serde_json::Value = serde_json::from_str(&fun.function.arguments)
                    .unwrap_or(serde_json::Value::Null);
                call_items.push(ContentItem::ToolCall(ToolCall {
                    tool_call_id: fun.id.clone(),
                    name: fun.function.name.clone(),
                    arguments,
                }));
            }
        }
        context.add_event(Event::new(
            context.execution_id.clone(),
            "agent",
            call_items,
        ));
    }

    // 执行工具调用
    async fn execute_tool_calls(
        &self,
        context: &mut ExecutionContext,
        tool_calls: &[ChatCompletionMessageToolCalls],
    ) {
        let mut result_items = Vec::new();
        let mut pending_tool_calls: Vec<PendingToolCall> = Vec::new();

        for tool_call in tool_calls {
            // 是方法调用的执行相关逻辑
            if let ChatCompletionMessageToolCalls::Function(fun) = tool_call {
                let name = &fun.function.name;
                let arg = &fun.function.arguments;

                tracing::info!("tool call function_name={name},arg={arg}");
                let arguments_val: Value = serde_json::from_str(arg).unwrap_or(Value::Null);

                // 暂停的工具调用
                if let Some(tool) = self.toolbox.get(name) {
                    if tool.require_confirmation() {
                        tracing::info!("tool call requires confirmation :{name}");
                        pending_tool_calls.push(PendingToolCall {
                            tool_call: ToolCall {
                                tool_call_id: fun.id.clone(),
                                name: name.clone(),
                                arguments: arguments_val.clone(),
                            },
                            confirmation_message: tool.get_confirmation_message(&arguments_val),
                        });
                        continue;
                    }
                }

                let view = ToolCallView {
                    tool_call_id: &fun.id,
                    name,
                    arguments: arg,
                };

                // 如果有人拦截，short_circuited=Some(ret)
                let mut short_circuited = None;
                for callback in &self.before_tool_callbacks {
                    if let Some(result) = callback.call(context, view).await {
                        short_circuited = Some(result);
                        break;
                    }
                }
                let (mut status, mut content) = match short_circuited {
                    Some(callback_result) => (ToolResultStatus::Success, callback_result),
                    None => match self.toolbox.get(name) {
                        Some(tool) => match tool.execute(arg, context).await {
                            Ok(result) => {
                                tracing::info!("tool execute success and result={result}");
                                (ToolResultStatus::Success, result)
                            }
                            Err(err) => {
                                let err_msg = format!("tool execute failed and err_msg={err}");
                                tracing::info!(err_msg);
                                (ToolResultStatus::Error, err_msg)
                            }
                        },
                        None => {
                            tracing::info!("tool not found");
                            (ToolResultStatus::Error, "tool not found".to_string())
                        }
                    },
                };

                // 调用后执行callback
                for cb in &self.after_tool_callbacks {
                    if let Some((new_status, new_content)) =
                        cb.call(context, &fun.id, name, status, &content).await
                    {
                        status = new_status;
                        content = new_content;
                        break;
                    }
                }

                result_items.push(ContentItem::ToolResult {
                    tool_call_id: fun.id.clone(),
                    name: fun.function.name.clone(),
                    status,
                    content,
                });
            }
        }

        if !pending_tool_calls.is_empty() {
            let value = serde_json::to_value(&pending_tool_calls).unwrap_or(Value::Null);
            context
                .state_mut()
                .insert("pending_tool_calls".to_string(), value);
        }

        context.add_event(Event::new(
            context.execution_id.clone(),
            "tool",
            result_items,
        ));
    }
}

// JSON Schema 本质上是描述和验证 JSON 数据结构的规范，相当于数据的“蓝图”或“契约”。
// JSON Schema 描述类型，参数有，是否必填等等
// 这个方法就等于工具中定义了definiton,返回结构体的结构
fn final_answer_too_definition<T: JsonSchema>() -> anyhow::Result<ChatCompletionTools> {
    let schema = schemars::schema_for!(T);
    let schema_json = serde_json::to_value(schema)?;
    let function = FunctionObjectArgs::default()
        .name(FINAL_ANSWER)
        .description("return the final structured answer matching the required schema")
        .parameters(schema_json)
        .build()
        .map_err(|p| anyhow::anyhow!("failed to build final answer tool definiton :{}", p))?;
    Ok(ChatCompletionTools::Function(ChatCompletionTool {
        function,
    }))
}
