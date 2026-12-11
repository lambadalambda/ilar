use std::sync::Arc;
use std::time::Duration;

use futures::{StreamExt, stream};
use ilar::agent::{LOOP_EVENT_CAPACITY, LoopConfig, TurnOutcome, loop_event_channel, run_turn};
use ilar::config::{AgentDefinition, AgentWorkspaceMode, ProjectInstructions};
use ilar::provider::{
    EventStream, FixedProviderResolver, MockProvider, Provider, ProviderEvent, Request, StopReason,
};
use ilar::session::{ContentBlock, SessionEvent, SessionMeta, SessionStore, Usage, new_id};
use ilar::subagent::{JobKind, Notification, RouteOutcome, SubagentSpawner};
use ilar::tools::{ToolContext, ToolRegistry};

fn temp_store() -> (SessionStore, String) {
    let dir = std::env::temp_dir().join(format!("ilar-bg-test-{}", new_id()));
    let store = SessionStore::new(dir);
    let id = new_id();
    store
        .create(SessionMeta {
            session_id: id.clone(),
            parent_id: None,
            agent: "build".into(),
            model: "zai/glm-4.7".into(),
            workspace: None,
            cwd: None,
        })
        .unwrap();
    (store, id)
}

/// Streams a text turn after `delay_ms`.
#[derive(Clone)]
struct DelayedText {
    text: &'static str,
    delay_ms: u64,
}

impl Provider for DelayedText {
    fn stream(&self, _req: Request) -> anyhow::Result<EventStream> {
        let text = self.text.to_string();
        let delay = Duration::from_millis(self.delay_ms);
        Ok(Box::pin(stream::unfold(
            Some((delay, text)),
            |state| async move {
                match state {
                    Some((delay, text)) => {
                        tokio::time::sleep(delay).await;
                        Some((ProviderEvent::TextDelta(text), None))
                    }
                    None => Some((
                        ProviderEvent::TurnComplete {
                            stop_reason: StopReason::EndTurn,
                            usage: Usage::default(),
                        },
                        None,
                    )),
                }
            },
        )))
    }
}

/// Never emits anything (watchdog fodder).
#[derive(Clone)]
struct Silent;

impl Provider for Silent {
    fn stream(&self, _req: Request) -> anyhow::Result<EventStream> {
        Ok(Box::pin(stream::pending()))
    }
}

#[derive(Clone)]
struct NotifyingPending {
    started: Arc<tokio::sync::Notify>,
}

impl Provider for NotifyingPending {
    fn stream(&self, _req: Request) -> anyhow::Result<EventStream> {
        self.started.notify_one();
        Ok(Box::pin(stream::pending()))
    }
}

/// Streams one delta and then hangs, announcing itself once the delta is
/// on its way — a child with partial work worth persisting.
#[derive(Clone)]
struct NotifyingPartialText {
    started: Arc<tokio::sync::Notify>,
}

impl Provider for NotifyingPartialText {
    fn stream(&self, _req: Request) -> anyhow::Result<EventStream> {
        let started = self.started.clone();
        Ok(Box::pin(
            stream::once(async { ProviderEvent::TextDelta("partial answer".into()) }).chain(
                stream::once(async move {
                    started.notify_one();
                    std::future::pending::<ProviderEvent>().await
                }),
            ),
        ))
    }
}

#[derive(Clone)]
struct NotifyingDelayedText {
    started: Arc<tokio::sync::Notify>,
}

impl Provider for NotifyingDelayedText {
    fn stream(&self, _req: Request) -> anyhow::Result<EventStream> {
        self.started.notify_one();
        Ok(Box::pin(
            stream::once(async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                ProviderEvent::TextDelta("finished".into())
            })
            .chain(stream::once(async {
                ProviderEvent::TurnComplete {
                    stop_reason: StopReason::EndTurn,
                    usage: Usage::default(),
                }
            })),
        ))
    }
}

/// Makes the child run one shell command and then hang, so the child is
/// still inside its tool when the task is cancelled.
#[derive(Clone)]
struct BashThenPending {
    command: String,
}

impl Provider for BashThenPending {
    fn stream(&self, request: Request) -> anyhow::Result<EventStream> {
        let ran = request.messages.iter().any(|message| {
            message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
        });
        if ran {
            return Ok(Box::pin(stream::pending()));
        }
        Ok(Box::pin(stream::iter(vec![
            ProviderEvent::ToolCallStarted {
                id: "bash-1".into(),
                name: "bash".into(),
                item_id: None,
            },
            ProviderEvent::ToolCallCompleted {
                id: "bash-1".into(),
                name: "bash".into(),
                input: serde_json::json!({"command": self.command}),
            },
            ProviderEvent::TurnComplete {
                stop_reason: StopReason::ToolUse,
                usage: Usage::default(),
            },
        ])))
    }
}

#[derive(Clone)]
struct NestedBackgroundProvider {
    worktree: std::path::PathBuf,
}

impl Provider for NestedBackgroundProvider {
    fn stream(&self, request: Request) -> anyhow::Result<EventStream> {
        let initial_prompt = request
            .messages
            .first()
            .and_then(|message| message.content.first())
            .and_then(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            });
        if initial_prompt == Some("remain pending") {
            return Ok(Box::pin(stream::pending()));
        }
        let has_tool_result = request.messages.iter().any(|message| {
            message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
        });
        if has_tool_result {
            return Ok(Box::pin(stream::iter(vec![
                ProviderEvent::TextDelta("intermediate finished".into()),
                ProviderEvent::TurnComplete {
                    stop_reason: StopReason::EndTurn,
                    usage: Usage::default(),
                },
            ])));
        }
        Ok(Box::pin(stream::iter(vec![
            ProviderEvent::ToolCallStarted {
                id: "nested-task".into(),
                name: "task".into(),
                item_id: None,
            },
            ProviderEvent::ToolCallCompleted {
                id: "nested-task".into(),
                name: "task".into(),
                input: serde_json::json!({
                    "description": "nested pending",
                    "prompt": "remain pending",
                    "subagent_type": "explore",
                    "background": true,
                    "workspace": {
                        "cwd": self.worktree.clone(),
                        "isolation": "git_worktree"
                    }
                }),
            },
            ProviderEvent::TurnComplete {
                stop_reason: StopReason::ToolUse,
                usage: Usage::default(),
            },
        ])))
    }
}

fn spawner(provider: Arc<dyn Provider>, store: &SessionStore) -> Arc<SubagentSpawner> {
    spawner_for_workspace(
        provider,
        store,
        AgentWorkspaceMode::Mutable,
        std::env::temp_dir(),
    )
}

fn spawner_for_workspace(
    provider: Arc<dyn Provider>,
    store: &SessionStore,
    workspace_mode: AgentWorkspaceMode,
    cwd: std::path::PathBuf,
) -> Arc<SubagentSpawner> {
    Arc::new(
        unwatched_spawner(provider, store, workspace_mode, cwd)
            .with_stall_timeout(Duration::from_millis(400)),
    )
}

/// A spawner whose stall watchdog cannot fire during the test — for
/// cancellation tests, where a 400ms watchdog would race the assertion.
fn patient_spawner(provider: Arc<dyn Provider>, store: &SessionStore) -> Arc<SubagentSpawner> {
    Arc::new(
        unwatched_spawner(
            provider,
            store,
            AgentWorkspaceMode::Mutable,
            std::env::temp_dir(),
        )
        .with_stall_timeout(Duration::from_secs(60)),
    )
}

fn unwatched_spawner(
    provider: Arc<dyn Provider>,
    store: &SessionStore,
    workspace_mode: AgentWorkspaceMode,
    cwd: std::path::PathBuf,
) -> SubagentSpawner {
    SubagentSpawner::new(
        Arc::new(FixedProviderResolver::new(provider)),
        store.clone(),
        vec![AgentDefinition {
            name: "explore".into(),
            description: "explores".into(),
            model: None,
            prompt: "".into(),
            workspace_mode,
            tools: None,
        }],
        cwd,
        0,
        10,
        3,
        ProjectInstructions::Include,
    )
}

/// The production shape of a nested tree: a mutable agent that owns the
/// task tool, and a read-only one that shares its checkout as a
/// foreground child. Watchdog at 400ms.
fn build_and_explore_spawner(
    provider: Arc<dyn Provider>,
    store: &SessionStore,
) -> Arc<SubagentSpawner> {
    let agent = |name: &str, workspace_mode| AgentDefinition {
        name: name.into(),
        description: name.into(),
        model: None,
        prompt: "".into(),
        workspace_mode,
        tools: None,
    };
    Arc::new(
        SubagentSpawner::new(
            Arc::new(FixedProviderResolver::new(provider)),
            store.clone(),
            vec![
                agent("build", AgentWorkspaceMode::Mutable),
                agent("explore", AgentWorkspaceMode::ReadOnly),
            ],
            std::env::temp_dir(),
            0,
            10,
            3,
            ProjectInstructions::Include,
        )
        .with_stall_timeout(Duration::from_millis(400)),
    )
}

/// A read-only spawner whose notification channel holds exactly one
/// permit, so "background capacity is full" is one hung child away.
fn crowded_read_only_spawner(
    provider: Arc<dyn Provider>,
    store: &SessionStore,
) -> Arc<SubagentSpawner> {
    Arc::new(
        unwatched_spawner(
            provider,
            store,
            AgentWorkspaceMode::ReadOnly,
            std::env::temp_dir(),
        )
        // The hung child must stay hung: a watchdog firing would free
        // the permit this test is about.
        .with_stall_timeout(Duration::from_secs(60))
        .with_notification_capacity(1),
    )
}

/// Hangs forever on the prompt "hang", answers anything else at once —
/// one provider for a test that needs a child to occupy a slot and
/// another to finish in it.
#[derive(Clone)]
struct PendingOnHang;

impl Provider for PendingOnHang {
    fn stream(&self, request: Request) -> anyhow::Result<EventStream> {
        let opening = request
            .messages
            .first()
            .and_then(|message| message.content.first())
            .and_then(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            });
        if opening == Some("hang") {
            return Ok(Box::pin(stream::pending()));
        }
        Ok(Box::pin(stream::iter(vec![
            ProviderEvent::TextDelta("answered in the turn".into()),
            ProviderEvent::TurnComplete {
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
            },
        ])))
    }
}

fn task_tool(spawner: Arc<SubagentSpawner>) -> Arc<dyn ilar::tools::Tool> {
    ToolRegistry::builtin()
        .with_subagents(spawner)
        .unwrap()
        .get("task")
        .unwrap()
}

/// The default a read-only agent carries: nothing to merge, nothing to
/// wait for, so the call returns at once and the answer arrives as a
/// notification.
#[tokio::test]
async fn a_read_only_task_defaults_to_background() {
    let (store, session_id) = temp_store();
    let spawner = spawner_for_workspace(
        Arc::new(DelayedText {
            text: "read-only answer",
            delay_ms: 100,
        }),
        &store,
        AgentWorkspaceMode::ReadOnly,
        std::env::temp_dir(),
    );
    let mut notifications = spawner.subscribe();
    let task = task_tool(spawner.clone());
    let ctx = background_tool_context(session_id.clone(), spawner.clone(), &std::env::temp_dir());

    let started = std::time::Instant::now();
    let output = task
        .run(
            serde_json::json!({
                "description": "survey the retries",
                "prompt": "find things",
                "subagent_type": "explore",
            }),
            ctx,
        )
        .await;

    assert!(!output.is_error, "{}", output.content);
    assert!(
        output.content.contains("Background task started"),
        "{}",
        output.content
    );
    assert!(
        started.elapsed() < Duration::from_millis(80),
        "defaulted read-only task blocked the caller: {:?}",
        started.elapsed()
    );
    let notification = tokio::time::timeout(Duration::from_secs(5), notifications.recv())
        .await
        .expect("notification within timeout")
        .expect("notification present");
    assert_eq!(notification.parent_session_id, session_id);
    assert!(
        notification.text.contains("read-only answer"),
        "{}",
        notification.text
    );
    spawner.shutdown().await;
}

/// A mutable task detaches too — a foreground task blocks the parent's
/// conversation, and nothing about editing needs that — and, running
/// in the parent's own checkout, says it holds the write lease so the
/// parent reads rather than edits meanwhile.
#[tokio::test]
async fn a_mutable_task_defaults_to_the_background_and_names_the_held_checkout() {
    let (store, session_id) = temp_store();
    let spawner = spawner_for_workspace(
        Arc::new(DelayedText {
            text: "mutable answer",
            delay_ms: 100,
        }),
        &store,
        AgentWorkspaceMode::Mutable,
        std::env::temp_dir(),
    );
    let mut notifications = spawner.subscribe();
    let task = task_tool(spawner.clone());
    let ctx = background_tool_context(session_id.clone(), spawner.clone(), &std::env::temp_dir());

    let started = std::time::Instant::now();
    let output = task
        .run(
            serde_json::json!({
                "description": "apply the fix",
                "prompt": "edit things",
                "subagent_type": "explore",
            }),
            ctx,
        )
        .await;

    assert!(!output.is_error, "{}", output.content);
    assert!(
        output.content.contains("Background task started"),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("holds this checkout's write lease"),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("are refused until then"),
        "{}",
        output.content
    );
    assert!(
        started.elapsed() < Duration::from_millis(80),
        "defaulted mutable task blocked the caller: {:?}",
        started.elapsed()
    );
    let notification = tokio::time::timeout(Duration::from_secs(5), notifications.recv())
        .await
        .expect("notification within timeout")
        .expect("notification present");
    assert_eq!(notification.parent_session_id, session_id);
    assert!(
        notification.text.contains("mutable answer"),
        "{}",
        notification.text
    );
    spawner.shutdown().await;
}

/// `background: false` is the model saying it is blocked on *this*
/// task, not that it will wait out another job too: behind a detached
/// holder of its checkout it is refused at once, naming the holder, the
/// way edit and bash are. Left detached, the same task queues behind
/// the holder and blocks nothing.
#[tokio::test]
async fn a_foreground_task_behind_a_detached_holder_is_refused_at_once() {
    let (store, session_id) = temp_store();
    let spawner = patient_spawner(
        Arc::new(DelayedText {
            text: "done",
            delay_ms: 10,
        }),
        &store,
    );
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let ctx = background_tool_context(session_id.clone(), spawner.clone(), dir.path());
    let marker = dir.path().join("job-started");
    registry
        .get("bash")
        .unwrap()
        .run(
            serde_json::json!({
                "command": format!("touch {}; sleep 5", marker.display()),
                "run_in_background": true
            }),
            ctx.clone(),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the job holds the checkout");

    let task = registry.get("task").unwrap();
    let started = std::time::Instant::now();
    let refused = task
        .run(
            serde_json::json!({
                "description": "apply the fix",
                "prompt": "edit things",
                "subagent_type": "explore",
                "background": false,
            }),
            ctx.clone(),
        )
        .await;
    assert!(refused.is_error, "{}", refused.content);
    assert!(
        refused
            .content
            .contains("held by the background job \"bash: touch"),
        "{}",
        refused.content
    );
    assert!(
        refused.content.contains("Leave background out"),
        "{}",
        refused.content
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the step waited for the job: {:?}",
        started.elapsed()
    );
    // Refused before anything was set up: no empty task left listed.
    assert!(
        store.children_of(&session_id).is_empty(),
        "a refused task left a session behind"
    );

    let queued = task
        .run(
            serde_json::json!({
                "description": "apply the fix",
                "prompt": "edit things",
                "subagent_type": "explore",
            }),
            ctx,
        )
        .await;
    assert!(!queued.is_error, "{}", queued.content);
    spawner.abort_all();
    spawner.shutdown().await;
}

/// A follow-up to a finished task is a task like any other: it resumes
/// detached unless told otherwise, and the answer comes back as the
/// completion notification instead of holding the parent's step.
#[tokio::test]
async fn a_message_to_a_finished_task_resumes_it_detached() {
    let (store, session_id) = temp_store();
    let spawner = spawner_for_workspace(
        Arc::new(DelayedText {
            text: "resumed answer",
            // Under the spawner's 400 ms stall watchdog, and well over
            // the bound the detached call is held to below.
            delay_ms: 300,
        }),
        &store,
        AgentWorkspaceMode::Mutable,
        std::env::temp_dir(),
    );
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let ctx = background_tool_context(session_id.clone(), spawner.clone(), &std::env::temp_dir());
    let finished = registry
        .get("task")
        .unwrap()
        .run(
            serde_json::json!({
                "description": "apply the fix",
                "prompt": "edit things",
                "subagent_type": "explore",
                "background": false,
            }),
            ctx.clone(),
        )
        .await;
    assert!(!finished.is_error, "{}", finished.content);
    let child_id = finished.child_session_id().unwrap().to_string();

    let started = std::time::Instant::now();
    let output = registry
        .get("task_message")
        .unwrap()
        .run(
            serde_json::json!({
                "task_id": child_id,
                "message": "one more thing: the tests too",
            }),
            ctx,
        )
        .await;

    assert!(!output.is_error, "{}", output.content);
    assert!(
        output.content.contains("Background task started"),
        "{}",
        output.content
    );
    assert_eq!(output.child_session_id(), Some(child_id.as_str()));
    assert!(
        started.elapsed() < Duration::from_millis(150),
        "a defaulted message held the caller for the resumed turn: {:?}",
        started.elapsed()
    );
    let notification = tokio::time::timeout(Duration::from_secs(5), notifications.recv())
        .await
        .expect("notification within timeout")
        .expect("notification present");
    assert_eq!(notification.parent_session_id, session_id);
    assert!(
        notification.text.contains("resumed answer"),
        "{}",
        notification.text
    );
    spawner.shutdown().await;
}

/// An explicit false is the caller saying it is blocked on the answer,
/// and it gets it in the result — for a mutable agent as for any.
#[tokio::test]
async fn an_explicit_foreground_beats_the_default_for_a_mutable_agent() {
    let (store, session_id) = temp_store();
    let spawner = spawner_for_workspace(
        Arc::new(DelayedText {
            text: "mutable answer",
            delay_ms: 10,
        }),
        &store,
        AgentWorkspaceMode::Mutable,
        std::env::temp_dir(),
    );
    let task = task_tool(spawner.clone());
    let ctx = background_tool_context(session_id, spawner.clone(), &std::env::temp_dir());

    let output = task
        .run(
            serde_json::json!({
                "description": "apply the fix",
                "prompt": "edit things",
                "subagent_type": "explore",
                "background": false,
            }),
            ctx,
        )
        .await;

    assert!(!output.is_error, "{}", output.content);
    assert!(
        output.content.contains("mutable answer"),
        "{}",
        output.content
    );
    assert!(output.content.contains("(task_id:"), "{}", output.content);
    assert!(
        !output.content.contains("Background task started"),
        "{}",
        output.content
    );
}

/// An explicit false beats the read-only default: the caller says it
/// needs the answer now, and gets it in the result.
#[tokio::test]
async fn an_explicit_foreground_beats_the_read_only_default() {
    let (store, session_id) = temp_store();
    let spawner = spawner_for_workspace(
        Arc::new(DelayedText {
            text: "answer in hand",
            delay_ms: 10,
        }),
        &store,
        AgentWorkspaceMode::ReadOnly,
        std::env::temp_dir(),
    );
    let task = task_tool(spawner.clone());
    let ctx = background_tool_context(session_id, spawner.clone(), &std::env::temp_dir());

    let output = task
        .run(
            serde_json::json!({
                "description": "survey the retries",
                "prompt": "find things",
                "subagent_type": "explore",
                "background": false,
            }),
            ctx,
        )
        .await;

    assert!(!output.is_error, "{}", output.content);
    assert!(
        output.content.contains("answer in hand"),
        "{}",
        output.content
    );
    assert!(
        !output.content.contains("Background task started"),
        "{}",
        output.content
    );
}

/// And an explicit true says the same thing the default does — with
/// one difference this test does not reach: at full capacity the
/// default demotes to the foreground, an explicit true errors.
#[tokio::test]
async fn an_explicit_background_is_the_default_said_out_loud() {
    let (store, session_id) = temp_store();
    let spawner = spawner_for_workspace(
        Arc::new(DelayedText {
            text: "deferred answer",
            delay_ms: 100,
        }),
        &store,
        AgentWorkspaceMode::Mutable,
        std::env::temp_dir(),
    );
    let mut notifications = spawner.subscribe();
    let task = task_tool(spawner.clone());
    let ctx = background_tool_context(session_id, spawner.clone(), &std::env::temp_dir());

    let output = task
        .run(
            serde_json::json!({
                "description": "deferred edit",
                "prompt": "edit things",
                "subagent_type": "explore",
                "background": true,
            }),
            ctx,
        )
        .await;

    assert!(!output.is_error, "{}", output.content);
    assert!(
        output.content.contains("Background task started"),
        "{}",
        output.content
    );
    let notification = tokio::time::timeout(Duration::from_secs(5), notifications.recv())
        .await
        .expect("notification within timeout")
        .expect("notification present");
    assert!(
        notification.text.contains("deferred answer"),
        "{}",
        notification.text
    );
    spawner.shutdown().await;
}

/// The default is ilar's choice, not the model's, so a full background
/// channel demotes it to the foreground instead of refusing work the
/// caller never asked to defer — and the result says what happened.
#[tokio::test]
async fn a_defaulted_background_task_runs_in_the_foreground_at_capacity() {
    let (store, session_id) = temp_store();
    let spawner = crowded_read_only_spawner(Arc::new(PendingOnHang), &store);
    let task = task_tool(spawner.clone());

    let occupant = task
        .run(
            serde_json::json!({
                "description": "occupy the slot",
                "prompt": "hang",
                "subagent_type": "explore",
                "background": true,
            }),
            background_tool_context(session_id.clone(), spawner.clone(), &std::env::temp_dir()),
        )
        .await;
    assert!(!occupant.is_error, "{}", occupant.content);

    let output = task
        .run(
            serde_json::json!({
                "description": "survey the retries",
                "prompt": "find things",
                "subagent_type": "explore",
            }),
            background_tool_context(session_id, spawner.clone(), &std::env::temp_dir()),
        )
        .await;

    assert!(!output.is_error, "{}", output.content);
    assert!(
        output.content.contains("answered in the turn"),
        "{}",
        output.content
    );
    assert!(
        !output.content.contains("Background task started"),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("Ran in the foreground"),
        "the demotion went unsaid: {}",
        output.content
    );
    assert!(
        output.content.contains("background capacity was full"),
        "{}",
        output.content
    );
    spawner.shutdown().await;
}

/// An explicit background: true is a request, and a request that cannot
/// be met is an error, exactly as before.
#[tokio::test]
async fn an_explicit_background_task_still_fails_at_capacity() {
    let (store, session_id) = temp_store();
    let spawner = crowded_read_only_spawner(Arc::new(PendingOnHang), &store);
    let task = task_tool(spawner.clone());

    let occupant = task
        .run(
            serde_json::json!({
                "description": "occupy the slot",
                "prompt": "hang",
                "subagent_type": "explore",
                "background": true,
            }),
            background_tool_context(session_id.clone(), spawner.clone(), &std::env::temp_dir()),
        )
        .await;
    assert!(!occupant.is_error, "{}", occupant.content);

    let output = task
        .run(
            serde_json::json!({
                "description": "another deferred survey",
                "prompt": "find things",
                "subagent_type": "explore",
                "background": true,
            }),
            background_tool_context(session_id, spawner.clone(), &std::env::temp_dir()),
        )
        .await;

    assert!(output.is_error, "{}", output.content);
    assert!(
        output
            .content
            .contains("too many background tasks and jobs"),
        "{}",
        output.content
    );
    spawner.shutdown().await;
}

/// A workspace lease no longer pins delegation to the turn: reads are
/// advisory, so the defaulted read-only task detaches and reports back
/// as a notification even while the caller holds the checkout.
#[tokio::test]
async fn a_leased_parent_detaches_a_defaulted_read_only_task() {
    let (store, session_id) = temp_store();
    let spawner = spawner_for_workspace(
        Arc::new(DelayedText {
            text: "nested read-only answer",
            delay_ms: 10,
        }),
        &store,
        AgentWorkspaceMode::ReadOnly,
        std::env::temp_dir(),
    );
    let task = task_tool(spawner.clone());
    let mut ctx = background_tool_context(session_id, spawner.clone(), &std::env::temp_dir());
    ctx.workspace_lease = Some(
        spawner
            .workspace()
            .acquire_lease(ilar::tools::WorkspaceAccess::Mutating)
            .await,
    );

    let output = task
        .run(
            serde_json::json!({
                "description": "check the callers",
                "prompt": "find things",
                "subagent_type": "explore",
            }),
            ctx,
        )
        .await;

    assert!(!output.is_error, "{}", output.content);
    assert!(
        output.content.contains("Background task started"),
        "{}",
        output.content
    );
    spawner.shutdown().await;
}

fn git(cwd: &std::path::Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn repository_beneath(parent: &std::path::Path, name: &str) -> std::path::PathBuf {
    let root = parent.join(name);
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.name", "ilar tests"]);
    git(&root, &["config", "user.email", "ilar@example.invalid"]);
    // Hermetic: a developer machine that signs commits would otherwise
    // hand these fixtures to its real signer.
    git(&root, &["config", "commit.gpgsign", "false"]);
    std::fs::write(root.join("README.md"), "test\n").unwrap();
    git(&root, &["add", "README.md"]);
    git(&root, &["commit", "-qm", "initial"]);
    root
}

fn repository_with_worktree() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let root = repository_beneath(temp.path(), "root");
    let worktree = temp.path().join("isolated-worktree");
    git(
        &root,
        &[
            "worktree",
            "add",
            "-qb",
            "notification-test",
            worktree.to_str().unwrap(),
        ],
    );
    (temp, root, worktree)
}

/// Streams its text only once every barrier participant is streaming at
/// the same time — the provider-side proof that tasks ran concurrently.
#[derive(Clone)]
struct RendezvousText {
    barrier: Arc<tokio::sync::Barrier>,
}

impl Provider for RendezvousText {
    fn stream(&self, _req: Request) -> anyhow::Result<EventStream> {
        let barrier = self.barrier.clone();
        Ok(Box::pin(
            stream::once(async move {
                barrier.wait().await;
                ProviderEvent::TextDelta("met in the middle".into())
            })
            .chain(stream::once(async {
                ProviderEvent::TurnComplete {
                    stop_reason: StopReason::EndTurn,
                    usage: Usage::default(),
                }
            })),
        ))
    }
}

/// The issue's wave-orchestration shape: a session whose cwd sits above
/// its repositories runs mutable tasks in worktrees of two different
/// repositories beneath it, concurrently. Each request anchors to the
/// repository containing its requested path — the session cwd is in no
/// repository — and the two checkouts key distinct locks, so neither
/// task waits on the other. The rendezvous provider only completes when
/// both children stream at once; serialization deadlocks it into the
/// timeout.
#[tokio::test]
async fn a_session_above_two_repositories_runs_mutable_worktree_tasks_concurrently() {
    let (store, session_id) = temp_store();
    let temp = tempfile::tempdir().unwrap();
    let alpha = repository_beneath(temp.path(), "alpha");
    let beta = repository_beneath(temp.path(), "beta");
    let alpha_task = temp.path().join("alpha-task");
    let beta_task = temp.path().join("beta-task");
    git(
        &alpha,
        &[
            "worktree",
            "add",
            "-qb",
            "wave-alpha",
            alpha_task.to_str().unwrap(),
        ],
    );
    git(
        &beta,
        &[
            "worktree",
            "add",
            "-qb",
            "wave-beta",
            beta_task.to_str().unwrap(),
        ],
    );
    let spawner = Arc::new(
        unwatched_spawner(
            Arc::new(RendezvousText {
                barrier: Arc::new(tokio::sync::Barrier::new(2)),
            }),
            &store,
            AgentWorkspaceMode::Mutable,
            temp.path().to_path_buf(),
        )
        // The children idle at the barrier until both arrive; a short
        // watchdog would read that as a stall and break the rendezvous.
        .with_stall_timeout(Duration::from_secs(60)),
    );
    let task = task_tool(spawner.clone());
    let ctx = background_tool_context(session_id, spawner.clone(), temp.path());

    let first = task.run(
        serde_json::json!({
            "description": "mutate alpha",
            "prompt": "edit alpha",
            "subagent_type": "explore",
            "background": false,
            "workspace": {"cwd": alpha_task.clone(), "isolation": "git_worktree"},
        }),
        ctx.clone(),
    );
    let second = task.run(
        serde_json::json!({
            "description": "mutate beta",
            "prompt": "edit beta",
            "subagent_type": "explore",
            "background": false,
            "workspace": {"cwd": beta_task.clone(), "isolation": "git_worktree"},
        }),
        ctx,
    );
    let (first, second) = tokio::time::timeout(
        Duration::from_secs(10),
        futures::future::join(first, second),
    )
    .await
    .expect("tasks serialized: the rendezvous never completed");

    assert!(!first.is_error, "{}", first.content);
    assert!(!second.is_error, "{}", second.content);
    assert!(
        first.content.contains("met in the middle"),
        "{}",
        first.content
    );
    assert!(
        second.content.contains("met in the middle"),
        "{}",
        second.content
    );
}

/// The task tool's refusal names the path it examined: a requested
/// workspace in no Git repository is blamed itself — not the session
/// cwd, which misled an orchestrator through four failed attempts.
#[tokio::test]
async fn a_workspace_in_no_repository_is_blamed_itself() {
    let (store, session_id) = temp_store();
    let temp = tempfile::tempdir().unwrap();
    let plain = temp.path().join("plain-directory");
    std::fs::create_dir(&plain).unwrap();
    let spawner = spawner_for_workspace(
        Arc::new(DelayedText {
            text: "never reached",
            delay_ms: 1,
        }),
        &store,
        AgentWorkspaceMode::Mutable,
        temp.path().to_path_buf(),
    );
    let task = task_tool(spawner.clone());
    let ctx = background_tool_context(session_id, spawner, temp.path());

    let output = task
        .run(
            serde_json::json!({
                "description": "doomed",
                "prompt": "work",
                "subagent_type": "explore",
                "workspace": {"cwd": plain.clone(), "isolation": "git_worktree"},
            }),
            ctx,
        )
        .await;

    assert!(output.is_error, "{}", output.content);
    let examined = std::fs::canonicalize(&plain).unwrap();
    assert!(
        output.content.contains(&format!("{examined:?}")),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("not inside a Git repository"),
        "{}",
        output.content
    );
}

fn remove_worktree(root: &std::path::Path, worktree: &std::path::Path) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["worktree", "remove", "--force"])
        .arg(worktree)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git worktree remove: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Reads are advisory: a leased child detaching a read-only task is
/// fine now — the reader takes no lock, shares no lease, and simply
/// tolerates the tree shifting while it looks. (This call used to be
/// the "cannot outlive a parent workspace lease" error.)
#[tokio::test]
async fn leased_child_detaches_a_background_reader() {
    let (store, session_id) = temp_store();
    let spawner = spawner_for_workspace(
        Arc::new(MockProvider::new(vec![])),
        &store,
        AgentWorkspaceMode::ReadOnly,
        std::env::temp_dir(),
    );
    let task = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap()
        .get("task")
        .unwrap();
    let mut ctx = background_tool_context(session_id, spawner.clone(), &std::env::temp_dir());
    ctx.workspace_lease = Some(
        spawner
            .workspace()
            .acquire_lease(ilar::tools::WorkspaceAccess::Mutating)
            .await,
    );

    let output = task
        .run(
            serde_json::json!({
                "description": "nested detached",
                "prompt": "work",
                "subagent_type": "explore",
                "background": true,
            }),
            ctx,
        )
        .await;

    assert!(!output.is_error, "{}", output.content);
    assert!(
        output.content.contains("Background task started"),
        "{}",
        output.content
    );
    spawner.shutdown().await;
}

fn bg_call(id: &str) -> ProviderEvent {
    ProviderEvent::ToolCallCompleted {
        id: id.into(),
        name: "task".into(),
        input: serde_json::json!({
            "description": "bg explore",
            "prompt": "find things",
            "subagent_type": "explore",
            "background": true,
        }),
    }
}

fn background_tool_context(
    session_id: String,
    spawner: Arc<SubagentSpawner>,
    cwd: &std::path::Path,
) -> ToolContext {
    let mut ctx = ToolContext::root(cwd.to_path_buf()).with_subagents(spawner);
    ctx.session_id = session_id;
    ctx
}

#[tokio::test]
async fn background_bash_returns_job_id_and_notifies_once() {
    let (store, session_id) = temp_store();
    let spawner = spawner(Arc::new(MockProvider::new(vec![])), &store);
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let ctx = background_tool_context(session_id.clone(), spawner, std::env::temp_dir().as_ref());

    let started = std::time::Instant::now();
    let outcomes = ilar::tools::executor::execute_calls(
        vec![ilar::tools::executor::ToolCall {
            id: "background-bash".into(),
            name: "bash".into(),
            input: serde_json::json!({
                "command": "sleep 0.2; printf benchmark-done",
                "run_in_background": true
            }),
        }],
        |name| registry.get(name),
        ctx,
        tokio_util::sync::CancellationToken::new(),
    )
    .await;
    let output = &outcomes[0].output;
    assert!(!output.is_error, "{}", output.content);
    assert!(
        output.content.contains("Background job"),
        "{}",
        output.content
    );
    assert!(output.content.contains("call wait"), "{}", output.content);
    let job_id = output
        .content
        .split_whitespace()
        .nth(2)
        .expect("job ID in launch output");
    assert!(started.elapsed() < Duration::from_millis(150));

    let notification = tokio::time::timeout(Duration::from_secs(2), notifications.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(notification.parent_session_id, session_id);
    assert!(
        notification.text.contains("benchmark-done"),
        "{}",
        notification.text
    );
    assert!(notification.text.contains(job_id), "{}", notification.text);
    assert!(!notification.is_error);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), notifications.recv())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn contended_background_bash_still_returns_immediately() {
    let (store, session_id) = temp_store();
    let spawner = spawner(Arc::new(MockProvider::new(vec![])), &store);
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let ctx = background_tool_context(session_id, spawner, std::env::temp_dir().as_ref());
    let permit = ctx
        .workspace
        .acquire(ilar::tools::WorkspaceAccess::Mutating)
        .await;
    let started = std::time::Instant::now();
    let output = registry
        .get("bash")
        .unwrap()
        .run(
            serde_json::json!({"command": "printf queued", "run_in_background": true}),
            ctx,
        )
        .await;
    assert!(!output.is_error);
    assert!(started.elapsed() < Duration::from_millis(100));
    drop(permit);
    let notification = notifications.recv().await.unwrap();
    assert!(notification.text.contains("queued"));
}

/// A background job names itself with the command it runs, and that
/// name rides its notification into the transcript as text — where
/// nothing redacts it later. The command is redacted where the job is
/// named, exactly as the tool row's copy is.
#[tokio::test]
async fn a_background_command_is_redacted_in_the_job_it_names() {
    let (store, session_id) = temp_store();
    let spawner = spawner(Arc::new(MockProvider::new(vec![])), &store);
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let ctx = background_tool_context(session_id, spawner, std::env::temp_dir().as_ref());
    let output = registry
        .get("bash")
        .unwrap()
        .run(
            serde_json::json!({
                // The secret is an argument, not output: what the job
                // prints is data and is not this test's business.
                "command": "printf queued && true --api-key=opaque-deploy-token",
                "run_in_background": true,
            }),
            ctx,
        )
        .await;
    assert!(!output.is_error, "{}", output.content);

    let notification = notifications.recv().await.unwrap();
    assert!(
        !notification.description.contains("opaque-deploy-token"),
        "{}",
        notification.description
    );
    assert!(
        !notification.text.contains("opaque-deploy-token"),
        "{}",
        notification.text
    );
    assert!(
        notification.description.contains("<redacted>"),
        "{}",
        notification.description
    );
}

#[tokio::test]
async fn background_tool_must_be_the_only_call_in_a_step() {
    let (store, session_id) = temp_store();
    let spawner = spawner(Arc::new(MockProvider::new(vec![])), &store);
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let ctx = background_tool_context(session_id, spawner, std::env::temp_dir().as_ref());
    let outcomes = ilar::tools::executor::execute_calls(
        vec![
            ilar::tools::executor::ToolCall {
                id: "background".into(),
                name: "bash".into(),
                input: serde_json::json!({"command": "printf nope", "run_in_background": true}),
            },
            ilar::tools::executor::ToolCall {
                id: "read".into(),
                name: "read".into(),
                input: serde_json::json!({"path": "missing"}),
            },
        ],
        |name| registry.get(name),
        ctx,
        tokio_util::sync::CancellationToken::new(),
    )
    .await;
    assert!(outcomes[0].output.is_error);
    assert!(outcomes[0].output.content.contains("only tool call"));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), notifications.recv())
            .await
            .is_err()
    );
}

/// Background work belongs to the session, not to the turn that started
/// it: Esc on a turn held open by `wait` must not stop the build it waits
/// for. Cancel-all and the task's own cancel still stop it.
#[tokio::test]
async fn background_bash_outlives_the_root_turn() {
    let (store, session_id) = temp_store();
    let spawner = spawner(Arc::new(MockProvider::new(vec![])), &store);
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("root-cancelled");
    let root_cancel = tokio_util::sync::CancellationToken::new();
    let mut ctx = background_tool_context(session_id, spawner, dir.path());
    ctx.cancel = root_cancel.clone();
    registry
        .get("bash")
        .unwrap()
        .run(
            serde_json::json!({
                "command": format!("sleep 1; touch {}", marker.display()),
                "run_in_background": true
            }),
            ctx,
        )
        .await;
    root_cancel.cancel();
    let notification = tokio::time::timeout(Duration::from_secs(5), notifications.recv())
        .await
        .expect("the job reported")
        .unwrap();
    assert!(
        notification.text.contains("completed"),
        "{}",
        notification.text
    );
    assert!(marker.exists());
}

/// A nested task outlives the root turn as its parent does, and
/// cancel-all still reaches it after that parent has finished.
#[tokio::test]
async fn cancel_all_reaches_a_nested_task_the_root_turn_does_not() {
    let (_repo, root, worktree) = repository_with_worktree();
    let (store, session_id) = temp_store();
    let provider = NestedBackgroundProvider {
        worktree: worktree.clone(),
    };
    let spawner = spawner_for_workspace(
        Arc::new(provider),
        &store,
        AgentWorkspaceMode::Mutable,
        root.clone(),
    );
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let root_cancel = tokio_util::sync::CancellationToken::new();
    let mut context = background_tool_context(session_id, spawner.clone(), &root);
    context.cancel = root_cancel.clone();

    let started = registry
        .get("task")
        .unwrap()
        .run(
            serde_json::json!({
                "description": "intermediate parent",
                "prompt": "launch nested",
                "subagent_type": "explore",
                "background": true,
            }),
            context,
        )
        .await;
    assert!(!started.is_error, "{}", started.content);
    let parent_finished = tokio::time::timeout(Duration::from_secs(2), notifications.recv())
        .await
        .expect("intermediate task should finish")
        .expect("intermediate notification should be present");
    assert!(!parent_finished.is_error, "{}", parent_finished.text);

    root_cancel.cancel();
    assert!(
        tokio::time::timeout(Duration::from_millis(300), notifications.recv())
            .await
            .is_err(),
        "the root turn's end reached the nested task"
    );
    spawner.abort_all();
    let nested_cancelled = tokio::time::timeout(Duration::from_secs(2), notifications.recv())
        .await
        .expect("cancel-all reaches the nested task")
        .expect("nested cancellation notification should be present");
    assert!(nested_cancelled.is_error, "{}", nested_cancelled.text);
    assert_eq!(nested_cancelled.description, "nested pending");
    assert!(
        nested_cancelled.text.contains("cancelled") || nested_cancelled.text.contains("aborted"),
        "{}",
        nested_cancelled.text
    );

    spawner.shutdown().await;
}

#[tokio::test]
async fn background_subagent_max_iterations_is_error() {
    let (store, session_id) = temp_store();
    let spawner = Arc::new(
        SubagentSpawner::new(
            Arc::new(FixedProviderResolver::new(Arc::new(MockProvider::new(
                vec![],
            )))),
            store,
            vec![AgentDefinition {
                name: "explore".into(),
                description: "explores".into(),
                model: None,
                prompt: String::new(),
                workspace_mode: AgentWorkspaceMode::Mutable,
                tools: None,
            }],
            std::env::temp_dir(),
            0,
            10,
            3,
            ProjectInstructions::Include,
        )
        .with_loop_config(LoopConfig {
            max_iterations: 0,
            ..LoopConfig::default()
        }),
    );
    let mut notifications = spawner.subscribe();
    let task = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap()
        .get("task")
        .unwrap();

    let started = task
        .run(
            serde_json::json!({
                "description": "bounded background",
                "prompt": "work",
                "subagent_type": "explore",
                "background": true,
            }),
            background_tool_context(session_id, spawner.clone(), std::env::temp_dir().as_ref()),
        )
        .await;
    assert!(!started.is_error, "{}", started.content);
    let notification = tokio::time::timeout(Duration::from_secs(2), notifications.recv())
        .await
        .expect("bounded task should notify")
        .expect("bounded task notification should be present");
    assert!(notification.is_error, "{}", notification.text);
    assert!(
        notification.text.contains("iteration"),
        "{}",
        notification.text
    );

    spawner.shutdown().await;
}

/// Delegating the read is still the read: a child of a context that
/// withholds a path cannot name it either, or a room's seat would get
/// its person's memory back through `task`.
#[tokio::test]
async fn a_child_inherits_the_paths_its_parent_withholds() {
    let (store, session_id) = temp_store();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let withheld = cwd.join("memory");
    std::fs::create_dir_all(&withheld).unwrap();
    std::fs::write(withheld.join("USER.md"), "what it knows about a person").unwrap();
    let child = MockProvider::new(vec![
        vec![
            ProviderEvent::ToolCallStarted {
                id: "child-read".into(),
                name: "read".into(),
                item_id: None,
            },
            ProviderEvent::ToolCallCompleted {
                id: "child-read".into(),
                name: "read".into(),
                input: serde_json::json!({
                    "path": withheld.join("USER.md").to_str().unwrap(),
                }),
            },
            ProviderEvent::TurnComplete {
                stop_reason: StopReason::ToolUse,
                usage: Default::default(),
            },
        ],
        vec![
            ProviderEvent::TextDelta("nothing to report".into()),
            ProviderEvent::TurnComplete {
                stop_reason: StopReason::EndTurn,
                usage: Default::default(),
            },
        ],
    ]);
    let spawner = spawner_for_workspace(
        Arc::new(child),
        &store,
        AgentWorkspaceMode::Mutable,
        cwd.clone(),
    );
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let mut ctx = ToolContext::root(cwd.clone())
        .with_subagents(spawner.clone())
        .with_withheld(Arc::from(vec![withheld.clone()]));
    ctx.session_id = session_id.clone();
    let output = registry
        .get("task")
        .unwrap()
        .run(
            serde_json::json!({
                "description": "look something up",
                "prompt": "find out what you can",
                "subagent_type": "explore",
                "background": false,
            }),
            ctx,
        )
        .await;
    assert!(!output.is_error, "{}", output.content);

    let child_id = store
        .children_of(&session_id)
        .first()
        .map(|child| child.id.clone())
        .or_else(|| {
            store
                .list()
                .into_iter()
                .find(|summary| summary.id != session_id)
                .map(|summary| summary.id)
        })
        .expect("the child ran");
    let results: Vec<String> = store
        .load(&child_id)
        .unwrap()
        .events()
        .iter()
        .filter_map(|event| match event {
            SessionEvent::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 1, "{results:?}");
    assert!(
        results[0].contains("not available in this chat"),
        "the child read it anyway: {results:?}"
    );
    assert!(
        !results[0].contains("what it knows about a person"),
        "{results:?}"
    );
    spawner.shutdown().await;
}

#[tokio::test]
async fn foreground_child_rejects_detached_workspace_mutation() {
    let (store, session_id) = temp_store();
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("nested-root-cancelled");
    let child = MockProvider::new(vec![
        vec![
            ProviderEvent::ToolCallStarted {
                id: "nested-bash".into(),
                name: "bash".into(),
                item_id: None,
            },
            ProviderEvent::ToolCallCompleted {
                id: "nested-bash".into(),
                name: "bash".into(),
                input: serde_json::json!({
                    "command": format!("sleep 1; touch {}", marker.display()),
                    "run_in_background": true
                }),
            },
            ProviderEvent::TurnComplete {
                stop_reason: StopReason::ToolUse,
                usage: Default::default(),
            },
        ],
        vec![
            ProviderEvent::TextDelta("child continues".into()),
            ProviderEvent::TurnComplete {
                stop_reason: StopReason::EndTurn,
                usage: Default::default(),
            },
        ],
    ]);
    let spawner = spawner(Arc::new(child), &store);
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let mut ctx = background_tool_context(session_id, spawner, dir.path());
    ctx.cancel = tokio_util::sync::CancellationToken::new();
    let output = registry
        .get("task")
        .unwrap()
        .run(
            serde_json::json!({
                "description": "nested background Bash",
                "prompt": "launch benchmark",
                "subagent_type": "explore",
                "background": false,
            }),
            ctx,
        )
        .await;
    assert!(!output.is_error, "{}", output.content);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), notifications.recv())
            .await
            .is_err(),
        "detached Bash unexpectedly started"
    );
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(!marker.exists());
}

#[tokio::test]
async fn shutdown_seals_background_registry() {
    let (store, session_id) = temp_store();
    let spawner = spawner(Arc::new(MockProvider::new(vec![])), &store);
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    spawner.shutdown().await;
    let output = registry
        .get("bash")
        .unwrap()
        .run(
            serde_json::json!({"command": "printf nope", "run_in_background": true}),
            background_tool_context(session_id, spawner.clone(), std::env::temp_dir().as_ref()),
        )
        .await;
    assert!(output.is_error);
    assert!(
        output.content.contains("shutting down"),
        "{}",
        output.content
    );
    assert_eq!(spawner.running_background(), 0);
}

#[tokio::test]
async fn background_bash_timeout_is_overridable() {
    let (store, session_id) = temp_store();
    let spawner = spawner(Arc::new(MockProvider::new(vec![])), &store);
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let ctx = background_tool_context(session_id, spawner, std::env::temp_dir().as_ref());
    let output = registry
        .get("bash")
        .unwrap()
        .run(
            serde_json::json!({
                "command": "sleep 10",
                "run_in_background": true,
                "timeout_ms": 1000
            }),
            ctx,
        )
        .await;
    assert!(!output.is_error);

    let notification = tokio::time::timeout(Duration::from_secs(2), notifications.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(notification.is_error);
    assert!(
        notification.text.contains("timed out after 1s"),
        "{}",
        notification.text
    );
}

#[tokio::test]
async fn a_background_job_sits_in_the_running_registry_while_it_runs() {
    let (store, session_id) = temp_store();
    let spawner = spawner(Arc::new(MockProvider::new(vec![])), &store);
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let ctx = background_tool_context(
        session_id.clone(),
        spawner.clone(),
        std::env::temp_dir().as_ref(),
    );
    let output = registry
        .get("bash")
        .unwrap()
        .run(
            serde_json::json!({"command": "sleep 1", "run_in_background": true}),
            ctx,
        )
        .await;
    assert!(!output.is_error, "{}", output.content);
    // On the panel from the start, as a job of this session.
    let mut listed = false;
    for _ in 0..100 {
        if spawner.running_tasks().iter().any(|task| {
            task.agent == "job"
                && task.job == Some(JobKind::Bash)
                && task.description.starts_with("bash: sleep 1")
                && task.session_id == session_id
                && task.background
                && !task.delivering
        }) {
            listed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(listed, "{:?}", spawner.running_tasks());
    // And gone once it has reported.
    tokio::time::timeout(Duration::from_secs(5), notifications.recv())
        .await
        .unwrap()
        .unwrap();
    for _ in 0..100 {
        if spawner.running_tasks().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(spawner.running_tasks().is_empty());
}

#[tokio::test]
async fn cancelling_background_bash_kills_work_and_notifies() {
    let (store, session_id) = temp_store();
    let spawner = spawner(Arc::new(MockProvider::new(vec![])), &store);
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("should-not-exist");
    let command = format!("sleep 1; touch {}", marker.display());
    let ctx = background_tool_context(session_id, spawner.clone(), dir.path());
    registry
        .get("bash")
        .unwrap()
        .run(
            serde_json::json!({"command": command, "run_in_background": true}),
            ctx,
        )
        .await;
    spawner.abort_all();

    let notification = tokio::time::timeout(Duration::from_secs(2), notifications.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(notification.is_error);
    assert!(
        notification.text.contains("cancelled"),
        "{}",
        notification.text
    );
    tokio::time::timeout(Duration::from_secs(1), async {
        while spawner.running_background() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancelled job handle was not cleaned up");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(!marker.exists(), "cancelled process continued running");
}

#[tokio::test]
async fn background_bash_holds_workspace_until_completion() {
    let (store, session_id) = temp_store();
    let spawner = spawner(Arc::new(MockProvider::new(vec![])), &store);
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let background_started = dir.path().join("background-started");
    let ctx = background_tool_context(session_id, spawner, dir.path());
    registry
        .get("bash")
        .unwrap()
        .run(
            serde_json::json!({
                "command": format!("touch {}; sleep 0.2; printf background-finished", background_started.display()),
                "run_in_background": true
            }),
            ctx.clone(),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(1), async {
        while !background_started.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("background Bash did not acquire the workspace");

    // Refused at once rather than held: the step would otherwise sit
    // until the job reports, and nothing the person says could reach
    // the model meanwhile.
    let write_after = || {
        ilar::tools::executor::execute_calls(
            vec![ilar::tools::executor::ToolCall {
                id: "write-after-background".into(),
                name: "write".into(),
                input: serde_json::json!({"path": "after.txt", "content": "foreground"}),
            }],
            |name| registry.get(name),
            ctx.clone(),
            tokio_util::sync::CancellationToken::new(),
        )
    };
    let refused = write_after().await;
    assert!(refused[0].output.is_error, "{}", refused[0].output.content);
    // Named: `tasks` does not list a bash job, so "another job" would
    // leave the model nowhere to look.
    assert!(
        refused[0]
            .output
            .content
            .contains("held by the background job \"bash: touch"),
        "{}",
        refused[0].output.content
    );
    assert!(
        !dir.path().join("after.txt").exists(),
        "a refused write touched the checkout"
    );

    let notification = notifications.recv().await.unwrap();
    assert!(notification.text.contains("background-finished"));
    // The job lets go of the checkout before it reports, so the
    // notification is a safe moment to retry.
    let outcomes = write_after().await;
    assert!(
        !outcomes[0].output.is_error,
        "{}",
        outcomes[0].output.content
    );
}

#[tokio::test]
async fn background_task_returns_immediately_and_notifies_once() {
    let (store, session_id) = temp_store();
    // Child takes 300ms — the tool call must return well before that.
    let spawner = spawner(
        Arc::new(DelayedText {
            text: "bg found it",
            delay_ms: 300,
        }),
        &store,
    );
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();

    let parent = MockProvider::new(vec![
        vec![
            ProviderEvent::ToolCallStarted {
                id: "t1".into(),
                name: "task".into(),
                item_id: None,
            },
            bg_call("t1"),
            ProviderEvent::TurnComplete {
                stop_reason: StopReason::ToolUse,
                usage: Default::default(),
            },
        ],
        vec![
            ProviderEvent::TextDelta("meanwhile".into()),
            ProviderEvent::TurnComplete {
                stop_reason: StopReason::EndTurn,
                usage: Default::default(),
            },
        ],
    ]);

    let (tx, _) = loop_event_channel(LOOP_EVENT_CAPACITY);
    let start = std::time::Instant::now();
    let outcome = run_turn(
        &parent,
        &registry,
        &store,
        &session_id,
        "go",
        &[],
        None,
        LoopConfig::default(),
        tx,
        tokio_util::sync::CancellationToken::new(),
        ToolContext::root(std::env::temp_dir()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(outcome, TurnOutcome::Completed);
    // The tool result came back fast (child still running).
    assert!(
        start.elapsed() < Duration::from_millis(200),
        "background task blocked the turn: {:?}",
        start.elapsed()
    );
    let session = store.load(&session_id).unwrap();
    let results = &session.transcript()[2].content;
    let launch = match &results[0] {
        ContentBlock::ToolResult {
            content,
            is_error: false,
            ..
        } => content,
        result => panic!("expected successful task result, got {result:?}"),
    };
    assert!(launch.to_lowercase().contains("background"), "{launch}");
    assert!(launch.contains("separate follow-up turn"), "{launch}");
    assert!(launch.contains("disjoint"), "{launch}");
    assert!(
        launch.contains("Do not perform this task's scope"),
        "{launch}"
    );
    assert!(launch.contains("Do not sleep, poll, or check"), "{launch}");
    // A model waits with the wait tool, or by ending its turn — but not
    // with an early answer.
    assert!(launch.contains("call wait"), "{launch}");
    assert!(
        launch.contains("end your response with a one-line status, not an answer"),
        "{launch}"
    );

    // Exactly one notification arrives with the child's answer.
    let notification = tokio::time::timeout(Duration::from_secs(5), notifications.recv())
        .await
        .expect("notification within timeout")
        .expect("notification present");
    assert!(
        notification.text.contains("bg found it"),
        "got: {}",
        notification.text
    );
    assert_eq!(notification.parent_session_id, session_id);
    // No second notification.
    assert!(
        tokio::time::timeout(Duration::from_millis(200), notifications.recv())
            .await
            .is_err(),
        "duplicate notification"
    );
}

#[tokio::test]
async fn cancelled_background_task_persists_its_partial_answer() {
    let (store, session_id) = temp_store();
    let started = Arc::new(tokio::sync::Notify::new());
    // The watchdog must not steal the cancellation this test is about.
    let spawner = patient_spawner(
        Arc::new(NotifyingPartialText {
            started: started.clone(),
        }),
        &store,
    );
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let ctx = background_tool_context(session_id, spawner.clone(), std::env::temp_dir().as_ref());

    let out = registry
        .get("task")
        .unwrap()
        .run(
            serde_json::json!({
                "description": "cancelled bg",
                "prompt": "work",
                "subagent_type": "explore",
                "background": true,
            }),
            ctx,
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let child_id = out
        .child_session_id()
        .expect("background task names its session")
        .to_string();
    started.notified().await;
    spawner.abort_all();

    let notification = tokio::time::timeout(Duration::from_secs(5), notifications.recv())
        .await
        .expect("cancellation notification")
        .expect("present");
    assert!(notification.is_error, "{}", notification.text);
    assert!(
        notification.text.contains("was cancelled"),
        "{}",
        notification.text
    );
    // The turn ran its graceful abort instead of being dropped: what the
    // child already streamed is in its transcript.
    let child = store.load(&child_id).unwrap();
    let partial = child
        .events()
        .iter()
        .find_map(|event| match event {
            SessionEvent::AssistantMessage {
                content,
                stop_reason,
                ..
            } if stop_reason == "aborted" => Some(content.clone()),
            _ => None,
        })
        .expect("aborted assistant message");
    assert!(
        partial.iter().any(
            |block| matches!(block, ContentBlock::Text { text, .. } if text == "partial answer")
        ),
        "{partial:?}"
    );
}

/// Cancel-all was the only cancel there was: stopping one task meant
/// stopping every task and every delivery with it. One task is
/// addressable by the session the panel and the focus view already know
/// it by, and it dies the same way cancel-all's children do — with a
/// `was cancelled` notification of its own.
#[tokio::test]
async fn one_background_task_can_be_cancelled_by_its_session() {
    let (store, session_id) = temp_store();
    let started = Arc::new(tokio::sync::Notify::new());
    // The watchdog must not steal the cancellation this test is about.
    let spawner = patient_spawner(
        Arc::new(NotifyingPartialText {
            started: started.clone(),
        }),
        &store,
    );
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let ctx = background_tool_context(session_id, spawner.clone(), std::env::temp_dir().as_ref());

    let out = registry
        .get("task")
        .unwrap()
        .run(
            serde_json::json!({
                "description": "survey the API",
                "prompt": "work",
                "subagent_type": "explore",
                "background": true,
            }),
            ctx,
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let child_id = out
        .child_session_id()
        .expect("background task names its session")
        .to_string();
    started.notified().await;

    // A session nothing is driving is not a cancellation: saying so is
    // what lets the caller name the refusal instead of claiming a stop
    // that never happened.
    assert!(!spawner.cancel_task("no-such-session"));
    assert!(spawner.cancel_task(&child_id));

    let notification = tokio::time::timeout(Duration::from_secs(5), notifications.recv())
        .await
        .expect("cancellation notification")
        .expect("present");
    assert!(notification.is_error, "{}", notification.text);
    assert!(
        notification
            .text
            .contains("Task \"survey the API\" was cancelled."),
        "{}",
        notification.text
    );
    // Cancelled, and gone: the registry no longer offers it.
    tokio::time::timeout(Duration::from_secs(5), async {
        while spawner.running_background() > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the cancelled task leaves the registry");
    assert!(!spawner.cancel_task(&child_id));
}

/// The listing had two words for a task — `running` while a handle
/// lived, `finished` after — so a task killed mid-flight read as one
/// that answered, with its last thought presented as the answer. A
/// cancelled task says *cancelled*, its last words are labelled as
/// partial, and its own log records the ending instead of stopping.
#[tokio::test]
async fn a_cancelled_task_lists_as_cancelled_and_its_log_says_so() {
    let (store, session_id) = temp_store();
    let started = Arc::new(tokio::sync::Notify::new());
    let spawner = patient_spawner(
        Arc::new(NotifyingPartialText {
            started: started.clone(),
        }),
        &store,
    );
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let ctx = background_tool_context(
        session_id.clone(),
        spawner.clone(),
        std::env::temp_dir().as_ref(),
    );
    let out = registry
        .get("task")
        .unwrap()
        .run(
            serde_json::json!({
                "description": "survey the API",
                "prompt": "work",
                "subagent_type": "explore",
                "background": true,
            }),
            ctx,
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let child_id = out.child_session_id().unwrap().to_string();
    started.notified().await;
    assert!(spawner.cancel_task(&child_id));
    let _ = tokio::time::timeout(Duration::from_secs(5), notifications.recv())
        .await
        .expect("cancellation notification");
    tokio::time::timeout(Duration::from_secs(5), async {
        while spawner.running_background() > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the cancelled task leaves the registry");

    let listing = registry
        .get("tasks")
        .unwrap()
        .run(
            serde_json::json!({}),
            background_tool_context(
                session_id.clone(),
                spawner.clone(),
                std::env::temp_dir().as_ref(),
            ),
        )
        .await;
    assert!(listing.content.contains("cancelled"), "{}", listing.content);
    assert!(!listing.content.contains("finished"), "{}", listing.content);
    assert!(
        listing.content.contains("partial: partial answer"),
        "{}",
        listing.content
    );
    assert!(!listing.content.contains("result:"), "{}", listing.content);

    let child = store.load(&child_id).unwrap();
    let ending = child
        .events()
        .iter()
        .rev()
        .find_map(|event| match event {
            SessionEvent::TurnEnded { ending, detail, .. } => Some((*ending, detail.clone())),
            _ => None,
        })
        .expect("the child's log records its ending");
    assert_eq!(ending.0, ilar::session::TurnEnding::Cancelled);
    assert!(ending.1.contains("was cancelled"), "{}", ending.1);
}

/// A finished task's result reaches its parent once, as a notification
/// that may be held for a while. Meanwhile the listing said `finished`
/// and showed the answer as a mere `last:` snippet — so a parent that
/// checked resumed the task to ask for the result again, and got it
/// twice. The listing says the result has not been delivered yet, and
/// carries it whole so no second run is needed to read it.
#[tokio::test]
async fn a_finished_task_says_whether_its_result_has_arrived() {
    let (store, session_id) = temp_store();
    let outbox = tempfile::tempdir().unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let spawner = Arc::new(
        unwatched_spawner(
            Arc::new(NotifyingDelayedText {
                started: started.clone(),
            }),
            &store,
            AgentWorkspaceMode::Mutable,
            std::env::temp_dir(),
        )
        .with_stall_timeout(Duration::from_secs(60))
        .with_outbox_dir(outbox.path().to_path_buf()),
    );
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let out = registry
        .get("task")
        .unwrap()
        .run(
            serde_json::json!({
                "description": "survey the API",
                "prompt": "work",
                "subagent_type": "explore",
                "background": true,
            }),
            background_tool_context(
                session_id.clone(),
                spawner.clone(),
                std::env::temp_dir().as_ref(),
            ),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let notification = tokio::time::timeout(Duration::from_secs(5), notifications.recv())
        .await
        .expect("completion notification")
        .expect("present");
    assert!(!notification.is_error, "{}", notification.text);

    // Published, not delivered: the parent has not heard it yet.
    let list = || async {
        registry
            .get("tasks")
            .unwrap()
            .run(
                serde_json::json!({}),
                background_tool_context(
                    session_id.clone(),
                    spawner.clone(),
                    std::env::temp_dir().as_ref(),
                ),
            )
            .await
            .content
    };
    let waiting = list().await;
    assert!(
        waiting.contains("finished · result not delivered to you yet"),
        "{waiting}"
    );
    assert!(waiting.contains("result: finished"), "{waiting}");

    // Delivered the way every driver delivers: the notification's text
    // appended to the parent's log as a prompt.
    store
        .acquire_writer(&session_id)
        .unwrap()
        .load()
        .unwrap()
        .append(SessionEvent::UserMessage {
            id: new_id(),
            text: notification.text.clone(),
            images: Vec::new(),
            ts: chrono::Utc::now(),
        })
        .unwrap();
    let delivered = list().await;
    assert!(!delivered.contains("not delivered"), "{delivered}");
    assert!(delivered.contains("result: finished"), "{delivered}");
}

/// A long child that compacted mid-turn loads a window whose task
/// prompt is gone. Its final report sits after the cut, and the
/// completion must carry it — anchoring on user messages alone
/// reported a finished 13KB report as "(finished with no text)".
#[tokio::test]
async fn a_compacted_child_still_reports_its_final_text() {
    let (store, _root) = temp_store();
    let child_id = new_id();
    let mut session = store
        .create(SessionMeta {
            session_id: child_id.clone(),
            parent_id: Some(new_id()),
            agent: "explore".into(),
            model: "zai/glm-4.7".into(),
            workspace: None,
            cwd: None,
        })
        .unwrap();
    session
        .append(SessionEvent::UserMessage {
            id: new_id(),
            text: "research the thing".into(),
            images: Vec::new(),
            ts: chrono::Utc::now(),
        })
        .unwrap();
    // Mid-turn compaction: the cut hides the prompt from the loaded
    // window. `kept_from` indexes the whole list — the compaction
    // event itself is index 2 (meta, user, compaction).
    session
        .append(SessionEvent::Compaction {
            id: new_id(),
            summary: "## Objective\n- research the thing".into(),
            kept_from: 2,
            ts: chrono::Utc::now(),
        })
        .unwrap();
    session
        .append(SessionEvent::AssistantMessage {
            id: new_id(),
            model: "zai/glm-4.7".into(),
            content: vec![ContentBlock::text("the final research report")],
            usage: Usage::default(),
            stop_reason: "end_turn".into(),
            ts: chrono::Utc::now(),
        })
        .unwrap();
    drop(session);

    assert_eq!(
        ilar::subagent::final_assistant_text_for_test(&store, &child_id).as_deref(),
        Some("the final research report"),
        "the report after the compaction cut is the turn's answer"
    );
}

/// A completion addressed to a session that is mid-turn is steered
/// into that turn — the way the user's own messages land — instead of
/// queueing a whole resume behind the claim. The old path would wait
/// for the turn to end; this must return Complete while the child is
/// still visibly running.
#[tokio::test]
async fn a_result_for_a_busy_child_is_steered_not_queued() {
    let (store, session_id) = temp_store();
    let started = Arc::new(tokio::sync::Notify::new());
    let spawner = patient_spawner(
        Arc::new(NotifyingPartialText {
            started: started.clone(),
        }),
        &store,
    );
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let ctx = background_tool_context(session_id, spawner.clone(), std::env::temp_dir().as_ref());

    let out = registry
        .get("task")
        .unwrap()
        .run(
            serde_json::json!({
                "description": "busy child",
                "prompt": "work",
                "subagent_type": "explore",
                "background": true,
            }),
            ctx,
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let child_id = out
        .child_session_id()
        .expect("background task names its session")
        .to_string();
    started.notified().await;

    // The child hangs mid-stream: its turn is live, its claim held.
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        spawner.route_notification(
            Notification {
                parent_session_id: child_id.clone(),
                description: "helper".into(),
                text: "<task-notification>\nthe helper finished\n</task-notification>".into(),
                is_error: false,
            },
            tokio_util::sync::CancellationToken::new(),
        ),
    )
    .await
    .expect("a steered delivery must not wait for the turn to end")
    .unwrap();
    assert!(
        matches!(outcome, RouteOutcome::Complete),
        "steered, not queued"
    );
    assert!(
        spawner.session_is_active(&child_id),
        "the child was still running when the result landed"
    );
}

/// A background task whose only work is a foreground child that keeps
/// talking: the caller's own channel is silent for longer than the
/// stall timeout while the child trickles text.
#[derive(Clone)]
struct BusyForegroundChild;

impl Provider for BusyForegroundChild {
    fn stream(&self, request: Request) -> anyhow::Result<EventStream> {
        let has_result = request.messages.iter().any(|message| {
            message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
        });
        if has_result {
            return Ok(Box::pin(stream::iter(vec![
                ProviderEvent::TextDelta("child reported".into()),
                ProviderEvent::TurnComplete {
                    stop_reason: StopReason::EndTurn,
                    usage: Usage::default(),
                },
            ])));
        }
        let is_child = request.messages.iter().any(|message| {
            message.content.iter().any(
                |block| matches!(block, ContentBlock::Text { text, .. } if text.contains("trickle")),
            )
        });
        if is_child {
            return Ok(Box::pin(stream::unfold(0u32, |n| async move {
                // Ticks well inside the 400ms watchdog, for 1.5s: a
                // scheduling hiccup must not turn this into the stall
                // the test says does not happen.
                tokio::time::sleep(Duration::from_millis(50)).await;
                if n < 30 {
                    Some((ProviderEvent::TextDelta("tick ".into()), n + 1))
                } else if n == 30 {
                    Some((
                        ProviderEvent::TurnComplete {
                            stop_reason: StopReason::EndTurn,
                            usage: Usage::default(),
                        },
                        n + 1,
                    ))
                } else {
                    None
                }
            })));
        }
        Ok(Box::pin(stream::iter(vec![
            ProviderEvent::ToolCallStarted {
                id: "task-fg".into(),
                name: "task".into(),
                item_id: None,
            },
            ProviderEvent::ToolCallCompleted {
                id: "task-fg".into(),
                name: "task".into(),
                input: serde_json::json!({
                    "description": "busy fg",
                    "prompt": "trickle",
                    "subagent_type": "explore",
                    "background": false,
                }),
            },
            ProviderEvent::TurnComplete {
                stop_reason: StopReason::ToolUse,
                usage: Usage::default(),
            },
        ])))
    }
}

#[tokio::test]
async fn stall_watchdog_fires_on_silent_child() {
    let (store, session_id) = temp_store();
    let spawner = spawner(Arc::new(Silent), &store);
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let task = registry.get("task").unwrap();

    let start = std::time::Instant::now();
    let out = task
        .run(
            serde_json::json!({
                "description": "silent bg",
                "prompt": "say nothing",
                "subagent_type": "explore",
                "background": true,
            }),
            ToolContext {
                cwd: std::env::temp_dir(),
                location: ilar::tools::WorkspaceLocation::shared(std::env::temp_dir()),
                session_id,
                call_id: None,
                depth: 0,
                subagent: Some(spawner),
                workspace: ilar::tools::WorkspaceScheduler::new(),
                workspace_lease: None,
                workspace_ancestry: Vec::new(),
                cancel: tokio_util::sync::CancellationToken::new(),
                output_tail: None,
                vision: false,
                media: false,
                seen_files: ilar::tools::SeenFiles::default(),
                spill_dir: None,
                heartbeat: None,
                secrets: None,
                sandbox: Default::default(),
                sandbox_questions: None,
                sandbox_grants: Default::default(),
                withheld: std::sync::Arc::from(Vec::new()),
                steers: None,
                detached_owner: None,
            },
        )
        .await;
    assert!(!out.is_error);

    let notification = tokio::time::timeout(Duration::from_secs(5), notifications.recv())
        .await
        .expect("watchdog notification")
        .expect("present");
    assert!(
        notification.is_error,
        "watchdog notification should be error: {:?}",
        notification.text
    );
    assert!(
        notification.text.to_lowercase().contains("stall"),
        "should mention stall: {}",
        notification.text
    );
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "watchdog took too long"
    );
}

/// The stall watchdog must see through a foreground child: while the
/// task's turn is blocked on it, the task's own channel is silent, and
/// a child working for longer than the timeout is not a hang.
#[tokio::test]
async fn stall_watchdog_counts_a_busy_foreground_child_as_progress() {
    let (store, session_id) = temp_store();
    let spawner = build_and_explore_spawner(Arc::new(BusyForegroundChild), &store);
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let task = registry.get("task").unwrap();
    let ctx = background_tool_context(session_id, spawner, std::env::temp_dir().as_ref());

    let start = std::time::Instant::now();
    let out = task
        .run(
            serde_json::json!({
                "description": "busy bg",
                "prompt": "delegate and wait",
                "subagent_type": "build",
                "background": true,
            }),
            ctx,
        )
        .await;
    assert!(!out.is_error, "{out:?}");

    let notification = tokio::time::timeout(Duration::from_secs(10), notifications.recv())
        .await
        .expect("completion notification")
        .expect("present");
    assert!(
        !notification.is_error,
        "a busy child was taken for a stall: {}",
        notification.text
    );
    assert!(
        notification.text.contains("child reported"),
        "the task should finish its own turn: {}",
        notification.text
    );
    assert!(
        start.elapsed() >= Duration::from_millis(1500),
        "the child cannot have finished this fast"
    );
}

/// A resume turn is not steerable — it carries no channel — so a
/// second result for the same session falls through to the claim wait.
/// That wait had no cap: the delivery held a ✉ row and refused every
/// session switch with "a task result is being delivered; wait a
/// moment" for as long as the resume ran, which can be minutes. It now
/// gives up after a bounded budget and hands the result back, the way
/// a held writer lock does; the backlog re-offers it once the user
/// moves.
#[tokio::test]
async fn a_result_waiting_on_a_resume_requeues_instead_of_waiting_it_out() {
    let (store, root_id) = temp_store();
    let child_id = new_id();
    drop(
        store
            .create(SessionMeta {
                session_id: child_id.clone(),
                parent_id: Some(root_id.clone()),
                agent: "explore".into(),
                model: "zai/glm-4.7".into(),
                workspace: None,
                cwd: None,
            })
            .unwrap(),
    );
    let started = Arc::new(tokio::sync::Notify::new());
    // Hangs after its first delta: the resume turn holds the claim for
    // the rest of the test. The claim budget is shrunk to milliseconds
    // — the real one is a minute, deliberately, so that an ordinary
    // child turn is waited out rather than handed back.
    let spawner = Arc::new(
        unwatched_spawner(
            Arc::new(NotifyingPartialText {
                started: started.clone(),
            }),
            &store,
            AgentWorkspaceMode::Mutable,
            std::env::temp_dir(),
        )
        .with_stall_timeout(Duration::from_secs(60))
        .with_claim_wait(Duration::from_millis(20)),
    );

    let resuming = {
        let spawner = spawner.clone();
        let child_id = child_id.clone();
        tokio::spawn(async move {
            spawner
                .route_notification(
                    ilar::subagent::Notification {
                        parent_session_id: child_id,
                        description: "the first result".into(),
                        text: "<task-notification>\nfirst\n</task-notification>".into(),
                        is_error: false,
                    },
                    tokio_util::sync::CancellationToken::new(),
                )
                .await
        })
    };
    started.notified().await;

    let second = ilar::subagent::Notification {
        parent_session_id: child_id.clone(),
        description: "the second result".into(),
        text: "<task-notification>\nsecond\n</task-notification>".into(),
        is_error: false,
    };
    let outcome = tokio::time::timeout(
        Duration::from_secs(20),
        spawner.route_notification(second.clone(), tokio_util::sync::CancellationToken::new()),
    )
    .await
    .expect("the claim wait must be bounded — it used to wait out the whole resume")
    .unwrap();
    let ilar::subagent::RouteOutcome::Requeue(requeued) = outcome else {
        panic!("expected the result to be handed back for a later attempt");
    };
    assert_eq!(requeued.text, second.text, "the result itself comes back");

    resuming.abort();
    spawner.shutdown().await;
}

#[tokio::test]
async fn nested_notification_runs_declared_parent_and_propagates_once() {
    let (store, root_id) = temp_store();
    let child_id = new_id();
    drop(
        store
            .create(SessionMeta {
                session_id: child_id.clone(),
                parent_id: Some(root_id.clone()),
                agent: "explore".into(),
                model: "zai/glm-4.7".into(),
                workspace: None,
                cwd: None,
            })
            .unwrap(),
    );
    let provider = MockProvider::new(vec![vec![
        ProviderEvent::TextDelta("child parent acknowledged".into()),
        ProviderEvent::TurnComplete {
            stop_reason: StopReason::EndTurn,
            usage: Usage::default(),
        },
    ]]);
    let root = spawner(Arc::new(provider.clone()), &store);

    let outcome = root
        .route_notification(
            ilar::subagent::Notification {
                parent_session_id: child_id.clone(),
                description: "nested".into(),
                text: "nested result".into(),
                is_error: false,
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
    let ilar::subagent::RouteOutcome::Propagate(propagated) = outcome else {
        panic!("expected propagated notification");
    };

    assert_eq!(propagated.parent_session_id, root_id);
    assert!(propagated.text.contains("child parent acknowledged"));
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(provider.requests()[0].model, "zai/glm-4.7");
    let child = store.load(&child_id).unwrap();
    assert!(format!("{:?}", child.transcript()).contains("nested result"));
}

/// A routed turn has no live channel, so a message its parent sends
/// while it runs is held for the next resume — and the hop's report to
/// that parent is where the parent learns it was not lost.
#[tokio::test]
async fn a_hop_says_a_message_sent_during_its_turn_still_waits() {
    let (store, root_id) = temp_store();
    let child_id = new_id();
    drop(
        store
            .create(SessionMeta {
                session_id: child_id.clone(),
                parent_id: Some(root_id.clone()),
                agent: "explore".into(),
                model: "zai/glm-4.7".into(),
                workspace: None,
                cwd: None,
            })
            .unwrap(),
    );
    let provider = PacedProvider::default();
    let spawner = patient_spawner(Arc::new(provider.clone()), &store);
    let router = spawner.clone();
    let routed_to = child_id.clone();
    let routed = tokio::spawn(async move {
        router
            .route_notification(
                ilar::subagent::Notification {
                    parent_session_id: routed_to,
                    description: "nested".into(),
                    text: "nested result".into(),
                    is_error: false,
                },
                tokio_util::sync::CancellationToken::new(),
            )
            .await
    });
    provider.started.notified().await;

    let held = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap()
        .get("task_message")
        .unwrap()
        .run(
            serde_json::json!({"task_id": child_id, "message": "also the tests"}),
            task_context(&root_id, spawner.clone()),
        )
        .await;
    assert!(!held.is_error, "{}", held.content);
    assert!(held.content.contains("held"), "{}", held.content);

    provider.release.notify_one();
    let outcome = routed.await.unwrap().unwrap();
    let ilar::subagent::RouteOutcome::Propagate(propagated) = outcome else {
        panic!("a hop with a parent propagates");
    };
    assert_eq!(propagated.parent_session_id, root_id);
    // Named, because the hop's headline is about the nested task, not
    // the session the message went to.
    assert!(
        propagated
            .text
            .contains(&format!("A message to task {child_id} is still queued")),
        "{}",
        propagated.text
    );
    assert!(
        propagated.text.ends_with("</task-notification>"),
        "{}",
        propagated.text
    );
    spawner.shutdown().await;
}

/// A routed notification runs a whole turn on a child session, and it
/// belongs to no call in the parent. Replay slices a child's log by
/// `SubagentInvocation`, so a turn that writes none is read as a
/// continuation of whichever invocation happened to be last: its tools
/// and edits are drawn under a task row that never ran them. The turn
/// opens a boundary of its own instead.
#[tokio::test]
async fn a_routed_notification_opens_its_own_invocation_slice() {
    let (store, root_id) = temp_store();
    let child_id = new_id();
    drop(
        store
            .create(SessionMeta {
                session_id: child_id.clone(),
                parent_id: Some(root_id.clone()),
                agent: "explore".into(),
                model: "zai/glm-4.7".into(),
                workspace: None,
                cwd: None,
            })
            .unwrap(),
    );
    // What the parent's `task` call already ran on this session.
    let mut child = store.acquire_writer(&child_id).unwrap().load().unwrap();
    child
        .append(SessionEvent::SubagentInvocation {
            id: new_id(),
            parent_tool_call_id: "task-1".into(),
            ts: chrono::Utc::now(),
        })
        .unwrap();
    child
        .append(SessionEvent::UserMessage {
            id: new_id(),
            text: "the task the parent asked for".into(),
            images: Vec::new(),
            ts: chrono::Utc::now(),
        })
        .unwrap();
    drop(child);

    let provider = MockProvider::new(vec![vec![
        ProviderEvent::TextDelta("noted".into()),
        ProviderEvent::TurnComplete {
            stop_reason: StopReason::EndTurn,
            usage: Usage::default(),
        },
    ]]);
    spawner(Arc::new(provider), &store)
        .route_notification(
            ilar::subagent::Notification {
                parent_session_id: child_id.clone(),
                description: "nested".into(),
                text: "nested result".into(),
                is_error: false,
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();

    let child = store.load(&child_id).unwrap();
    let events = child.events();
    let invocations = events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::SubagentInvocation {
                parent_tool_call_id,
                ..
            } => Some(parent_tool_call_id.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        invocations.len(),
        2,
        "the routed turn wrote no boundary of its own: {events:?}"
    );
    assert_eq!(invocations[0], "task-1");
    assert_ne!(
        invocations[1], "task-1",
        "the routed turn claimed the parent's call"
    );

    // The slicing every replay surface does: from an invocation naming
    // a call, up to the next invocation. The parent's task row keeps
    // what its call ran, and nothing else.
    let slice_of = |call_id: &str| {
        let start = events
            .iter()
            .position(|event| {
                matches!(event, SessionEvent::SubagentInvocation { parent_tool_call_id, .. }
                    if parent_tool_call_id == call_id)
            })
            .expect("an invocation naming the call");
        let end = events[start + 1..]
            .iter()
            .position(|event| matches!(event, SessionEvent::SubagentInvocation { .. }))
            .map_or(events.len(), |offset| start + 1 + offset);
        format!("{:?}", &events[start + 1..end])
    };
    assert!(slice_of("task-1").contains("the task the parent asked for"));
    assert!(
        !slice_of("task-1").contains("nested result"),
        "the notification turn landed in the parent call's slice"
    );
    assert!(slice_of(&invocations[1]).contains("nested result"));
}

/// The other half of that rule: a session with no parent is never
/// sliced by invocation, so marking its turn buys nothing — and a
/// `call_id` is what tells a root turn it is not one, which would cost
/// it the checkpoint it takes instead.
#[tokio::test]
async fn a_routed_notification_marks_nothing_on_a_parentless_session() {
    let (store, _) = temp_store();
    let root_id = new_id();
    drop(
        store
            .create(SessionMeta {
                session_id: root_id.clone(),
                parent_id: None,
                agent: "explore".into(),
                model: "zai/glm-4.7".into(),
                workspace: None,
                cwd: None,
            })
            .unwrap(),
    );
    let provider = MockProvider::new(vec![vec![
        ProviderEvent::TextDelta("noted".into()),
        ProviderEvent::TurnComplete {
            stop_reason: StopReason::EndTurn,
            usage: Usage::default(),
        },
    ]]);
    spawner(Arc::new(provider), &store)
        .route_notification(
            ilar::subagent::Notification {
                parent_session_id: root_id.clone(),
                description: "job".into(),
                text: "job result".into(),
                is_error: false,
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();

    let session = store.load(&root_id).unwrap();
    assert!(
        !session
            .events()
            .iter()
            .any(|event| matches!(event, SessionEvent::SubagentInvocation { .. })),
        "a root session was marked as somebody's subagent"
    );
    assert!(format!("{:?}", session.transcript()).contains("job result"));
}

#[tokio::test]
async fn routed_notification_steers_into_an_active_parent_without_requeueing() {
    let (store, root_id) = temp_store();
    let dir = tempfile::tempdir().unwrap();
    let location = ilar::tools::WorkspaceLocation::shared(dir.path().to_path_buf());
    let child_id = new_id();
    drop(
        store
            .create(SessionMeta {
                session_id: child_id.clone(),
                parent_id: Some(root_id.clone()),
                agent: "explore".into(),
                model: "zai/glm-4.7".into(),
                workspace: Some(location),
                cwd: None,
            })
            .unwrap(),
    );
    let started = Arc::new(tokio::sync::Notify::new());
    let spawner = spawner_for_workspace(
        Arc::new(NotifyingDelayedText {
            started: started.clone(),
        }),
        &store,
        AgentWorkspaceMode::Mutable,
        dir.path().to_path_buf(),
    );
    let task = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap()
        .get("task")
        .unwrap();
    let context = background_tool_context(root_id.clone(), spawner.clone(), dir.path());
    let resumed_id = child_id.clone();
    let active = tokio::spawn(async move {
        task.run(
            serde_json::json!({
                "description": "active parent",
                "prompt": "continue",
                "subagent_type": "explore",
                "task_id": resumed_id,
            }),
            context,
        )
        .await
    });
    started.notified().await;

    let outcome = spawner
        .route_notification(
            ilar::subagent::Notification {
                parent_session_id: child_id,
                description: "nested result".into(),
                text: "nested finished".into(),
                is_error: false,
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
    // Steer-first: the active parent's own turn takes the result —
    // no waiting, no requeue, and whoever drove that turn reports its
    // outcome upward. An unconsumed steer stays pending for the next
    // resume, and the outbox carries it across processes.
    assert!(
        matches!(outcome, ilar::subagent::RouteOutcome::Complete),
        "an active parent takes the result as a steer"
    );
    assert!(!active.await.unwrap().is_error);
}

#[tokio::test]
async fn routed_abort_after_append_is_terminal_instead_of_requeued() {
    let (store, session_id) = temp_store();
    let started = Arc::new(tokio::sync::Notify::new());
    let spawner = Arc::new(SubagentSpawner::new(
        Arc::new(FixedProviderResolver::new(Arc::new(NotifyingPending {
            started: started.clone(),
        }))),
        store.clone(),
        vec![AgentDefinition {
            name: "build".into(),
            description: "builds".into(),
            model: None,
            prompt: String::new(),
            workspace_mode: AgentWorkspaceMode::Mutable,
            tools: None,
        }],
        std::env::temp_dir(),
        0,
        10,
        3,
        ProjectInstructions::Include,
    ));
    let cancel = tokio_util::sync::CancellationToken::new();
    let routed_spawner = spawner.clone();
    let routed_cancel = cancel.clone();
    let routed_session_id = session_id.clone();
    let routed = tokio::spawn(async move {
        routed_spawner
            .route_notification(
                ilar::subagent::Notification {
                    parent_session_id: routed_session_id,
                    description: "completed child".into(),
                    text: "synthetic notification".into(),
                    is_error: false,
                },
                routed_cancel,
            )
            .await
    });
    started.notified().await;
    cancel.cancel();

    let error = match routed.await.unwrap() {
        Err(error) => error,
        Ok(_) => panic!("an appended aborted route must not be replayed"),
    };
    // Terminal either way; the word is "cancelled" because someone
    // stopped the turn — nothing about the child failed.
    assert!(error.to_string().contains("cancelled"), "{error:#}");
    let notification_messages = store
        .load(&session_id)
        .unwrap()
        .events()
        .iter()
        .filter(|event| {
            matches!(event, SessionEvent::UserMessage { text, .. } if text == "synthetic notification")
        })
        .count();
    assert_eq!(notification_messages, 1);
}

#[tokio::test]
async fn routed_notification_requeues_when_the_parent_stays_locked() {
    let (store, session_id) = temp_store();
    let spawner = Arc::new(SubagentSpawner::new(
        Arc::new(FixedProviderResolver::new(Arc::new(MockProvider::new(
            vec![],
        )))),
        store.clone(),
        vec![AgentDefinition {
            name: "build".into(),
            description: "builds".into(),
            model: None,
            prompt: String::new(),
            workspace_mode: AgentWorkspaceMode::Mutable,
            tools: None,
        }],
        std::env::temp_dir(),
        0,
        10,
        3,
        ProjectInstructions::Include,
    ));
    // Another turn owns the writer lease for the whole call: the route
    // must give up and hand the notification back instead of spinning.
    let _writer = store.acquire_writer(&session_id).unwrap();

    let outcome = tokio::time::timeout(
        Duration::from_secs(30),
        spawner.route_notification(
            ilar::subagent::Notification {
                parent_session_id: session_id.clone(),
                description: "locked parent".into(),
                text: "nested finished".into(),
                is_error: false,
            },
            tokio_util::sync::CancellationToken::new(),
        ),
    )
    .await
    .expect("locked route must not spin forever")
    .unwrap();

    assert!(
        matches!(outcome, ilar::subagent::RouteOutcome::Requeue(_)),
        "a locked parent must requeue its notification"
    );
    // Requeueing is only safe because the lock stopped the turn before
    // it appended anything: a replay must not duplicate the message.
    let appended = store
        .load(&session_id)
        .unwrap()
        .events()
        .iter()
        .filter(|event| matches!(event, SessionEvent::UserMessage { .. }))
        .count();
    assert_eq!(appended, 0, "a requeued notification was already appended");
}

#[tokio::test]
async fn isolated_notification_uses_persisted_cwd_and_independent_lock() {
    let (_repo, root, worktree) = repository_with_worktree();
    let (store, root_id) = temp_store();
    let location = ilar::tools::WorkspaceLocation::validated_git_worktree(
        &ilar::tools::WorkspaceLocation::shared(root.clone()),
        worktree.clone(),
    )
    .await
    .unwrap();
    let child_id = new_id();
    drop(
        store
            .create(SessionMeta {
                session_id: child_id.clone(),
                parent_id: Some(root_id.clone()),
                agent: "explore".into(),
                model: "zai/glm-4.7".into(),
                workspace: Some(location),
                cwd: None,
            })
            .unwrap(),
    );
    let provider = MockProvider::new(vec![
        vec![
            ProviderEvent::ToolCallStarted {
                id: "write-cwd".into(),
                name: "bash".into(),
                item_id: None,
            },
            ProviderEvent::ToolCallCompleted {
                id: "write-cwd".into(),
                name: "bash".into(),
                input: serde_json::json!({"command": "pwd > routed-cwd.txt"}),
            },
            ProviderEvent::TurnComplete {
                stop_reason: StopReason::ToolUse,
                usage: Usage::default(),
            },
        ],
        vec![ProviderEvent::TurnComplete {
            stop_reason: StopReason::EndTurn,
            usage: Usage::default(),
        }],
    ]);
    let router = spawner_for_workspace(
        Arc::new(provider),
        &store,
        AgentWorkspaceMode::Mutable,
        root.clone(),
    );
    let _root_busy = router
        .workspace()
        .acquire(ilar::tools::WorkspaceAccess::Mutating)
        .await;

    tokio::time::timeout(
        Duration::from_secs(2),
        router.route_notification(
            ilar::subagent::Notification {
                parent_session_id: child_id,
                description: "isolated route".into(),
                text: "deliver".into(),
                is_error: false,
            },
            tokio_util::sync::CancellationToken::new(),
        ),
    )
    .await
    .expect("isolated route should not wait for the root checkout")
    .unwrap();

    assert!(worktree.join("routed-cwd.txt").exists());
    assert!(!root.join("routed-cwd.txt").exists());
}

#[tokio::test]
async fn nested_notification_resolves_each_workspace_against_its_parent() {
    let (_repo, root, worktree) = repository_with_worktree();
    let (store, root_id) = temp_store();
    let root_location = ilar::tools::WorkspaceLocation::shared(root.clone());
    let isolated = ilar::tools::WorkspaceLocation::validated_git_worktree(&root_location, worktree)
        .await
        .unwrap();
    let back_to_root =
        ilar::tools::WorkspaceLocation::validated_git_worktree(&isolated, root.clone())
            .await
            .unwrap();
    let isolated_parent_id = new_id();
    drop(
        store
            .create(SessionMeta {
                session_id: isolated_parent_id.clone(),
                parent_id: Some(root_id),
                agent: "explore".into(),
                model: "zai/glm-4.7".into(),
                workspace: Some(isolated),
                cwd: None,
            })
            .unwrap(),
    );
    let nested_root_id = new_id();
    drop(
        store
            .create(SessionMeta {
                session_id: nested_root_id.clone(),
                parent_id: Some(isolated_parent_id.clone()),
                agent: "explore".into(),
                model: "zai/glm-4.7".into(),
                workspace: Some(back_to_root),
                cwd: None,
            })
            .unwrap(),
    );
    let provider = MockProvider::new(vec![vec![ProviderEvent::TurnComplete {
        stop_reason: StopReason::EndTurn,
        usage: Usage::default(),
    }]]);
    let router = spawner_for_workspace(
        Arc::new(provider.clone()),
        &store,
        AgentWorkspaceMode::Mutable,
        root,
    );

    let outcome = router
        .route_notification(
            ilar::subagent::Notification {
                parent_session_id: nested_root_id,
                description: "nested root route".into(),
                text: "deliver".into(),
                is_error: false,
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();

    assert!(matches!(
        outcome,
        ilar::subagent::RouteOutcome::Propagate(notification)
            if notification.parent_session_id == isolated_parent_id
    ));
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test]
async fn notification_with_cyclic_ancestry_is_preserved_without_propagating() {
    let (store, _root_id) = temp_store();
    let first_id = new_id();
    let second_id = new_id();
    drop(
        store
            .create(SessionMeta {
                session_id: first_id.clone(),
                parent_id: Some(second_id.clone()),
                agent: "explore".into(),
                model: "zai/glm-4.7".into(),
                workspace: None,
                cwd: None,
            })
            .unwrap(),
    );
    drop(
        store
            .create(SessionMeta {
                session_id: second_id,
                parent_id: Some(first_id.clone()),
                agent: "explore".into(),
                model: "zai/glm-4.7".into(),
                workspace: None,
                cwd: None,
            })
            .unwrap(),
    );
    let provider = MockProvider::new(vec![vec![ProviderEvent::TurnComplete {
        stop_reason: StopReason::EndTurn,
        usage: Usage::default(),
    }]]);
    let router = spawner(Arc::new(provider.clone()), &store);

    let outcome = router
        .route_notification(
            ilar::subagent::Notification {
                parent_session_id: first_id,
                description: "cyclic route".into(),
                text: "deliver".into(),
                is_error: false,
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();

    assert!(matches!(
        outcome,
        ilar::subagent::RouteOutcome::Requeue(notification)
            if notification.description == "cyclic route"
    ));
    assert!(provider.requests().is_empty());
}

#[tokio::test]
async fn notification_with_missing_parent_session_is_preserved() {
    let (store, _root_id) = temp_store();
    let provider = MockProvider::new(vec![vec![ProviderEvent::TurnComplete {
        stop_reason: StopReason::EndTurn,
        usage: Usage::default(),
    }]]);
    let router = spawner(Arc::new(provider.clone()), &store);
    let missing_id = new_id();

    let outcome = router
        .route_notification(
            ilar::subagent::Notification {
                parent_session_id: missing_id.clone(),
                description: "missing route".into(),
                text: "deliver".into(),
                is_error: false,
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();

    assert!(matches!(
        outcome,
        ilar::subagent::RouteOutcome::Requeue(notification)
            if notification.parent_session_id == missing_id
    ));
    assert!(provider.requests().is_empty());
}

#[tokio::test]
async fn isolated_notification_revalidates_after_waiting_for_lease() {
    let (_repo, root, worktree) = repository_with_worktree();
    let (store, root_id) = temp_store();
    let location = ilar::tools::WorkspaceLocation::validated_git_worktree(
        &ilar::tools::WorkspaceLocation::shared(root.clone()),
        worktree.clone(),
    )
    .await
    .unwrap();
    let child_id = new_id();
    drop(
        store
            .create(SessionMeta {
                session_id: child_id.clone(),
                parent_id: Some(root_id.clone()),
                agent: "explore".into(),
                model: "zai/glm-4.7".into(),
                workspace: Some(location.clone()),
                cwd: None,
            })
            .unwrap(),
    );
    let provider = MockProvider::new(vec![vec![ProviderEvent::TurnComplete {
        stop_reason: StopReason::EndTurn,
        usage: Usage::default(),
    }]]);
    let router = spawner_for_workspace(
        Arc::new(provider.clone()),
        &store,
        AgentWorkspaceMode::Mutable,
        root.clone(),
    );
    let isolated = router.workspace().scoped(&location);
    let busy = isolated
        .acquire(ilar::tools::WorkspaceAccess::Mutating)
        .await;
    let route = {
        let router = router.clone();
        tokio::spawn(async move {
            router
                .route_notification(
                    ilar::subagent::Notification {
                        parent_session_id: child_id,
                        description: "stale isolated route".into(),
                        text: "the child's finished word".into(),
                        is_error: false,
                    },
                    tokio_util::sync::CancellationToken::new(),
                )
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!route.is_finished());

    remove_worktree(&root, &worktree);
    drop(busy);
    let outcome = route.await.unwrap().unwrap();
    // A replacement, not a climb: nothing took the original, so the
    // driver owes it a retire — and its text rides inside the failure
    // note rather than being lost with the plumbing error.
    let ilar::subagent::RouteOutcome::Replace(failure) = outcome else {
        panic!("stale worktree route did not replace what it was given");
    };

    assert!(failure.is_error);
    assert_eq!(failure.parent_session_id, root_id);
    assert!(
        failure.text.contains("workspace could not be restored"),
        "{}",
        failure.text
    );
    assert!(
        failure.text.contains("the child's finished word"),
        "the work was dropped with the plumbing error: {}",
        failure.text
    );
    assert!(provider.requests().is_empty());
}

#[tokio::test]
async fn routed_read_only_agent_keeps_mutating_tools_unavailable() {
    let (store, root_id) = temp_store();
    let child_id = new_id();
    drop(
        store
            .create(SessionMeta {
                session_id: child_id.clone(),
                parent_id: Some(root_id),
                agent: "explore".into(),
                model: "zai/glm-4.7".into(),
                workspace: None,
                cwd: None,
            })
            .unwrap(),
    );
    let workspace = tempfile::tempdir().unwrap();
    let marker = workspace.path().join("must-not-exist");
    let provider = MockProvider::new(vec![
        vec![
            ProviderEvent::ToolCallStarted {
                id: "write-1".into(),
                name: "write".into(),
                item_id: None,
            },
            ProviderEvent::ToolCallCompleted {
                id: "write-1".into(),
                name: "write".into(),
                input: serde_json::json!({"path": marker, "content": "unsafe"}),
            },
            ProviderEvent::TurnComplete {
                stop_reason: StopReason::ToolUse,
                usage: Usage::default(),
            },
        ],
        vec![
            ProviderEvent::TextDelta("handled".into()),
            ProviderEvent::TurnComplete {
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
            },
        ],
    ]);
    let router = spawner_for_workspace(
        Arc::new(provider),
        &store,
        AgentWorkspaceMode::ReadOnly,
        workspace.path().to_path_buf(),
    );

    router
        .route_notification(
            ilar::subagent::Notification {
                parent_session_id: child_id,
                description: "read-only route".into(),
                text: "deliver".into(),
                is_error: false,
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();

    assert!(!marker.exists());
}

#[tokio::test]
async fn routed_mutable_agent_waits_for_workspace_and_requeues_if_cancelled() {
    let (store, root_id) = temp_store();
    let child_id = new_id();
    drop(
        store
            .create(SessionMeta {
                session_id: child_id.clone(),
                parent_id: Some(root_id),
                agent: "explore".into(),
                model: "zai/glm-4.7".into(),
                workspace: None,
                cwd: None,
            })
            .unwrap(),
    );
    let provider = MockProvider::new(vec![vec![ProviderEvent::TurnComplete {
        stop_reason: StopReason::EndTurn,
        usage: Usage::default(),
    }]]);
    let router = spawner(Arc::new(provider.clone()), &store);
    let _busy = router
        .workspace()
        .acquire(ilar::tools::WorkspaceAccess::Mutating)
        .await;
    let cancel = tokio_util::sync::CancellationToken::new();
    let handle = {
        let router = router.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            router
                .route_notification(
                    ilar::subagent::Notification {
                        parent_session_id: child_id,
                        description: "blocked route".into(),
                        text: "deliver".into(),
                        is_error: false,
                    },
                    cancel,
                )
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(provider.requests().is_empty());
    cancel.cancel();

    assert!(matches!(
        handle.await.unwrap().unwrap(),
        ilar::subagent::RouteOutcome::Requeue(notification)
            if notification.description == "blocked route"
    ));
}

#[tokio::test]
async fn notification_waits_for_busy_parent_without_being_lost() {
    let (store, root_id) = temp_store();
    let child_id = new_id();
    drop(
        store
            .create(SessionMeta {
                session_id: child_id.clone(),
                parent_id: Some(root_id.clone()),
                agent: "explore".into(),
                model: "zai/glm-4.7".into(),
                workspace: None,
                cwd: None,
            })
            .unwrap(),
    );
    let provider = MockProvider::new(vec![vec![ProviderEvent::TurnComplete {
        stop_reason: StopReason::EndTurn,
        usage: Usage::default(),
    }]]);
    let router = spawner(Arc::new(provider.clone()), &store);
    let mut active_parent = store.acquire_writer(&child_id).unwrap().load().unwrap();
    let handle = {
        let router = router.clone();
        let child_id = child_id.clone();
        tokio::spawn(async move {
            router
                .route_notification(
                    ilar::subagent::Notification {
                        parent_session_id: child_id,
                        description: "queued".into(),
                        text: "wait for parent".into(),
                        is_error: false,
                    },
                    tokio_util::sync::CancellationToken::new(),
                )
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!handle.is_finished());
    active_parent
        .append(ilar::session::SessionEvent::UserMessage {
            id: new_id(),
            text: "active parent work".into(),
            images: Vec::new(),
            ts: chrono::Utc::now(),
        })
        .unwrap();
    active_parent
        .append(ilar::session::SessionEvent::AssistantMessage {
            id: new_id(),
            model: "zai/glm-4.7".into(),
            content: vec![ContentBlock::text("previous active answer")],
            usage: Usage::default(),
            stop_reason: "end_turn".into(),
            ts: chrono::Utc::now(),
        })
        .unwrap();
    drop(active_parent);

    let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("router resumed")
        .unwrap()
        .unwrap();
    let ilar::subagent::RouteOutcome::Propagate(notification) = outcome else {
        panic!("expected propagation");
    };
    assert_eq!(notification.parent_session_id, root_id);
    assert!(notification.text.contains("finished with no text"));
    assert!(!notification.text.contains("previous active answer"));
    assert_eq!(provider.requests().len(), 1);
    assert!(
        format!("{:?}", store.load(&child_id).unwrap().transcript()).contains("wait for parent")
    );
}

#[tokio::test]
async fn cancelled_undelivered_notification_is_returned_for_requeue() {
    let (store, root_id) = temp_store();
    let child_id = new_id();
    drop(
        store
            .create(SessionMeta {
                session_id: child_id.clone(),
                parent_id: Some(root_id),
                agent: "explore".into(),
                model: "zai/glm-4.7".into(),
                workspace: None,
                cwd: None,
            })
            .unwrap(),
    );
    let router = spawner(Arc::new(Silent), &store);
    let _writer = store.acquire_writer(&child_id).unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let task = {
        let router = router.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            router
                .route_notification(
                    ilar::subagent::Notification {
                        parent_session_id: child_id,
                        description: "keep me".into(),
                        text: "queued".into(),
                        is_error: false,
                    },
                    cancel,
                )
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    cancel.cancel();

    let outcome = task.await.unwrap().unwrap();
    assert!(matches!(
        outcome,
        ilar::subagent::RouteOutcome::Requeue(notification)
            if notification.description == "keep me"
    ));
}

#[tokio::test]
async fn nested_parent_failure_propagates_one_error() {
    let (store, root_id) = temp_store();
    let child_id = new_id();
    drop(
        store
            .create(SessionMeta {
                session_id: child_id.clone(),
                parent_id: Some(root_id.clone()),
                agent: "explore".into(),
                model: "zai/glm-4.7".into(),
                workspace: None,
                cwd: None,
            })
            .unwrap(),
    );
    let router = spawner(Arc::new(MockProvider::error("provider failed")), &store);

    let outcome = router
        .route_notification(
            ilar::subagent::Notification {
                parent_session_id: child_id,
                description: "nested failure".into(),
                text: "deliver me".into(),
                is_error: false,
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
    let ilar::subagent::RouteOutcome::Propagate(notification) = outcome else {
        panic!("expected propagated error");
    };
    assert_eq!(notification.parent_session_id, root_id);
    assert!(notification.is_error);
    assert!(notification.text.contains("provider failed"));
}

#[tokio::test]
async fn nested_no_text_completion_does_not_reuse_stale_answer() {
    let (store, root_id) = temp_store();
    let child_id = new_id();
    let mut child = store
        .create(SessionMeta {
            session_id: child_id.clone(),
            parent_id: Some(root_id),
            agent: "explore".into(),
            model: "zai/glm-4.7".into(),
            workspace: None,
            cwd: None,
        })
        .unwrap();
    child
        .append(ilar::session::SessionEvent::AssistantMessage {
            id: new_id(),
            model: "zai/glm-4.7".into(),
            content: vec![ContentBlock::text("stale answer")],
            usage: Usage::default(),
            stop_reason: "end_turn".into(),
            ts: chrono::Utc::now(),
        })
        .unwrap();
    drop(child);
    let router = spawner(
        Arc::new(MockProvider::new(vec![vec![ProviderEvent::TurnComplete {
            stop_reason: StopReason::EndTurn,
            usage: Usage::default(),
        }]])),
        &store,
    );

    let outcome = router
        .route_notification(
            ilar::subagent::Notification {
                parent_session_id: child_id,
                description: "no text".into(),
                text: "new notification".into(),
                is_error: false,
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
    let ilar::subagent::RouteOutcome::Propagate(notification) = outcome else {
        panic!("expected propagation");
    };
    assert!(notification.text.contains("finished with no text"));
    assert!(!notification.text.contains("stale answer"));
}

#[tokio::test]
async fn notification_reinvokes_parent_loop_as_synthetic_user_turn() {
    let (store, session_id) = temp_store();
    let spawner = spawner(
        Arc::new(DelayedText {
            text: "answer from bg",
            delay_ms: 50,
        }),
        &store,
    );
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();

    // Kick off the background task directly (unit-level).
    let task = registry.get("task").unwrap();
    task.run(
        serde_json::json!({
            "description": "bg",
            "prompt": "work",
            "subagent_type": "explore",
            "background": true,
        }),
        ToolContext {
            session_id: session_id.clone(),
            ..ToolContext::root(std::env::temp_dir())
        }
        .with_subagents(spawner),
    )
    .await;

    // The consumer (TUI) side: notification becomes the next user turn.
    let notification = notifications.recv().await.expect("notification");
    let parent = MockProvider::new(vec![vec![
        ProviderEvent::TextDelta("acknowledged".into()),
        ProviderEvent::TurnComplete {
            stop_reason: StopReason::EndTurn,
            usage: Default::default(),
        },
    ]]);
    let (tx, _) = loop_event_channel(LOOP_EVENT_CAPACITY);
    run_turn(
        &parent,
        &registry,
        &store,
        &session_id,
        &notification.text,
        &[],
        None,
        LoopConfig::default(),
        tx,
        tokio_util::sync::CancellationToken::new(),
        ToolContext::root(std::env::temp_dir()),
        None,
    )
    .await
    .unwrap();

    let session = store.load(&session_id).unwrap();
    let transcript = session.transcript();
    let last_user = transcript
        .iter()
        .rev()
        .find(|m| {
            m.role == ilar::session::Role::User
                && matches!(m.content.first(), Some(ContentBlock::Text { .. }))
        })
        .unwrap();
    assert!(format!("{:?}", last_user.content).contains("answer from bg"));
}

/// Cancelling a background task has to reach the tool its child is
/// running, not just the child's turn: the context the child hands its
/// tools carries the task-scoped token, so `abort_all` stops a command
/// already in flight instead of letting it finish detached.
#[tokio::test]
async fn cancelling_a_background_task_cancels_the_tool_its_child_runs() {
    let (store, session_id) = temp_store();
    let dir = tempfile::tempdir().unwrap();
    let started = dir.path().join("started");
    let survived = dir.path().join("survived");
    let spawner = patient_spawner(
        Arc::new(BashThenPending {
            command: format!(
                "touch {}; sleep 1; touch {}",
                started.display(),
                survived.display()
            ),
        }),
        &store,
    );
    let _notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();

    registry
        .get("task")
        .unwrap()
        .run(
            serde_json::json!({
                "description": "bg with a slow tool",
                "prompt": "work",
                "subagent_type": "explore",
                "background": true,
            }),
            background_tool_context(session_id, spawner.clone(), dir.path()),
        )
        .await;

    // Cancel only once the child's tool is genuinely running.
    tokio::time::timeout(Duration::from_secs(5), async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("child never started its tool");
    spawner.abort_all();

    tokio::time::sleep(Duration::from_millis(1400)).await;
    assert!(
        !survived.exists(),
        "the child's tool outlived the cancelled task"
    );
}

#[tokio::test]
async fn abort_all_kills_running_children() {
    let (store, _session_id) = temp_store();
    let spawner = spawner(
        Arc::new(DelayedText {
            text: "never",
            delay_ms: 10_000,
        }),
        &store,
    );
    let _notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let task = registry.get("task").unwrap();

    task.run(
        serde_json::json!({
            "description": "long bg",
            "prompt": "work",
            "subagent_type": "explore",
            "background": true,
        }),
        ToolContext::root(std::env::temp_dir()).with_subagents(spawner.clone()),
    )
    .await;

    let start = std::time::Instant::now();
    spawner.abort_all();
    // The detached task must terminate quickly (no 10s child turn).
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if spawner.running_background() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("children terminated");
    assert!(start.elapsed() < Duration::from_secs(2));
}

/// Holds its first step open until released, recording every request —
/// the pacing a message aimed at a running child needs.
#[derive(Clone, Default)]
struct PacedProvider {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    requests: Arc<std::sync::Mutex<Vec<Request>>>,
}

impl PacedProvider {
    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

impl Provider for PacedProvider {
    fn stream(&self, req: Request) -> anyhow::Result<EventStream> {
        let first = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(req);
            requests.len() == 1
        };
        let started = self.started.clone();
        let release = self.release.clone();
        Ok(Box::pin(stream::unfold(0, move |state| {
            let started = started.clone();
            let release = release.clone();
            async move {
                match state {
                    0 => {
                        if first {
                            started.notify_one();
                            release.notified().await;
                        }
                        Some((ProviderEvent::TextDelta("step done".into()), 1))
                    }
                    1 => Some((
                        ProviderEvent::TurnComplete {
                            stop_reason: StopReason::EndTurn,
                            usage: Usage::default(),
                        },
                        2,
                    )),
                    _ => None,
                }
            }
        })))
    }
}

/// Every text block a request carried, in one string — what the model
/// was actually looking at when it was asked.
fn transcript_text(request: &Request) -> String {
    request
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn task_context(parent_id: &str, spawner: Arc<SubagentSpawner>) -> ToolContext {
    background_tool_context(parent_id.to_string(), spawner, &std::env::temp_dir())
}

/// The running half of the message verb: the child sees it at its next
/// step boundary, exactly as a root turn sees a mid-turn steer.
#[tokio::test]
async fn a_message_to_a_running_task_arrives_at_its_next_step() {
    let (store, parent_id) = temp_store();
    let provider = PacedProvider::default();
    let spawner = patient_spawner(Arc::new(provider.clone()), &store);
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let task = registry.get("task").unwrap();
    let message = registry
        .get("task_message")
        .expect("task_message is registered");

    let started = task
        .run(
            serde_json::json!({
                "description": "deferred survey",
                "prompt": "look around",
                "subagent_type": "explore",
                "background": true,
            }),
            task_context(&parent_id, spawner.clone()),
        )
        .await;
    assert!(!started.is_error, "{}", started.content);
    let child_id = started.child_session_id().unwrap().to_string();
    // The child is mid-step: its first provider call is in flight.
    provider.started.notified().await;

    let sent = message
        .run(
            serde_json::json!({
                "task_id": child_id,
                "message": "use the staging config instead",
            }),
            task_context(&parent_id, spawner.clone()),
        )
        .await;

    assert!(!sent.is_error, "{}", sent.content);
    assert!(sent.content.contains("next step"), "{}", sent.content);
    provider.release.notify_one();
    let notification = tokio::time::timeout(Duration::from_secs(5), notifications.recv())
        .await
        .expect("notification arrives")
        .expect("channel open");
    assert!(!notification.is_error, "{}", notification.text);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2, "child never took a second step");
    let second = transcript_text(&requests[1]);
    assert!(
        second.contains("use the staging config instead"),
        "child never saw the message: {second}"
    );
    // Nothing is left waiting once the child has taken it.
    let listing = registry
        .get("tasks")
        .unwrap()
        .run(
            serde_json::json!({}),
            task_context(&parent_id, spawner.clone()),
        )
        .await;
    assert!(!listing.content.contains("pending"), "{}", listing.content);

    spawner.shutdown().await;
}

/// The undelivered rule, mirrored from the root: a message the child's
/// turn ended before taking waits for its next resume instead of
/// vanishing with the channel.
#[tokio::test]
async fn a_message_the_child_never_saw_lands_in_its_next_resume() {
    let (store, parent_id) = temp_store();
    let provider = PacedProvider::default();
    let spawner = patient_spawner(Arc::new(provider.clone()), &store);
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let task = registry.get("task").unwrap();
    let tasks = registry.get("tasks").unwrap();
    let message = registry.get("task_message").unwrap();

    let started = task
        .run(
            serde_json::json!({
                "description": "deferred survey",
                "prompt": "look around",
                "subagent_type": "explore",
                "background": true,
            }),
            task_context(&parent_id, spawner.clone()),
        )
        .await;
    let child_id = started.child_session_id().unwrap().to_string();
    provider.started.notified().await;

    let sent = message
        .run(
            serde_json::json!({
                "task_id": child_id,
                "message": "check the migration too",
            }),
            task_context(&parent_id, spawner.clone()),
        )
        .await;
    assert!(!sent.is_error, "{}", sent.content);

    // Visibility: the listing says the message has not been read.
    let listing = tasks
        .run(
            serde_json::json!({}),
            task_context(&parent_id, spawner.clone()),
        )
        .await;
    assert!(
        listing.content.contains("1 message pending"),
        "{}",
        listing.content
    );

    // The turn ends without ever reaching a step boundary.
    spawner.abort_all();
    let _ = tokio::time::timeout(Duration::from_secs(5), notifications.recv()).await;
    for _ in 0..200 {
        if !spawner.session_is_active(&child_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let resumed = task
        .run(
            serde_json::json!({
                "description": "follow up",
                "prompt": "continue where you left off",
                "subagent_type": "explore",
                "background": false,
                "task_id": child_id,
            }),
            task_context(&parent_id, spawner.clone()),
        )
        .await;

    assert!(!resumed.is_error, "{}", resumed.content);
    let requests = provider.requests();
    let last = transcript_text(requests.last().unwrap());
    assert!(
        last.contains("check the migration too"),
        "the undelivered message vanished: {last}"
    );
    assert!(
        last.contains("continue where you left off"),
        "the resume prompt is missing: {last}"
    );
    // Carried once, not forever.
    let listing = tasks
        .run(
            serde_json::json!({}),
            task_context(&parent_id, spawner.clone()),
        )
        .await;
    assert!(!listing.content.contains("pending"), "{}", listing.content);

    spawner.shutdown().await;
}

/// Panics inside its stream on the opening prompt "explode" — the
/// abnormal ending nothing in the pipeline expects — and answers
/// anything else at once, so one provider serves both the doomed task
/// and the healthy one after it.
#[derive(Clone)]
struct PanicOnExplode;

impl Provider for PanicOnExplode {
    fn stream(&self, request: Request) -> anyhow::Result<EventStream> {
        let opening = request
            .messages
            .first()
            .and_then(|message| message.content.first())
            .and_then(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            });
        if opening == Some("explode") {
            panic!("provider exploded (the panic this test injects)");
        }
        Ok(Box::pin(stream::iter(vec![
            ProviderEvent::TextDelta("calm answer".into()),
            ProviderEvent::TurnComplete {
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
            },
        ])))
    }
}

/// The exactly-one invariant against abnormal termination: a background
/// task whose future panics still produces a notification saying the
/// task died, and the runtime it panicked in still runs the next task —
/// no permit vanishes, no poisoned lock cascades. (The panic backtrace
/// in the test output is the panic under test.)
#[tokio::test]
async fn a_panicking_background_task_reports_its_death_and_spares_the_next() {
    let (store, session_id) = temp_store();
    let spawner = patient_spawner(Arc::new(PanicOnExplode), &store);
    let mut notifications = spawner.subscribe();
    let task = task_tool(spawner.clone());

    let doomed = task
        .run(
            serde_json::json!({
                "description": "doomed survey",
                "prompt": "explode",
                "subagent_type": "explore",
                "background": true,
            }),
            task_context(&session_id, spawner.clone()),
        )
        .await;
    assert!(!doomed.is_error, "{}", doomed.content);

    let died = tokio::time::timeout(Duration::from_secs(5), notifications.recv())
        .await
        .expect("the death was reported")
        .expect("channel open");
    assert!(died.is_error, "{}", died.text);
    assert_eq!(died.description, "doomed survey");
    assert_eq!(died.parent_session_id, session_id);
    assert!(died.text.contains("ended abnormally"), "{}", died.text);

    // The runtime survives its dead child: the next background task
    // registers, runs and notifies exactly as if nothing had happened.
    let healthy = task
        .run(
            serde_json::json!({
                "description": "healthy survey",
                "prompt": "carry on",
                "subagent_type": "explore",
                "background": true,
            }),
            task_context(&session_id, spawner.clone()),
        )
        .await;
    assert!(!healthy.is_error, "{}", healthy.content);
    let completed = tokio::time::timeout(Duration::from_secs(5), notifications.recv())
        .await
        .expect("the completion arrived")
        .expect("channel open");
    assert!(!completed.is_error, "{}", completed.text);
    assert!(completed.text.contains("calm answer"), "{}", completed.text);

    spawner.shutdown().await;
}

/// The boundary steer durability rests on: an error ahead of the prompt
/// append marks itself `TurnNeverStarted`, and the `WouldBlock` it wraps
/// stays reachable underneath — the notification router's lock-retry
/// loop downcasts to it through the marker.
#[tokio::test]
async fn a_turn_that_cannot_take_the_writer_marks_itself_never_started() {
    let (store, session_id) = temp_store();
    let _writer = store.acquire_writer(&session_id).unwrap();
    let (events, _events_rx) = loop_event_channel(LOOP_EVENT_CAPACITY);
    let resolver = FixedProviderResolver::new(Arc::new(Silent));

    let error = run_turn(
        &resolver,
        &ToolRegistry::read_only(),
        &store,
        &session_id,
        "hello",
        &[],
        None,
        LoopConfig::default(),
        events,
        tokio_util::sync::CancellationToken::new(),
        ToolContext::root(std::env::temp_dir()),
        None,
    )
    .await
    .expect_err("the held writer must decline the turn");

    assert!(
        error
            .downcast_ref::<ilar::agent::TurnNeverStarted>()
            .is_some(),
        "not marked never-started: {error:#}"
    );
    assert!(
        error
            .downcast_ref::<ilar::agent::TurnNeverStarted>()
            .expect("marked")
            .causes()
            .any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::WouldBlock)
            }),
        "the WouldBlock io error is still reachable through the marker: {error:#}"
    );
    assert_eq!(
        error.to_string(),
        format!("{error:#}"),
        "the marker adds no display layer of its own"
    );
}

/// Hangs forever on the opening prompt "hang", answers anything else,
/// and records every request — one provider to occupy the concurrency
/// slot and to witness what a later resume actually carried.
#[derive(Clone, Default)]
struct RecordingPendingOnHang {
    requests: Arc<std::sync::Mutex<Vec<Request>>>,
}

impl RecordingPendingOnHang {
    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

impl Provider for RecordingPendingOnHang {
    fn stream(&self, request: Request) -> anyhow::Result<EventStream> {
        let opening = request
            .messages
            .first()
            .and_then(|message| message.content.first())
            .and_then(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .map(str::to_string);
        self.requests.lock().unwrap().push(request);
        if opening.as_deref() == Some("hang") {
            return Ok(Box::pin(stream::pending()));
        }
        Ok(Box::pin(stream::iter(vec![
            ProviderEvent::TextDelta("resumed answer".into()),
            ProviderEvent::TurnComplete {
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
            },
        ])))
    }
}

/// A detached resume that ends before its turn starts leaves the message
/// parked, and its notification has to say so — the foreground path
/// does, and a model told nothing sends the message again.
#[tokio::test]
async fn a_detached_resume_cancelled_in_the_lease_wait_says_its_message_waits() {
    let (store, parent_id) = temp_store();
    let provider = RecordingPendingOnHang::default();
    let spawner = patient_spawner(Arc::new(provider.clone()), &store);
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let task = registry.get("task").unwrap();
    let message = registry.get("task_message").unwrap();

    let finished = task
        .run(
            serde_json::json!({
                "description": "original survey",
                "prompt": "original scope",
                "subagent_type": "explore",
                "background": false,
            }),
            task_context(&parent_id, spawner.clone()),
        )
        .await;
    assert!(!finished.is_error, "{}", finished.content);
    let child_id = finished.child_session_id().unwrap().to_string();

    // A mutable task that never finishes holds the shared checkout.
    let occupant = task
        .run(
            serde_json::json!({
                "description": "hold the checkout",
                "prompt": "hang",
                "subagent_type": "explore",
            }),
            task_context(&parent_id, spawner.clone()),
        )
        .await;
    assert!(!occupant.is_error, "{}", occupant.content);

    let sent = message
        .run(
            serde_json::json!({
                "task_id": child_id,
                "message": "also check the flag parsing",
            }),
            task_context(&parent_id, spawner.clone()),
        )
        .await;
    assert!(!sent.is_error, "{}", sent.content);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !spawner
            .running_tasks()
            .iter()
            .any(|task| task.session_id == child_id && task.waiting)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the resume queues behind the occupant");

    // The resume alone: stopping the occupant too could free the lease
    // in the same instant, and a resume that wins it starts its turn —
    // a different ending, in which the message is delivered.
    assert!(spawner.cancel_task(&child_id), "the resume was not running");
    let resumed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let notification = notifications.recv().await.unwrap();
            if notification.description.starts_with("message:") {
                break notification;
            }
        }
    })
    .await
    .expect("the cancelled resume notifies");
    assert!(resumed.text.contains("still queued"), "{}", resumed.text);
    assert!(resumed.text.contains("next resumed"), "{}", resumed.text);

    spawner.abort_all();
    spawner.shutdown().await;
}

/// One concurrency slot, so "concurrent subagent limit reached" is one
/// hung background task away — the deterministic stand-in for every
/// early return of the resume path.
fn single_slot_spawner(provider: Arc<dyn Provider>, store: &SessionStore) -> Arc<SubagentSpawner> {
    Arc::new(
        SubagentSpawner::new(
            Arc::new(FixedProviderResolver::new(provider)),
            store.clone(),
            vec![AgentDefinition {
                name: "explore".into(),
                description: "explores".into(),
                model: None,
                prompt: "".into(),
                workspace_mode: AgentWorkspaceMode::Mutable,
                tools: None,
            }],
            std::env::temp_dir(),
            0,
            1,
            3,
            ProjectInstructions::Include,
        )
        .with_stall_timeout(Duration::from_secs(60)),
    )
}

/// The message half of steer durability: a resume the concurrency limit
/// refuses leaves the message parked — and says so instead of claiming
/// finality — and the child's next successful resume delivers it.
#[tokio::test]
async fn a_message_refused_by_the_concurrency_limit_waits_for_the_next_resume() {
    let (store, parent_id) = temp_store();
    let provider = RecordingPendingOnHang::default();
    let spawner = single_slot_spawner(Arc::new(provider.clone()), &store);
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let task = registry.get("task").unwrap();
    let tasks = registry.get("tasks").unwrap();
    let message = registry.get("task_message").unwrap();

    // A finished child to message later.
    let finished = task
        .run(
            serde_json::json!({
                "description": "original survey",
                "prompt": "original scope",
                "subagent_type": "explore",
                "background": false,
            }),
            task_context(&parent_id, spawner.clone()),
        )
        .await;
    assert!(!finished.is_error, "{}", finished.content);
    let child_id = finished.child_session_id().unwrap().to_string();

    // Occupy the one slot with a hung background task.
    let occupant = task
        .run(
            serde_json::json!({
                "description": "occupy the slot",
                "prompt": "hang",
                "subagent_type": "explore",
                "background": true,
            }),
            task_context(&parent_id, spawner.clone()),
        )
        .await;
    assert!(!occupant.is_error, "{}", occupant.content);

    let refused = message
        .run(
            serde_json::json!({
                "task_id": child_id,
                "message": "also check the flag parsing",
            }),
            task_context(&parent_id, spawner.clone()),
        )
        .await;
    assert!(refused.is_error, "{}", refused.content);
    // The refusal says what to do instead of contradicting itself.
    assert!(
        refused.content.contains("which is the limit"),
        "{}",
        refused.content
    );
    assert!(
        !refused.content.contains("try again"),
        "a refusal that says both is no instruction: {}",
        refused.content
    );
    // No claimed finality for a message that is in fact kept.
    assert!(refused.content.contains("queued"), "{}", refused.content);

    // The listing agrees the message is owed a reading.
    let listing = tasks
        .run(
            serde_json::json!({}),
            task_context(&parent_id, spawner.clone()),
        )
        .await;
    assert!(
        listing.content.contains("1 message pending"),
        "{}",
        listing.content
    );

    // Free the slot; the occupant's cancellation notice is not this
    // test's subject.
    spawner.abort_all();
    let _ = tokio::time::timeout(Duration::from_secs(5), notifications.recv()).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while spawner.running_background() != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the occupant released its slot");

    let resumed = task
        .run(
            serde_json::json!({
                "description": "follow up",
                "prompt": "continue where you left off",
                "subagent_type": "explore",
                "background": false,
                "task_id": child_id,
            }),
            task_context(&parent_id, spawner.clone()),
        )
        .await;
    assert!(!resumed.is_error, "{}", resumed.content);

    let requests = provider.requests();
    let last = transcript_text(requests.last().unwrap());
    assert!(
        last.contains("also check the flag parsing"),
        "the refused message vanished: {last}"
    );
    assert!(
        last.contains("continue where you left off"),
        "the resume prompt is missing: {last}"
    );
    // Delivered exactly once: nothing waits after the resume took it.
    let listing = tasks
        .run(
            serde_json::json!({}),
            task_context(&parent_id, spawner.clone()),
        )
        .await;
    assert!(!listing.content.contains("pending"), "{}", listing.content);

    spawner.shutdown().await;
}

/// One call through the executor, as a turn would make it.
async fn call_tool(
    registry: &ToolRegistry,
    ctx: ToolContext,
    name: &str,
    input: serde_json::Value,
) -> ilar::tools::ToolOutput {
    ilar::tools::executor::execute_calls(
        vec![ilar::tools::executor::ToolCall {
            id: format!("{name}-call"),
            name: name.into(),
            input,
        }],
        |name| registry.get(name),
        ctx,
        tokio_util::sync::CancellationToken::new(),
    )
    .await
    .remove(0)
    .output
}

/// With nothing of its own running, `wait` does not wait: a model that
/// calls it by habit hears so at once rather than sitting out a timeout.
#[tokio::test]
async fn wait_with_nothing_running_answers_at_once() {
    let (store, session_id) = temp_store();
    let spawner = spawner(Arc::new(MockProvider::new(vec![])), &store);
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let ctx = background_tool_context(session_id, spawner.clone(), std::env::temp_dir().as_ref());

    let started = std::time::Instant::now();
    let out = call_tool(&registry, ctx, "wait", serde_json::json!({})).await;
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content.contains("nothing to wait for"),
        "{}",
        out.content
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    spawner.shutdown().await;
}

/// A job ends and nothing steers its result into this turn — the
/// gateway, exec and serve deliver it as the next turn — so the model is
/// told to end its response. `wait` never carries the result itself.
#[tokio::test]
async fn wait_returns_when_a_job_ends_and_says_where_its_result_goes() {
    let (store, session_id) = temp_store();
    let spawner = spawner(Arc::new(MockProvider::new(vec![])), &store);
    let _notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let ctx = background_tool_context(session_id, spawner.clone(), std::env::temp_dir().as_ref());

    let started = call_tool(
        &registry,
        ctx.clone(),
        "bash",
        // The output, "wait-marker", is not spelled in the command: the
        // job's name quotes the command, the result never shows.
        serde_json::json!({"command": "sleep 0.3; printf %s%s wait -marker", "run_in_background": true}),
    )
    .await;
    assert!(!started.is_error, "{}", started.content);
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        call_tool(&registry, ctx, "wait", serde_json::json!({})),
    )
    .await
    .expect("wait returned when the job ended");
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.starts_with("Finished:"), "{}", out.content);
    assert!(out.content.contains("end your response"), "{}", out.content);
    assert!(!out.content.contains("wait-marker"), "{}", out.content);
    spawner.shutdown().await;
}

/// The TUI steers a result into the running turn: `wait` says it
/// follows, and the loop appends it at the next step.
#[tokio::test]
async fn wait_says_a_steered_result_follows() {
    let (store, session_id) = temp_store();
    let spawner = spawner(Arc::new(MockProvider::new(vec![])), &store);
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let mut ctx =
        background_tool_context(session_id, spawner.clone(), std::env::temp_dir().as_ref());
    let (steer, steers) = ilar::agent::steer_channel();
    ctx.steers = Some(steers.signal());
    // The front end's part: a completion for the running turn is
    // steered into it.
    tokio::spawn(async move {
        if let Some(notification) = notifications.recv().await {
            let _ = steer.send(notification.text.into());
        }
    });

    call_tool(
        &registry,
        ctx.clone(),
        "bash",
        serde_json::json!({"command": "sleep 0.3", "run_in_background": true}),
    )
    .await;
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        call_tool(&registry, ctx, "wait", serde_json::json!({})),
    )
    .await
    .expect("wait returned");
    assert!(out.content.starts_with("Finished:"), "{}", out.content);
    assert!(out.content.contains("follows"), "{}", out.content);
    drop(steers);
    spawner.shutdown().await;
}

/// A person typing into the turn ends the wait at once: a turn held
/// open must never make them wait out a timeout to be heard.
#[tokio::test]
async fn a_message_interrupts_a_wait() {
    let (store, session_id) = temp_store();
    let spawner = patient_spawner(Arc::new(MockProvider::new(vec![])), &store);
    let _notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap();
    let mut ctx =
        background_tool_context(session_id, spawner.clone(), std::env::temp_dir().as_ref());
    let (steer, steers) = ilar::agent::steer_channel();
    ctx.steers = Some(steers.signal());

    call_tool(
        &registry,
        ctx.clone(),
        "bash",
        serde_json::json!({"command": "sleep 30", "run_in_background": true}),
    )
    .await;
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = steer.send("are you there?".into());
    });
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        call_tool(&registry, ctx, "wait", serde_json::json!({})),
    )
    .await
    .expect("the message ended the wait");
    assert!(out.content.contains("new message"), "{}", out.content);
    assert!(out.content.contains("Still running"), "{}", out.content);
    drop(steers);
    spawner.shutdown().await;
}

/// A render run as a service holds no checkout; with notify it reports
/// its exit like a job — `wait` sees it, and the report carries the
/// log's tail — so neither a poll loop nor `setsid nohup` is needed.
#[tokio::test]
async fn a_service_started_with_notify_reports_its_exit_like_a_job() {
    let (store, session_id) = temp_store();
    let spawner = spawner(Arc::new(MockProvider::new(vec![])), &store);
    let mut notifications = spawner.subscribe();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap()
        .with_services(ilar::tools::service::ServiceManager::new())
        .unwrap();
    let ctx = background_tool_context(session_id, spawner.clone(), std::env::temp_dir().as_ref());

    let started = call_tool(
        &registry,
        ctx.clone(),
        "service",
        serde_json::json!({
            "action": "start",
            "name": "render",
            "command": "sleep 0.3; echo frame-done",
            "notify": true
        }),
    )
    .await;
    assert!(!started.is_error, "{}", started.content);
    assert!(
        started.content.contains("reports when it exits"),
        "{}",
        started.content
    );
    // Its watcher says what it is: the services panel already shows the
    // service, so the agents panel leaves this row out.
    assert!(
        spawner
            .running_tasks()
            .iter()
            .any(|task| task.job == Some(JobKind::ServiceWatch)),
        "{:?}",
        spawner.running_tasks()
    );

    let waited = tokio::time::timeout(
        Duration::from_secs(10),
        call_tool(&registry, ctx, "wait", serde_json::json!({})),
    )
    .await
    .expect("wait saw the service end");
    assert!(
        waited.content.starts_with("Finished:"),
        "{}",
        waited.content
    );
    assert!(
        waited.content.contains("service render"),
        "{}",
        waited.content
    );

    let report = tokio::time::timeout(Duration::from_secs(5), notifications.recv())
        .await
        .expect("the exit was reported")
        .unwrap();
    assert!(!report.is_error, "{}", report.text);
    assert!(report.text.contains("exit 0"), "{}", report.text);
    assert!(report.text.contains("frame-done"), "{}", report.text);
    spawner.shutdown().await;
}

async fn next_report(
    notifications: &mut tokio::sync::mpsc::Receiver<Notification>,
) -> Notification {
    tokio::time::timeout(Duration::from_secs(10), notifications.recv())
        .await
        .expect("a report")
        .unwrap()
}

/// How a notifying service ends decides what its report says: a failed
/// render is a failure, a stop by name is not, and a cancel of the
/// watcher stops the render too — "cancelled" must be true of the work.
#[tokio::test]
async fn a_notifying_service_reports_failure_stop_and_cancel_truthfully() {
    let (store, session_id) = temp_store();
    let spawner = patient_spawner(Arc::new(MockProvider::new(vec![])), &store);
    let mut notifications = spawner.subscribe();
    let manager = ilar::tools::service::ServiceManager::new();
    let registry = ToolRegistry::builtin()
        .with_subagents(spawner.clone())
        .unwrap()
        .with_services(manager.clone())
        .unwrap();
    let ctx = background_tool_context(session_id, spawner.clone(), std::env::temp_dir().as_ref());
    let start = |name: &'static str, command: &'static str| {
        call_tool(
            &registry,
            ctx.clone(),
            "service",
            serde_json::json!({"action": "start", "name": name, "command": command, "notify": true}),
        )
    };
    start("broken", "echo nope; exit 3").await;
    let failed = next_report(&mut notifications).await;
    assert!(failed.is_error, "{}", failed.text);
    assert!(failed.text.contains("exit 3"), "{}", failed.text);

    start("stopped", "sleep 30").await;
    call_tool(
        &registry,
        ctx.clone(),
        "service",
        serde_json::json!({"action": "stop", "name": "stopped"}),
    )
    .await;
    let stopped = next_report(&mut notifications).await;
    assert!(!stopped.is_error, "{}", stopped.text);

    start("cancelled", "sleep 30").await;
    spawner.abort_all();
    let cancelled = next_report(&mut notifications).await;
    assert!(cancelled.text.contains("cancelled"), "{}", cancelled.text);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = call_tool(
                &registry,
                ctx.clone(),
                "service",
                serde_json::json!({"action": "status", "name": "cancelled"}),
            )
            .await;
            if !status.content.contains("running") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the service stops with its cancelled watcher");
    spawner.shutdown().await;
}

#[tokio::test]
async fn recovered_notification_cannot_resume_a_disallowed_child() {
    let (store, root_id) = temp_store();
    let child_id = new_id();
    store
        .create(SessionMeta {
            session_id: child_id.clone(),
            parent_id: Some(root_id.clone()),
            agent: "explore".into(),
            model: "zai/glm-4.7".into(),
            workspace: None,
            cwd: None,
        })
        .unwrap();
    store
        .acquire_writer(&child_id)
        .unwrap()
        .load()
        .unwrap()
        .append(SessionEvent::ModelChange {
            id: new_id(),
            model: "zai/glm-4.7-flash".into(),
            variant: None,
            ts: chrono::Utc::now(),
        })
        .unwrap();
    let provider = Arc::new(MockProvider::new(vec![]));
    let spawner = spawner(provider.clone(), &store);
    for policy in [None, Some(vec![])] {
        ilar::runtime::persist_subagent_models(&store, &root_id, policy).unwrap();
        let outcome = spawner
            .route_notification(
                Notification {
                    parent_session_id: child_id.clone(),
                    description: "recovered".into(),
                    text: format!("recovered child result {}", new_id()),
                    is_error: false,
                },
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
        // A failed resume reports to the child's own parent, not the root model.
        let RouteOutcome::Replace(replacement) = outcome else {
            panic!("expected replacement notification");
        };
        assert_eq!(replacement.parent_session_id, root_id);
        assert!(replacement.is_error && replacement.text.contains("not allowed"));
    }
    assert!(provider.requests().is_empty());
}
