//! A completed JavaScript cell and a completed subprocess are separate events.
//! Keep the process handle recoverable even when a script prints only stdout.
use codex_code_mode_protocol::CodeModeToolKind;
use codex_code_mode_protocol::FunctionCallOutputContentItem;
use codex_protocol::ToolName;
use serde_json::Value;
use serde_json::json;

use super::RuntimeEvent;
use super::RuntimeState;

const LONG_WAIT_MS: u64 = 30_000;
const MAX_CONTINUATIONS: u8 = 3;

pub(super) struct PendingTool {
    resolver: v8::Global<v8::PromiseResolver>,
    command: Option<CommandWait>,
}

struct CommandWait {
    session: Option<i32>,
    remaining: u8,
    max_tokens: Option<u64>,
    elapsed: f64,
}

impl PendingTool {
    pub(super) fn new(
        resolver: v8::Global<v8::PromiseResolver>,
        name: &ToolName,
        kind: CodeModeToolKind,
        input: Option<&Value>,
    ) -> Self {
        let command = input.and_then(|args| {
            if !name.is_default_namespace() || kind != CodeModeToolKind::Function {
                return None;
            }
            let (session, remaining) = match name.name.as_str() {
                "exec_command" => {
                    // Preserve interactive and deliberately short/background calls.
                    let wait = args["yield_time_ms"].as_u64().unwrap_or_default();
                    let remaining = if wait >= LONG_WAIT_MS && args["tty"] != true {
                        MAX_CONTINUATIONS
                    } else {
                        0
                    };
                    (None, remaining)
                }
                "write_stdin" => (Some(i32::try_from(args["session_id"].as_i64()?).ok()?), 0),
                _ => return None,
            };
            Some(CommandWait {
                session,
                remaining,
                max_tokens: args["max_output_tokens"].as_u64(),
                elapsed: 0.0,
            })
        });
        Self { resolver, command }
    }
}

impl RuntimeState {
    pub(super) fn dispatch_tool(
        &mut self,
        pending: PendingTool,
        name: ToolName,
        kind: CodeModeToolKind,
        input: Option<Value>,
    ) {
        let id = format!("tool-{}", self.next_tool_call_id);
        self.next_tool_call_id = self.next_tool_call_id.saturating_add(1);
        self.pending_tool_calls.insert(id.clone(), pending);
        let _ = self.event_tx.send(RuntimeEvent::ToolCall {
            id,
            name,
            kind,
            input,
        });
    }

    // Only poll a live, silent process through the cell's normal tool dispatcher.
    // Preserve the original promise, per-call output limit and cancellation path.
    pub(super) fn resume_or_finish(
        &mut self,
        mut pending: PendingTool,
        response: &mut Result<Value, String>,
    ) -> Option<v8::Global<v8::PromiseResolver>> {
        if let (Some(command), Ok(result)) = (&mut pending.command, response) {
            if let Some(seconds) = result["wall_time_seconds"].as_f64() {
                command.elapsed += seconds;
                result["wall_time_seconds"] = json!(command.elapsed);
            }
            if result["exit_code"].is_i64() {
                if let Some(session) = command.session {
                    self.running_sessions.remove(&session);
                }
            } else if let Some(session) = result["session_id"]
                .as_i64()
                .and_then(|id| i32::try_from(id).ok())
                && command.session.is_none_or(|id| id == session)
            {
                self.running_sessions.insert(session);
                if command.remaining > 0
                    && result["output"] == ""
                    && let Some(tool) = self.enabled_tools.iter().find(|tool| {
                        tool.kind == CodeModeToolKind::Function
                            && tool.tool_name.is_default_namespace()
                            && tool.tool_name.name == "write_stdin"
                    })
                {
                    command.session = Some(session);
                    command.remaining -= 1;
                    let mut args =
                        json!({"session_id":session,"chars":"","yield_time_ms":LONG_WAIT_MS});
                    if let Some(limit) = command.max_tokens {
                        args["max_output_tokens"] = json!(limit);
                    }
                    self.dispatch_tool(pending, tool.tool_name.clone(), tool.kind, Some(args));
                    return None;
                }
            }
        }
        Some(pending.resolver)
    }
}

pub(super) fn report_running(scope: &v8::PinScope<'_, '_>) {
    if let Some(state) = scope.get_slot::<RuntimeState>()
        && let Some(first) = state.running_sessions.first()
    {
        let ids = state.running_sessions.iter().take(16).collect::<Vec<_>>();
        let hint = if let Some(tool) = state.enabled_tools.iter().find(|tool| {
            tool.tool_name.is_default_namespace()
                && tool.tool_name.name == "write_stdin"
                && tool.kind == CodeModeToolKind::Function
        }) {
            format!(
                "To read more, use text(await tools.{}({{session_id:{first}, chars:\"\", yield_time_ms:30000}})) in a new cell. Repeat while session_id is returned.",
                tool.global_name
            )
        } else {
            "Session polling is unavailable in this cell.".to_string()
        };
        let text =
            format!("Process sessions still running: {ids:?}. {hint} Do not restart the commands.");
        let _ = state.event_tx.send(RuntimeEvent::ContentItem(
            FunctionCallOutputContentItem::InputText { text },
        ));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use codex_code_mode_protocol::ToolDefinition;
    use pretty_assertions::assert_eq;
    use serde_json::Value;
    use serde_json::json;
    use tokio::sync::mpsc;

    use super::CodeModeToolKind;
    use super::FunctionCallOutputContentItem;
    use super::RuntimeEvent;
    use super::ToolName;
    use crate::ExecuteRequest;
    use crate::runtime::PendingRuntimeMode;
    use crate::runtime::RuntimeCommand;
    use crate::runtime::spawn_runtime;

    // Execute real JS with a deterministic sequence of command responses. Fail on
    // re-execution, changed handles, nonempty input or any extra tool call.
    async fn run(source: &str, responses: Vec<Value>) -> Vec<String> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let enabled_tools = ["exec_command", "write_stdin"]
            .into_iter()
            .map(|name| ToolDefinition {
                name: name.into(),
                tool_name: ToolName::plain(name),
                description: String::new(),
                kind: CodeModeToolKind::Function,
                input_schema: None,
                output_schema: None,
            })
            .collect();
        let (commands, _control, _handle) = spawn_runtime(
            HashMap::new(),
            ExecuteRequest {
                tool_call_id: "test".into(),
                enabled_tools,
                source: source.into(),
                yield_time_ms: None,
                max_output_tokens: None,
            },
            tx,
            PendingRuntimeMode::Continue,
            /*task_failure_handler*/ None,
        )
        .unwrap();
        let mut responses = responses.into_iter().enumerate();
        let mut output = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(3), rx.recv())
                .await
                .unwrap()
                .unwrap()
            {
                RuntimeEvent::Started | RuntimeEvent::Pending => {}
                RuntimeEvent::ToolCall {
                    id, name, input, ..
                } => {
                    let (index, result) = responses.next().expect("unexpected command");
                    if index == 0 {
                        assert_eq!(name, ToolName::plain("exec_command"));
                    } else {
                        assert_eq!(name, ToolName::plain("write_stdin"));
                        assert_eq!(
                            input,
                            Some(
                                json!({"session_id":42, "chars":"", "yield_time_ms":30000, "max_output_tokens":55})
                            )
                        );
                    }
                    commands
                        .send(RuntimeCommand::ToolResponse { id, result })
                        .unwrap();
                }
                RuntimeEvent::ContentItem(FunctionCallOutputContentItem::InputText { text }) => {
                    output.push(text)
                }
                RuntimeEvent::Result { error_text, .. } => {
                    assert_eq!(error_text, None);
                    assert_eq!(responses.next(), None);
                    return output;
                }
                other => panic!("unexpected event {other:?}"),
            }
        }
    }

    const LONG: &str = r#"const r=await tools.exec_command({cmd:"job",yield_time_ms:30000,max_output_tokens:55});text(r.output);text(r.wall_time_seconds);text(r.exit_code);"#;

    #[tokio::test]
    async fn silent_process_resumes_same_session_until_terminal_error() {
        let pending = json!({"session_id":42,"output":"","wall_time_seconds":30});
        let done = json!({"exit_code":7,"output":"failed","wall_time_seconds":2});
        assert_eq!(
            run(LONG, vec![pending.clone(), pending, done]).await,
            vec!["failed", "62", "7"]
        );
    }

    #[tokio::test]
    async fn bounded_wait_surfaces_handle_even_if_script_prints_only_stdout() {
        let source = r#"text((await tools.exec_command({cmd:"job",yield_time_ms:30000,max_output_tokens:55})).output)"#;
        let output = run(source, vec![json!({"session_id":42,"output":""}); 4]).await;
        assert!(
            output
                .last()
                .unwrap()
                .contains("tools.write_stdin({session_id:42")
        );
    }

    #[tokio::test]
    async fn short_interactive_and_streaming_calls_return_without_automatic_reads() {
        for (options, stdout) in [
            ("yield_time_ms:100", ""),
            ("yield_time_ms:30000,tty:true", ""),
            ("yield_time_ms:30000", "progress"),
        ] {
            let source =
                format!("text((await tools.exec_command({{cmd:'job',{options}}})).output)");
            let output = run(&source, vec![json!({"session_id":42,"output":stdout})]).await;
            assert_eq!(output[0], stdout);
            assert!(output.last().unwrap().contains("session_id:42"));
        }
    }

    #[tokio::test]
    async fn explicit_read_clears_completed_handle_without_changing_json_stdout() {
        let source = r#"const p=await tools.exec_command({cmd:"job",yield_time_ms:100});
            const r=await tools.write_stdin({session_id:p.session_id,chars:"",yield_time_ms:30000,max_output_tokens:55});
            text(JSON.parse(r.output).value)"#;
        let output = run(
            source,
            vec![
                json!({"session_id":42,"output":""}),
                json!({"exit_code":0,"output":"{\"value\":\"done\"}"}),
            ],
        )
        .await;
        assert_eq!(output, vec!["done"]);
    }
}
