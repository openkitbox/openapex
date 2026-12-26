use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use futures_util::future::BoxFuture;
use futures_util::future::pending;
use ox_automation::action::code::CodeExecutor;
use ox_automation::action::prompt::{
    PromptExecutor, PromptPort, SessionPromptRequest, SubagentRequest,
};
use ox_automation::action::shell::{ShellExecutor, ShellJob, ShellOutcome, ShellRequest};
use ox_automation::action::{
    ActionContext, ActionExecutor, ActionLimits, Authorizer, Grant, OUTPUT_BYTES, RunTicket,
};
use ox_automation::scheduler::ClaimedRun;
use ox_automation::types::{Action, Info};
use serde_json::json;
use tokio_util::sync::CancellationToken;

struct AllowAll;

impl Authorizer for AllowAll {
    fn allows(&self, _ticket: &RunTicket<'_>, _grant: Grant<'_>) -> bool {
        true
    }
}

struct BlockingPrompt;

impl PromptPort for BlockingPrompt {
    fn prompt_session<'a>(&'a self, _req: SessionPromptRequest<'a>) -> BoxFuture<'a, Result<()>> {
        Box::pin(pending())
    }

    fn start_subagent<'a>(&'a self, _req: SubagentRequest<'a>) -> BoxFuture<'a, Result<()>> {
        Box::pin(pending())
    }

    fn prompt_session_with_cancellation<'a>(
        &'a self,
        _req: SessionPromptRequest<'a>,
        cancellation: CancellationToken,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            cancellation.cancelled().await;
            anyhow::bail!("cancelled")
        })
    }

    fn start_subagent_with_cancellation<'a>(
        &'a self,
        _req: SubagentRequest<'a>,
        cancellation: CancellationToken,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            cancellation.cancelled().await;
            anyhow::bail!("cancelled")
        })
    }
}

struct CancellingPrompt;

impl PromptPort for CancellingPrompt {
    fn prompt_session<'a>(&'a self, _req: SessionPromptRequest<'a>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn start_subagent<'a>(&'a self, _req: SubagentRequest<'a>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn prompt_session_with_cancellation<'a>(
        &'a self,
        _req: SessionPromptRequest<'a>,
        cancellation: CancellationToken,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            cancellation.cancelled().await;
            anyhow::bail!("cancelled")
        })
    }

    fn start_subagent_with_cancellation<'a>(
        &'a self,
        _req: SubagentRequest<'a>,
        cancellation: CancellationToken,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            cancellation.cancelled().await;
            anyhow::bail!("cancelled")
        })
    }
}

struct NoPrompt;

impl PromptPort for NoPrompt {
    fn prompt_session<'a>(&'a self, _req: SessionPromptRequest<'a>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { anyhow::bail!("prompt port is unused in this test") })
    }

    fn start_subagent<'a>(&'a self, _req: SubagentRequest<'a>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { anyhow::bail!("subagent port is unused in this test") })
    }
}

struct NoTools;

impl ox_codemode::ToolInvoker for NoTools {
    fn invoke(&self, _path: &str, _args: &str) -> Result<String> {
        anyhow::bail!("tool invoker is unused in this test")
    }
}

struct RecordingJob {
    seen: Mutex<Vec<Option<Duration>>>,
    outcome: ShellOutcome,
}

impl RecordingJob {
    fn new(outcome: ShellOutcome) -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
            outcome,
        }
    }

    fn timeouts(&self) -> Vec<Option<Duration>> {
        self.seen.lock().expect("seen lock").clone()
    }
}

impl ShellJob for RecordingJob {
    fn run<'a>(&'a self, req: ShellRequest<'a>) -> BoxFuture<'a, Result<ShellOutcome>> {
        Box::pin(async move {
            self.seen.lock().expect("seen lock").push(req.timeout);
            Ok(self.outcome.clone())
        })
    }
}

fn info(action: Action, timeout: Option<&str>, directory: &str) -> Result<Info> {
    Ok(serde_json::from_value(json!({
        "id": "a", "name": "report", "projectID": "project", "directory": directory,
        "trigger": {"type": "every", "every": "30m"}, "tz": "UTC",
        "action": action, "status": "active", "nextDueAt": 1_000,
        "runCount": 1, "timeout": timeout,
        "time": {"created": 1, "updated": 1}
    }))?)
}

fn code_action(code: &str) -> Action {
    Action::Code {
        code: code.to_owned(),
        args: None,
    }
}

fn shell_action() -> Action {
    Action::Shell {
        command: "echo ok".to_owned(),
    }
}

#[tokio::test]
async fn prompt_cancellation_stops_an_in_flight_port() -> Result<()> {
    let executor = PromptExecutor::new(Arc::new(BlockingPrompt));
    let run = ClaimedRun {
        info: info(
            Action::Prompt {
                prompt: "hello".to_owned(),
                to: Some(ox_automation::types::Target::Session {
                    session: "target".to_owned(),
                }),
            },
            None,
            "/work",
        )?,
        late: false,
        fence: None,
    };
    let allow = AllowAll;
    let limits = ActionLimits::default();
    let cancellation = CancellationToken::new();
    let cancel = cancellation.clone();
    let task = tokio::spawn(async move {
        executor
            .execute(
                &run,
                ActionContext::new(0, Some(&allow), &limits).with_cancellation(cancellation),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(10)).await;
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(1), task).await??;
    assert!(result?.cancelled);
    Ok(())
}
#[tokio::test]
async fn subagent_cancellation_reaches_prompt_port() -> Result<()> {
    let executor = PromptExecutor::new(Arc::new(CancellingPrompt));
    let run = ClaimedRun {
        info: info(
            Action::Prompt {
                prompt: "hello".to_owned(),
                to: Some(ox_automation::types::Target::Subagent {
                    subagent: "general".to_owned(),
                }),
            },
            None,
            "/work",
        )?,
        late: false,
        fence: None,
    };
    let allow = AllowAll;
    let limits = ActionLimits::default();
    let cancellation = CancellationToken::new();
    let cancel = cancellation.clone();
    let task = tokio::spawn(async move {
        executor
            .execute(
                &run,
                ActionContext::new(0, Some(&allow), &limits).with_cancellation(cancellation),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(10)).await;
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(1), task).await??;
    assert!(!result?.success);
    Ok(())
}
#[tokio::test]
async fn code_cancellation_is_a_cancelled_result() -> Result<()> {
    let executor = CodeExecutor::new(
        Arc::new(PromptExecutor::new(Arc::new(NoPrompt))),
        Arc::new(NoTools),
        ox_codemode::Limits::default(),
    );
    let run = ClaimedRun {
        info: info(code_action("while (true) {}"), None, "/")?,
        late: false,
        fence: None,
    };
    let allow = AllowAll;
    let limits = ActionLimits::default();
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let result = executor
        .execute(
            &run,
            ActionContext::new(0, Some(&allow), &limits).with_cancellation(cancellation),
        )
        .await?;
    assert!(
        result.cancelled,
        "cancellation must not become a retryable failure"
    );
    assert!(!result.success);
    Ok(())
}

#[tokio::test]
async fn code_timeout_from_info_is_exact_and_bounded() -> Result<()> {
    let executor = CodeExecutor::new(
        Arc::new(PromptExecutor::new(Arc::new(NoPrompt))),
        Arc::new(NoTools),
        ox_codemode::Limits::default(),
    );
    let run = ClaimedRun {
        info: info(
            code_action("const end = Date.now() + 500; while (Date.now() < end) {} return null;"),
            Some("20 milliseconds"),
            "/",
        )?,
        late: false,
        fence: None,
    };
    let allow = AllowAll;
    let limits = ActionLimits::default();
    let result = executor
        .execute(&run, ActionContext::new(0, Some(&allow), &limits))
        .await?;
    assert!(!result.success);
    assert!(!result.cancelled);
    assert_eq!(
        result.output.as_deref(),
        Some("Timed out after 20 milliseconds")
    );
    Ok(())
}

#[tokio::test]
async fn code_without_timeout_runs_past_executor_default() -> Result<()> {
    let executor = CodeExecutor::new(
        Arc::new(PromptExecutor::new(Arc::new(NoPrompt))),
        Arc::new(NoTools),
        ox_codemode::Limits {
            timeout: Some(Duration::from_millis(10)),
            ..ox_codemode::Limits::default()
        },
    );
    let run = ClaimedRun {
        info: info(
            code_action(
                "const end = Date.now() + 80; while (Date.now() < end) {} return { done: true };",
            ),
            None,
            "/",
        )?,
        late: false,
        fence: None,
    };
    let allow = AllowAll;
    let limits = ActionLimits::default();
    let result = executor
        .execute(&run, ActionContext::new(0, Some(&allow), &limits))
        .await?;
    assert!(result.success, "unset automation timeout means no deadline");
    assert!(!result.cancelled);
    Ok(())
}

#[tokio::test]
async fn code_default_output_limit_is_32_kib() -> Result<()> {
    let executor = CodeExecutor::new(
        Arc::new(PromptExecutor::new(Arc::new(NoPrompt))),
        Arc::new(NoTools),
        ox_codemode::Limits::default(),
    );
    let run = ClaimedRun {
        info: info(
            code_action("console.log('x'.repeat(40000)); return null;"),
            None,
            "/",
        )?,
        late: false,
        fence: None,
    };
    let allow = AllowAll;
    let limits = ActionLimits::default();
    let result = executor
        .execute(&run, ActionContext::new(0, Some(&allow), &limits))
        .await?;
    assert!(result.success);
    let output = result.output.expect("logs are captured");
    assert_eq!(OUTPUT_BYTES, 32 * 1024);
    assert!(output.len() <= OUTPUT_BYTES, "got {} bytes", output.len());
    assert!(output.ends_with("[truncated]"), "{output:?}");
    Ok(())
}

#[tokio::test]
async fn shell_timeout_passes_option_and_reports_exact_timeout_message() -> Result<()> {
    let job = Arc::new(RecordingJob::new(ShellOutcome {
        exit_code: None,
        output: "partial".to_owned(),
        timed_out: true,
    }));
    let executor = ShellExecutor::new(Arc::clone(&job));
    let run = ClaimedRun {
        info: info(shell_action(), Some("2 seconds"), "/work")?,
        late: false,
        fence: None,
    };
    let allow = AllowAll;
    let limits = ActionLimits::default();
    let result = executor
        .execute(&run, ActionContext::new(0, Some(&allow), &limits))
        .await?;
    assert!(!result.success);
    assert!(!result.cancelled);
    assert_eq!(result.output.as_deref(), Some("Timed out after 2 seconds"));
    assert_eq!(job.timeouts(), vec![Some(Duration::from_secs(2))]);

    let generic_job = Arc::new(RecordingJob::new(ShellOutcome {
        exit_code: None,
        output: String::new(),
        timed_out: true,
    }));
    let generic_run = ClaimedRun {
        info: info(shell_action(), None, "/work")?,
        late: false,
        fence: None,
    };
    let generic = ShellExecutor::new(generic_job);
    let generic = generic
        .execute(&generic_run, ActionContext::new(0, Some(&allow), &limits))
        .await?;
    assert_eq!(generic.output.as_deref(), Some("timed out"));
    Ok(())
}

#[tokio::test]
async fn shell_without_timeout_waits_naturally_and_truncates_output() -> Result<()> {
    let job = Arc::new(RecordingJob::new(ShellOutcome {
        exit_code: Some(0),
        output: "ok".to_owned(),
        timed_out: false,
    }));
    let executor = ShellExecutor::new(Arc::clone(&job));
    let run = ClaimedRun {
        info: info(shell_action(), None, "/work")?,
        late: false,
        fence: None,
    };
    let allow = AllowAll;
    let limits = ActionLimits::default();
    let result = executor
        .execute(&run, ActionContext::new(0, Some(&allow), &limits))
        .await?;
    assert!(result.success);
    assert_eq!(result.output.as_deref(), Some("Exit code: 0\nok"));
    assert_eq!(job.timeouts(), vec![None]);

    let long_job = Arc::new(RecordingJob::new(ShellOutcome {
        exit_code: Some(0),
        output: "x".repeat(40_000),
        timed_out: false,
    }));
    let long = ShellExecutor::new(long_job)
        .execute(&run, ActionContext::new(0, Some(&allow), &limits))
        .await?;
    assert!(long.success);
    let output = long.output.expect("bounded output present");
    assert_eq!(ActionLimits::default().output_bytes, OUTPUT_BYTES);
    assert!(output.len() <= OUTPUT_BYTES, "got {} bytes", output.len());
    assert!(output.ends_with("[truncated]"), "{output:?}");
    Ok(())
}
