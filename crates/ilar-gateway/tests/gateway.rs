use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ilar::config::{Config, Loader};
use ilar::provider::{FixedProviderResolver, MockProvider, ProviderEvent, StopReason};
use ilar::session::Usage;
use ilar_gateway::channel::FakeChannel;
use ilar_gateway::config::GatewayConfig;
use ilar_gateway::gateway::{BUSY_REPLY, Gateway};
use ilar_gateway::routes::RouteStore;

fn config(dir: &Path) -> Config {
    for sub in ["config", "state", "project", "workspace"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
    Loader::with_env(vec![("ILAR_ZAI_API_KEY", "zk".to_string())])
        .config_dir(dir.join("config"))
        .state_dir(dir.join("state"))
        .project_dir(dir.join("project"))
        .resolve()
        .unwrap()
}

fn says(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::TurnComplete {
            stop_reason: StopReason::EndTurn,
            usage: Usage::default(),
        },
    ]
}

fn delegates(prompt: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallStarted {
            id: "task-1".into(),
            name: "task".into(),
            item_id: None,
        },
        ProviderEvent::ToolCallCompleted {
            id: "task-1".into(),
            name: "task".into(),
            input: serde_json::json!({
                "description": "survey",
                "prompt": prompt,
                "subagent_type": "explore",
                "background": true,
            }),
        },
        ProviderEvent::TurnComplete {
            stop_reason: StopReason::ToolUse,
            usage: Usage::default(),
        },
    ]
}

fn messages(text: &str, chat: Option<&str>) -> Vec<ProviderEvent> {
    let mut input = serde_json::json!({"text": text});
    if let Some(chat) = chat {
        input["chat"] = serde_json::json!(chat);
    }
    vec![
        ProviderEvent::ToolCallStarted {
            id: "msg-1".into(),
            name: "message".into(),
            item_id: None,
        },
        ProviderEvent::ToolCallCompleted {
            id: "msg-1".into(),
            name: "message".into(),
            input,
        },
        ProviderEvent::TurnComplete {
            stop_reason: StopReason::ToolUse,
            usage: Usage::default(),
        },
    ]
}

/// A gateway on a fake channel and a scripted provider, running.
fn gateway(dir: &Path, turns: Vec<Vec<ProviderEvent>>) -> (Arc<Gateway>, Arc<FakeChannel>) {
    // No goodbye on cancel: a test counting sends after it would flake.
    gateway_with(
        dir,
        turns,
        GatewayConfig {
            announce: false,
            ..GatewayConfig::default()
        },
    )
}

fn gateway_with(
    dir: &Path,
    turns: Vec<Vec<ProviderEvent>>,
    settings: GatewayConfig,
) -> (Arc<Gateway>, Arc<FakeChannel>) {
    let config = config(dir);
    let settings = GatewayConfig {
        workspace: Some(dir.join("workspace")),
        ..settings
    };
    let resolver = Arc::new(FixedProviderResolver::new(Arc::new(MockProvider::new(
        turns,
    ))));
    let fake = FakeChannel::new("fake");
    let gateway = Gateway::new(config, settings, resolver, vec![fake.clone()]).unwrap();
    tokio::spawn(gateway.clone().run());
    (gateway, fake)
}

const WAIT: Duration = Duration::from_secs(10);

/// A reply with usage on it, for what `/cost` and `/status` read.
fn says_costing(text: &str, input_tokens: u64, output_tokens: u64) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::TurnComplete {
            stop_reason: StopReason::EndTurn,
            usage: Usage {
                input_tokens,
                output_tokens,
                ..Usage::default()
            },
        },
    ]
}

/// The console: what the chat can ask about its own seat. Each is a
/// read of state that exists — the model, the turn, the spend, the
/// tasks — answered by the gateway with no model involved.
#[tokio::test]
async fn the_console_commands_read_the_seat() {
    let dir = tempfile::tempdir().unwrap();
    let settings = GatewayConfig {
        announce: false,
        model: Some("zai/glm-4.7".into()),
        ..GatewayConfig::default()
    };
    let (gateway, fake) = gateway_with(
        dir.path(),
        vec![
            says_costing("hello there", 1000, 500),
            calls("bash", serde_json::json!({"command": "sleep 3"})),
            says("done"),
        ],
        settings,
    );
    // Before anything was said: the ids are known, the seat is not.
    fake.inject("/whoami", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(1, WAIT).await;
    assert!(
        sent[0].text.contains("Sender alice in chat chat-1 on fake"),
        "{}",
        sent[0].text
    );
    fake.inject("/status", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, WAIT).await;
    assert!(sent[1].text.contains("No session open"), "{}", sent[1].text);

    fake.inject("hi", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(3, WAIT).await;
    assert_eq!(sent[2].text, "hello there");
    fake.inject("/cost", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(4, WAIT).await;
    let cost = &sent[3].text;
    assert!(cost.contains("Tokens: 1,000 in"), "{cost}");
    assert!(cost.contains("500 out"), "{cost}");
    assert!(
        cost.contains("Cost: $"),
        "a priced model shows a price: {cost}"
    );
    assert!(cost.contains("zai/glm-4.7"), "{cost}");
    fake.inject("/status", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(5, WAIT).await;
    let status = &sent[4].text;
    assert!(status.contains("Model: zai/glm-4.7"), "{status}");
    assert!(status.contains("Turn: idle"), "{status}");
    assert!(status.contains("Subagents: none"), "{status}");
    assert!(status.contains("Context: about 1,500 tokens"), "{status}");

    // Mid-turn, the status says so and how long. Asked until the turn
    // has actually started — the handler opens the seat and spawns the
    // tool first, and a loaded box takes its time over that.
    fake.inject("run something slow", "chat-1", "alice").await;
    let mut count = 5;
    let mut seen_running = false;
    for _ in 0..20 {
        fake.inject("/status", "chat-1", "alice").await;
        count += 1;
        let sent = fake.wait_for_sent(count, WAIT).await;
        let status = &sent[count - 1].text;
        assert!(status.starts_with("Model:"), "{status}");
        if status.contains("Turn: running for") {
            seen_running = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(seen_running, "the status never saw the turn running");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let sent = fake.wait_for_sent(count + 1, Duration::from_secs(15)).await;
        if sent.iter().any(|m| m.text == "done") {
            count = sent.len();
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{sent:?}");
    }
    fake.inject("/tasks", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(count + 1, WAIT).await;
    let tasks = &sent.last().unwrap().text;
    assert!(tasks.contains("No subagents running"), "{tasks}");
    gateway.cancel();
}

/// `/cron` shows the jobs the model scheduled for this chat, and takes
/// one away by name; adding stays with the model.
#[tokio::test]
async fn cron_jobs_are_listed_and_removed_from_the_chat() {
    let dir = tempfile::tempdir().unwrap();
    let settings = GatewayConfig {
        announce: false,
        ..GatewayConfig::default()
    };
    let (gateway, fake) = gateway_with(
        dir.path(),
        vec![
            calls(
                "cron",
                serde_json::json!({"action": "add", "name": "ping", "prompt": "say hi", "every_secs": 3600}),
            ),
            says("scheduled"),
        ],
        settings,
    );
    // The gateway's own weekly review is on by default and goes to the
    // last active chat, so it is on the list from the start.
    fake.inject("/cron", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(1, WAIT).await;
    assert!(sent[0].text.contains("weekly review"), "{}", sent[0].text);
    assert!(!sent[0].text.contains("ping"), "{}", sent[0].text);
    fake.inject("ping me hourly", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, WAIT).await;
    assert_eq!(sent[1].text, "scheduled");
    fake.inject("/cron", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(3, WAIT).await;
    let listing = &sent[2].text;
    assert!(listing.contains("ping"), "{listing}");
    assert!(listing.contains("every 1h 0m"), "{listing}");
    assert!(listing.contains("next "), "{listing}");
    fake.inject("/cron remove ping", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(4, WAIT).await;
    assert!(sent[3].text.starts_with("Removed ping"), "{}", sent[3].text);
    fake.inject("/cron", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(5, WAIT).await;
    assert!(!sent[4].text.contains("ping"), "{}", sent[4].text);
    assert!(sent[4].text.contains("weekly review"), "{}", sent[4].text);
    fake.inject("/cron remove ping", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(6, WAIT).await;
    assert!(sent[5].text.starts_with("No job ping"), "{}", sent[5].text);
    gateway.cancel();
}

/// In a room the model is told who spoke, since several people do;
/// in a private chat the one person needs no name.
#[tokio::test]
async fn a_room_message_names_its_sender_and_a_private_one_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, fake) = gateway(dir.path(), vec![says("hello all"), says("hello you")]);
    fake.inject_in_group("hi everyone", "room-1", "alice").await;
    fake.wait_for_sent(1, WAIT).await;
    fake.inject("hi", "chat-1", "alice").await;
    fake.wait_for_sent(2, WAIT).await;
    let store = ilar::runtime::session_store(&config(dir.path()));
    let first_prompt = |key: &str| {
        store
            .load(&session_of(dir.path(), key))
            .unwrap()
            .events()
            .iter()
            .find_map(|event| match event {
                ilar::session::SessionEvent::UserMessage { text, .. } => Some(text.clone()),
                _ => None,
            })
            .expect("a prompt")
    };
    // The prompt carries the `<now>` stamp ahead of the words.
    let room = first_prompt("fake:room-1");
    assert!(room.ends_with("\n\nalice: hi everyone"), "{room}");
    let private = first_prompt("fake:chat-1");
    assert!(private.ends_with("\n\nhi"), "{private}");
    assert!(!private.contains("alice:"), "{private}");
    gateway.cancel();
}

/// `/restart` answers, then stops the gateway the way a signal would,
/// and marks the stop as one the process should exit non-zero from.
#[tokio::test]
async fn restart_from_the_chat_is_a_stop_the_service_restarts_on() {
    let dir = tempfile::tempdir().unwrap();
    let settings = GatewayConfig {
        announce: false,
        ..GatewayConfig::default()
    };
    let (gateway, fake) = gateway_with(dir.path(), vec![], settings);
    assert!(!gateway.restart_requested());
    fake.inject("/restart", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(1, WAIT).await;
    assert!(sent[0].text.starts_with("Restarting"), "{}", sent[0].text);
    assert!(gateway.restart_requested());
    assert_eq!(ilar_gateway::gateway::RESTART_EXIT, 75);
    gateway.cancel();
}

#[tokio::test]
async fn a_message_round_trips_through_a_channel() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, fake) = gateway(dir.path(), vec![says("hello there")]);

    fake.inject("hi", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(1, WAIT).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].text, "hello there");
    assert_eq!(sent[0].chat_id, "chat-1");
    gateway.cancel();
}

#[tokio::test]
async fn two_chats_are_two_sessions_and_the_routes_remember_them() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, fake) = gateway(dir.path(), vec![says("one"), says("two")]);

    fake.inject("first", "chat-1", "alice").await;
    fake.wait_for_sent(1, WAIT).await;
    fake.inject("second", "chat-2", "bob").await;
    let sent = fake.wait_for_sent(2, WAIT).await;
    let mut chats: Vec<&str> = sent.iter().map(|m| m.chat_id.as_str()).collect();
    chats.sort();
    assert_eq!(chats, ["chat-1", "chat-2"]);

    let routes = RouteStore::open(dir.path().join("state/gateway/routes.json"))
        .unwrap()
        .snapshot();
    let one = routes.session_for("fake:chat-1").expect("route");
    let two = routes.session_for("fake:chat-2").expect("route");
    assert_ne!(one, two);
    assert_eq!(routes.last_active.as_deref(), Some("fake:chat-2"));
    let store = ilar::runtime::session_store(&config(dir.path()));
    assert_eq!(store.list().len(), 2);
    gateway.cancel();
}

#[tokio::test]
async fn an_inbox_message_reaches_the_last_private_chat() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, fake) = gateway(
        dir.path(),
        vec![says("hi alice"), says("hi room"), says("noted the build")],
    );

    fake.inject("hi", "chat-1", "alice").await;
    fake.wait_for_sent(1, WAIT).await;
    // A room heard from since is not where a script's report goes: it
    // is the person's business.
    fake.inject_in_group("hi bot", "room-1", "alice").await;
    fake.wait_for_sent(2, WAIT).await;
    ilar_gateway::inbox::write(
        gateway.inbox_dir(),
        &ilar_gateway::inbox::InboxMessage {
            source: "ci".into(),
            text: "build green".into(),
            to: None,
        },
    )
    .unwrap();
    let sent = fake.wait_for_sent(3, WAIT).await;
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert_eq!(sent[2].text, "noted the build");
    assert_eq!(sent[2].chat_id, "chat-1");
    assert!(
        ilar_gateway::inbox::drain(gateway.inbox_dir())
            .unwrap()
            .is_empty()
    );
    gateway.cancel();
}

/// The session a chat is bound to, for a test that nothing reset it.
fn session_of(dir: &Path, key: &str) -> String {
    RouteStore::open(dir.join("state/gateway/routes.json"))
        .unwrap()
        .snapshot()
        .session_for(key)
        .expect("a route")
        .to_string()
}

#[tokio::test]
async fn a_scripts_notification_is_never_a_command() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, fake) = gateway(
        dir.path(),
        vec![says("hi alice"), says("noted, the deploy is done")],
    );

    fake.inject("hi", "chat-1", "alice").await;
    fake.wait_for_sent(1, WAIT).await;
    let before = session_of(dir.path(), "fake:chat-1");
    // A script's text goes to the model whatever it looks like.
    ilar_gateway::inbox::write(
        gateway.inbox_dir(),
        &ilar_gateway::inbox::InboxMessage {
            source: "deploy".into(),
            text: "/new".into(),
            to: None,
        },
    )
    .unwrap();
    let sent = fake.wait_for_sent(2, WAIT).await;
    assert_eq!(sent[1].text, "noted, the deploy is done", "{sent:?}");
    assert_eq!(session_of(dir.path(), "fake:chat-1"), before);
    gateway.cancel();
}

/// A channel that is down retries on its own lane. The dispatcher
/// used to be one queue, so a message a dead channel refused held
/// every other channel's replies behind its retries — four tries at
/// `send_retry_secs` apart, per message, while the live chats waited.
#[tokio::test]
async fn a_down_channel_does_not_hold_up_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let settings = GatewayConfig {
        announce: false,
        send_retry_secs: 2,
        workspace: Some(dir.path().join("workspace")),
        ..GatewayConfig::default()
    };
    let resolver = Arc::new(FixedProviderResolver::new(Arc::new(MockProvider::new(
        vec![says("for the dead wire"), says("for the live one")],
    ))));
    let down = FakeChannel::new("down");
    let up = FakeChannel::new("up");
    let gateway = Gateway::new(
        config(dir.path()),
        settings,
        resolver,
        vec![down.clone(), up.clone()],
    )
    .unwrap();
    tokio::spawn(gateway.clone().run());

    // The dead channel refuses three times: six seconds of retrying
    // for its one message.
    down.fail_next_sends(3);
    down.inject("hi", "chat-1", "alice").await;
    // Only once that first send was actually refused — so its retries
    // are what the live channel's reply would queue behind.
    let deadline = tokio::time::Instant::now() + WAIT;
    while down.refusals_left() == 3 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the first send never happened"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    up.inject("hi", "chat-2", "bob").await;
    // Well inside the six seconds the dead channel's message takes on a
    // shared queue, with room for a slow box.
    let sent = up.wait_for_sent(1, Duration::from_secs(4)).await;
    assert_eq!(
        sent.len(),
        1,
        "the live channel's reply waited behind the dead one's retries: {sent:?}"
    );
    assert_eq!(sent[0].text, "for the live one");

    // And the dead channel's message still lands once the wire is back.
    let sent = down.wait_for_sent(1, WAIT).await;
    assert_eq!(sent[0].text, "for the dead wire", "{sent:?}");
    gateway.cancel();
}

#[tokio::test]
async fn a_send_the_channel_refuses_is_tried_again_and_then_reported() {
    let dir = tempfile::tempdir().unwrap();
    let settings = GatewayConfig {
        announce: false,
        send_retry_secs: 0,
        ..GatewayConfig::default()
    };
    let (gateway, fake) = gateway_with(
        dir.path(),
        vec![
            calls("message", serde_json::json!({"text": "first try fails"})),
            says("(nothing more)"),
            calls(
                "message",
                serde_json::json!({"text": "this one never lands"}),
            ),
            says("(nothing more)"),
            says("so what happened?"),
        ],
        settings,
    );
    // One refusal: the retry gets the reply through.
    fake.fail_next_sends(1);
    fake.inject("hi", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(1, WAIT).await;
    assert_eq!(sent[0].text, "first try fails", "{sent:?}");

    // Every try refused: the chat is told, with the text it never got.
    fake.fail_next_sends(4);
    fake.inject("again", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, WAIT).await;
    assert!(
        sent[1].text.starts_with("⚠ Delivering a message failed:"),
        "{sent:?}"
    );
    assert!(
        sent[1].text.contains("What it said: this one never lands"),
        "{sent:?}"
    );

    // And the model, which was told "sent", hears it on its next turn.
    fake.inject("did that arrive?", "chat-1", "alice").await;
    fake.wait_for_sent(3, WAIT).await;
    let session_id = session_of(dir.path(), "fake:chat-1");
    let store = ilar::runtime::session_store(&config(dir.path()));
    let told = store
        .load(&session_id)
        .unwrap()
        .events()
        .iter()
        .any(|event| {
            matches!(event, ilar::session::SessionEvent::UserMessage { text, .. }
                if text.contains("<delivery-failure>") && text.contains("did that arrive?"))
        });
    assert!(told, "the model was never told the message did not go");
    gateway.cancel();
}

#[tokio::test]
async fn a_turn_that_only_thinks_is_reported_not_swallowed() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, fake) = gateway(
        dir.path(),
        vec![vec![
            ProviderEvent::ThinkingDelta("hmm, let me think about that at length".into()),
            ProviderEvent::TurnComplete {
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
            },
        ]],
    );
    fake.inject("so?", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(1, WAIT).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].text, ilar_gateway::gateway::EMPTY_REPLY);
    gateway.cancel();
}

#[tokio::test]
async fn a_message_sent_by_the_tool_replaces_the_final_text() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, fake) = gateway(
        dir.path(),
        vec![
            messages("via tool", None),
            says("final words"),
            says("second reply"),
        ],
    );

    fake.inject("hi", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(1, WAIT).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].text, "via tool");
    assert_eq!(sent[0].chat_id, "chat-1");
    // The final text never follows: the next turn's reply is the next
    // thing the chat sees.
    fake.inject("and?", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, WAIT).await;
    let texts: Vec<&str> = sent.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["via tool", "second reply"], "{sent:?}");
    gateway.cancel();
}

#[tokio::test]
async fn a_message_to_an_unknown_chat_is_refused_and_the_final_text_still_arrives() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, fake) = gateway(
        dir.path(),
        vec![messages("psst", Some("stranger")), says("sorry, cannot")],
    );

    fake.inject("hi", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(1, WAIT).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].text, "sorry, cannot");
    assert_eq!(sent[0].chat_id, "chat-1");
    // The tool told the model why.
    let routes = RouteStore::open(dir.path().join("state/gateway/routes.json"))
        .unwrap()
        .snapshot();
    let session_id = routes.session_for("fake:chat-1").unwrap().to_string();
    let store = ilar::runtime::session_store(&config(dir.path()));
    let refused = store
        .load(&session_id)
        .unwrap()
        .events()
        .iter()
        .any(|event| {
            matches!(event, ilar::session::SessionEvent::ToolResult { content, is_error, .. }
                if *is_error && content.contains("no chat fake:stranger"))
        });
    assert!(refused);
    gateway.cancel();
}

/// One tool call, then the turn yields for its result. Ids are
/// unique across a test: a session refuses a repeated one.
fn calls(name: &str, input: serde_json::Value) -> Vec<ProviderEvent> {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
    let id = format!(
        "{name}-{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    vec![
        ProviderEvent::ToolCallStarted {
            id: id.clone(),
            name: name.into(),
            item_id: None,
        },
        ProviderEvent::ToolCallCompleted {
            id,
            name: name.into(),
            input,
        },
        ProviderEvent::TurnComplete {
            stop_reason: StopReason::ToolUse,
            usage: Usage::default(),
        },
    ]
}

/// Whether a chat's session log holds a tool result matching `check`.
fn has_tool_result(dir: &Path, key: &str, check: impl Fn(&str, bool) -> bool) -> bool {
    let routes = RouteStore::open(dir.join("state/gateway/routes.json"))
        .unwrap()
        .snapshot();
    let session_id = routes.session_for(key).unwrap().to_string();
    has_tool_result_in(dir, &session_id, check)
}

/// The same, for a session named by its id — a background one is not
/// bound to any chat.
fn has_tool_result_in(dir: &Path, session_id: &str, check: impl Fn(&str, bool) -> bool) -> bool {
    let store = ilar::runtime::session_store(&config(dir));
    store
        .load(session_id)
        .unwrap()
        .events()
        .iter()
        .any(|event| {
            matches!(event, ilar::session::SessionEvent::ToolResult { content, is_error, .. }
                if check(content, *is_error))
        })
}

#[tokio::test]
async fn a_fact_kept_in_one_chat_is_found_from_another_and_the_core_reaches_a_new_private_chat() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, fake) = gateway(
        dir.path(),
        vec![
            calls(
                "memory",
                serde_json::json!({
                    "action": "note", "kind": "preference", "title": "Tea",
                    "summary": "the person likes earl grey", "body": "Never coffee after noon.",
                }),
            ),
            calls(
                "memory",
                serde_json::json!({
                    "action": "add", "file": "user", "text": "Likes earl grey",
                }),
            ),
            says("kept"),
            calls("memory_search", serde_json::json!({"query": "earl grey"})),
            says("found it"),
            says("hello new chat"),
            says("hello group"),
        ],
    );
    fake.inject("remember I like earl grey", "chat-1", "alice")
        .await;
    fake.wait_for_sent(1, WAIT).await;
    fake.inject("what tea do I like?", "chat-2", "alice").await;
    fake.wait_for_sent(2, WAIT).await;
    assert!(has_tool_result(
        dir.path(),
        "fake:chat-2",
        |content, is_error| {
            !is_error && content.contains("[preference]") && content.contains("earl grey")
        }
    ));
    // A chat opened after the core was written sees it; a group does not.
    fake.inject("hi", "chat-3", "alice").await;
    fake.wait_for_sent(3, WAIT).await;
    let prompt = gateway.system_prompt("fake:chat-3").unwrap();
    assert!(
        prompt.contains("# Memory") && prompt.contains("Likes earl grey"),
        "{prompt}"
    );
    // The review after a turn writes for it: no standing "when to
    // write" section, which is a terminal session's.
    assert!(!prompt.contains("# Remembering"), "{prompt}");
    fake.inject_in_group("hi all", "room-1", "alice").await;
    fake.wait_for_sent(4, WAIT).await;
    let prompt = gateway.system_prompt("fake:room-1").unwrap();
    assert!(!prompt.contains("# Memory"), "{prompt}");
    // The first two chats opened before the core existed: frozen prompts.
    assert!(
        !gateway
            .system_prompt("fake:chat-1")
            .unwrap()
            .contains("# Memory")
    );
    gateway.cancel();
}

fn schedules_once(secs_from_now: i64, prompt: &str) -> Vec<ProviderEvent> {
    let at = (chrono::Utc::now() + chrono::Duration::seconds(secs_from_now)).to_rfc3339();
    vec![
        ProviderEvent::ToolCallStarted {
            id: "cron-1".into(),
            name: "cron".into(),
            item_id: None,
        },
        ProviderEvent::ToolCallCompleted {
            id: "cron-1".into(),
            name: "cron".into(),
            input: serde_json::json!({
                "action": "add", "name": "ping", "prompt": prompt, "at": at,
            }),
        },
        ProviderEvent::TurnComplete {
            stop_reason: StopReason::ToolUse,
            usage: Usage::default(),
        },
    ]
}

#[tokio::test]
async fn a_scheduled_turn_speaks_only_through_the_message_tool_and_a_one_shot_retires() {
    let dir = tempfile::tempdir().unwrap();
    let settings = GatewayConfig {
        scheduler_tick_secs: 1,
        ..GatewayConfig::default()
    };
    // The chat asks for a reminder; the reminder's turn sends one
    // message and then says something that must not be delivered.
    let (gateway, fake) = gateway_with(
        dir.path(),
        vec![
            schedules_once(1, "remind them"),
            says("scheduled"),
            messages("scheduled hi", None),
            says("(not for the chat)"),
        ],
        settings,
    );
    fake.inject("remind me", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, Duration::from_secs(15)).await;
    let texts: Vec<&str> = sent.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["scheduled", "scheduled hi"], "{sent:?}");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(fake.sent().len(), 2, "{:?}", fake.sent());
    let jobs = ilar_gateway::cron::CronStore::open(dir.path().join("state/gateway/cron.json"))
        .unwrap()
        .list();
    // Only the gateway's own weekly job remains.
    let ids: Vec<&str> = jobs.iter().map(|job| job.id.as_str()).collect();
    assert_eq!(ids, ["weekly"], "{jobs:?}");
    gateway.cancel();
}

#[tokio::test]
async fn a_scheduled_turn_that_fails_says_so_and_a_one_shot_gets_one_more_go() {
    let dir = tempfile::tempdir().unwrap();
    let settings = GatewayConfig {
        scheduler_tick_secs: 1,
        announce: false,
        ..GatewayConfig::default()
    };
    // The reminder's own turn hits a provider that is down.
    let (gateway, fake) = gateway_with(
        dir.path(),
        vec![
            schedules_once(1, "remind them"),
            says("scheduled"),
            vec![ProviderEvent::Error("the provider is down".into())],
        ],
        settings,
    );
    fake.inject("remind me", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, Duration::from_secs(15)).await;
    assert_eq!(sent[0].text, "scheduled", "{sent:?}");
    assert!(
        sent[1].text.starts_with("Job ping failed:") && sent[1].text.contains("provider is down"),
        "{sent:?}"
    );
    // And says what happens next, rather than leaving the person to
    // wonder whether the reminder is gone.
    assert!(
        sent[1].text.contains("runs once more in a minute"),
        "{sent:?}"
    );
    // A one-shot that never fired is not lost: it is scheduled once
    // more, and marked so a second failure ends it.
    let jobs = ilar_gateway::cron::CronStore::open(dir.path().join("state/gateway/cron.json"))
        .unwrap()
        .list();
    let again = jobs
        .iter()
        .find(|job| job.name == "ping")
        .expect("the reminder, scheduled again");
    assert_eq!(again.retries, 1, "{jobs:?}");
    assert!(matches!(
        again.schedule,
        ilar_gateway::cron::Schedule::At { .. }
    ));
    gateway.cancel();
}

#[tokio::test]
async fn a_heartbeat_with_nothing_to_say_sends_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let settings = GatewayConfig {
        scheduler_tick_secs: 1,
        heartbeat: ilar_gateway::config::Heartbeat {
            every_secs: 1,
            prompt: "anything?".into(),
            chats: vec!["fake:chat-1".into()],
        },
        ..GatewayConfig::default()
    };
    // The first beat has something to say and says it through the
    // tool; its final text and the later, silent beats send nothing.
    let (gateway, fake) = gateway_with(
        dir.path(),
        vec![
            says("hi"),
            messages("beat!", None),
            says("(the beat's final text)"),
            says("nothing to report"),
            says("nothing to report"),
        ],
        settings,
    );
    fake.inject("hello", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, WAIT).await;
    let texts: Vec<&str> = sent.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["hi", "beat!"], "{sent:?}");
    assert!(gateway.tool_names("heartbeat:fake:chat-1").is_some());
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(fake.sent().len(), 2, "{:?}", fake.sent());
    // A background session is nobody's address.
    let routes = RouteStore::open(dir.path().join("state/gateway/routes.json"))
        .unwrap()
        .snapshot();
    assert!(routes.session_for("heartbeat:fake:chat-1").is_none());
    gateway.cancel();
}

/// The heartbeat speaks from a session of its own; the chat's session
/// must still learn what it said, or the person's answer to it lands
/// on whatever the chat talked about last.
#[tokio::test]
async fn what_the_heartbeat_said_reaches_the_chats_next_turn_once() {
    let dir = tempfile::tempdir().unwrap();
    let settings = GatewayConfig {
        scheduler_tick_secs: 1,
        heartbeat: ilar_gateway::config::Heartbeat {
            every_secs: 1,
            prompt: "anything?".into(),
            chats: vec!["fake:chat-1".into()],
        },
        ..GatewayConfig::default()
    };
    let mut turns = vec![
        says("workers are running"),
        messages("PR #5 has comments. Want a worker on it?", None),
        says("(the beat's final text)"),
    ];
    turns.extend((0..12).map(|_| says("quiet")));
    let (gateway, fake) = gateway_with(dir.path(), turns, settings);
    fake.inject("start the workers", "chat-1", "alice").await;
    fake.wait_for_sent(2, WAIT).await;
    fake.inject("no, Mikhel has that one", "chat-1", "alice")
        .await;
    fake.wait_for_sent(3, WAIT).await;
    fake.inject("and the other one?", "chat-1", "alice").await;
    fake.wait_for_sent(4, WAIT).await;
    let store = ilar::runtime::session_store(&config(dir.path()));
    let prompts: Vec<String> = store
        .load(&session_of(dir.path(), "fake:chat-1"))
        .unwrap()
        .events()
        .iter()
        .filter_map(|event| match event {
            ilar::session::SessionEvent::UserMessage { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(prompts.len(), 3, "{prompts:?}");
    assert!(!prompts[0].contains("PR #5"), "{prompts:?}");
    assert!(
        prompts[1].contains("<sent-meanwhile>")
            && prompts[1].contains("PR #5 has comments. Want a worker on it?")
            && prompts[1].ends_with("no, Mikhel has that one"),
        "{}",
        prompts[1]
    );
    assert!(!prompts[2].contains("PR #5"), "{}", prompts[2]);
    gateway.cancel();
}

/// A finished job's notification often needs no words: the model
/// already said what there was to say. That silence is not a failure
/// to report to the chat.
#[tokio::test]
async fn a_follow_up_with_nothing_to_say_stays_quiet() {
    let dir = tempfile::tempdir().unwrap();
    let silent = vec![ProviderEvent::TurnComplete {
        stop_reason: StopReason::EndTurn,
        usage: Usage::default(),
    }];
    let (gateway, fake) = gateway(
        dir.path(),
        vec![delegates("look around"), says("ok"), says("ok"), silent],
    );
    fake.inject("survey the place", "chat-1", "alice").await;
    fake.wait_for_sent(1, WAIT).await;
    // The follow-up has run once its notification is in the log; the
    // reply it would have caused goes out right after.
    let store = ilar::runtime::session_store(&config(dir.path()));
    let session = session_of(dir.path(), "fake:chat-1");
    let notified = || {
        let events = store.load(&session).unwrap();
        let prompts = events
            .events()
            .iter()
            .filter(|event| matches!(event, ilar::session::SessionEvent::UserMessage { .. }));
        prompts.count() >= 2
    };
    let deadline = tokio::time::Instant::now() + WAIT;
    while !notified() {
        assert!(tokio::time::Instant::now() < deadline, "no follow-up ran");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let texts: Vec<String> = fake.sent().into_iter().map(|m| m.text).collect();
    assert_eq!(texts, ["ok"], "{texts:?}");
    gateway.cancel();
}

#[tokio::test]
async fn a_scheduled_turn_refuses_an_ungranted_secret_rather_than_asking_the_chat() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("state")).unwrap();
    ilar::secrets::SecretStore::open(&dir.path().join("state"))
        .set("GITHUB_TOKEN", "gh, read-only", "not-a-real-token")
        .unwrap();
    let settings = GatewayConfig {
        scheduler_tick_secs: 1,
        announce: false,
        ..GatewayConfig::default()
    };
    // The chat asks for a reminder; the reminder's turn reaches for a
    // secret nobody granted it.
    let (gateway, fake) = gateway_with(
        dir.path(),
        vec![
            schedules_once(1, "check the PRs"),
            says("will do"),
            calls(
                "bash",
                serde_json::json!({"command": "gh pr list", "secrets": ["GITHUB_TOKEN"]}),
            ),
            says("(not for the chat)"),
        ],
        settings,
    );
    fake.inject("remind me", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(1, WAIT).await;
    assert_eq!(
        sent.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
        ["will do"],
        "{sent:?}"
    );
    // The scheduled turn is told how to grant it, headless, the way
    // docs/secrets.md says — and the chat is asked nothing.
    let refused = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let background = RouteStore::open(dir.path().join("state/gateway/routes.json"))
                .unwrap()
                .snapshot()
                .background;
            if let Some(session_id) = background.values().next()
                && has_tool_result_in(dir.path(), session_id, |content, is_error| {
                    is_error && content.contains("ilar secret grant GITHUB_TOKEN --tool bash")
                })
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap_or(false);
    assert!(refused, "the scheduled turn was never refused headlessly");
    assert_eq!(fake.sent().len(), 1, "{:?}", fake.sent());
    gateway.cancel();
}

#[tokio::test]
async fn attachments_reach_the_model_and_files_go_back_out_by_path() {
    let dir = tempfile::tempdir().unwrap();
    let picture = dir.path().join("picture.png");
    let png = ilar::image::encode_png(4, 4, &[0; 64]).unwrap();
    std::fs::write(&picture, &png).unwrap();
    // A PNG cut short: providers refuse it, so it must not reach the turn.
    let broken = dir.path().join("broken.png");
    std::fs::write(&broken, &png[..png.len() - 20]).unwrap();
    let report = dir.path().join("report.txt");
    std::fs::write(&report, "quarterly numbers").unwrap();
    std::fs::create_dir_all(dir.path().join("workspace")).unwrap();
    std::fs::write(dir.path().join("workspace/out.txt"), "here you go").unwrap();
    let (gateway, fake) = gateway(
        dir.path(),
        vec![
            says("got them"),
            calls(
                "message",
                serde_json::json!({"text": "the file", "media": ["out.txt"]}),
            ),
            says("(sent)"),
            calls(
                "message",
                serde_json::json!({"text": "oops", "media": ["missing.bin"]}),
            ),
            says("no such file"),
        ],
    );
    // In: an image becomes a picture on the turn, a file a line naming it.
    fake.inject_with_media(
        "look at these",
        "chat-1",
        vec![picture.clone(), broken.clone(), report.clone()],
    )
    .await;
    fake.wait_for_sent(1, WAIT).await;
    let routes = RouteStore::open(dir.path().join("state/gateway/routes.json"))
        .unwrap()
        .snapshot();
    let session_id = routes.session_for("fake:chat-1").unwrap().to_string();
    let store = ilar::runtime::session_store(&config(dir.path()));
    let reader = store.load(&session_id).unwrap();
    let user = reader
        .events()
        .iter()
        .find_map(|event| match event {
            ilar::session::SessionEvent::UserMessage { text, images, .. } => {
                Some((text.clone(), images.len()))
            }
            _ => None,
        })
        .expect("the user message");
    assert_eq!(user.1, 1, "{user:?}");
    assert!(user.0.contains("look at these"), "{}", user.0);
    assert!(
        user.0
            .contains(&format!("file attached: {}", report.display())),
        "{}",
        user.0
    );
    assert!(
        user.0.contains(&format!("also at {}", picture.display())),
        "{}",
        user.0
    );
    assert!(
        user.0.contains(&format!(
            "image not attached: {}, {} bytes — the PNG does not decode",
            broken.display(),
            png.len() - 20
        )),
        "{}",
        user.0
    );
    // Out: a relative path resolves against the workspace and goes out absolute.
    fake.inject("send me the file", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, WAIT).await;
    assert_eq!(sent[1].text, "the file");
    assert_eq!(sent[1].media, vec![dir.path().join("workspace/out.txt")]);
    // A file that is not there is refused, and the model says so.
    fake.inject("and the other", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(3, WAIT).await;
    assert_eq!(sent[2].text, "no such file");
    assert!(has_tool_result(
        dir.path(),
        "fake:chat-1",
        |content, is_error| { is_error && content.contains("no file at") }
    ));
    gateway.cancel();
}

#[tokio::test]
async fn a_channel_that_dies_is_started_again() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let settings = GatewayConfig {
        workspace: Some(dir.path().join("workspace")),
        ..GatewayConfig::default()
    };
    let resolver = Arc::new(FixedProviderResolver::new(Arc::new(MockProvider::new(
        vec![says("back")],
    ))));
    let fake = FakeChannel::new("fake");
    fake.fail_next_runs(1);
    let gateway = Gateway::new(config, settings, resolver, vec![fake.clone()]).unwrap();
    tokio::spawn(gateway.clone().run());
    // The first run dies at once; the restart comes after a pause, and
    // a message injected meanwhile is delivered by the second run.
    fake.inject("anyone there?", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(1, Duration::from_secs(20)).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].text, "back");
    assert!(fake.runs() >= 2, "{}", fake.runs());
    gateway.cancel();
}

#[tokio::test]
async fn a_soul_file_speaks_for_the_assistant_before_the_coding_instructions() {
    let dir = tempfile::tempdir().unwrap();
    // The terminal agent's configuration: not the assistant's.
    std::fs::create_dir_all(dir.path().join("config/skills/deploy")).unwrap();
    std::fs::write(
        dir.path().join("config/AGENTS.md"),
        "Be terse and commit often.\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("config/skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Deploys to production\n---\nrun the deploy script\n",
    )
    .unwrap();
    // The assistant's home: its own SOUL.md and skills.
    let home = dir.path().join("state/gateway");
    std::fs::create_dir_all(home.join("skills/greet")).unwrap();
    std::fs::write(
        home.join("SOUL.md"),
        "You are Sprocket, warm and a little dry.\n",
    )
    .unwrap();
    std::fs::write(
        home.join("skills/greet/SKILL.md"),
        "---\nname: greet\ndescription: Greets people warmly\n---\nsay hello\n",
    )
    .unwrap();
    let (gateway, fake) = gateway(dir.path(), vec![says("hi")]);
    fake.inject("hello", "chat-1", "alice").await;
    fake.wait_for_sent(1, WAIT).await;
    let prompt = gateway.system_prompt("fake:chat-1").unwrap();
    assert!(prompt.contains("You are Sprocket"), "{prompt}");
    assert!(prompt.contains("(from SOUL.md)"), "{prompt}");
    assert!(prompt.contains("Greets people warmly"), "{prompt}");
    assert!(!prompt.contains("commit often"), "{prompt}");
    assert!(!prompt.contains("Deploys to production"), "{prompt}");
    // It is told where it is, and lists only its own skills.
    assert!(prompt.contains("# Where you are"), "{prompt}");
    assert!(prompt.contains("ilar-gateway notify"), "{prompt}");
    assert!(
        prompt.contains(&dir.path().join("state/gateway").display().to_string()),
        "{prompt}"
    );
    assert!(!prompt.contains("worktree-isolation"), "{prompt}");
    gateway.cancel();
}

#[tokio::test]
async fn slash_new_starts_a_fresh_session_and_slash_model_lists_and_switches() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, fake) = gateway(dir.path(), vec![says("one"), says("two"), says("three")]);
    let routes_path = dir.path().join("state/gateway/routes.json");
    let session_of = |key: &str| {
        RouteStore::open(routes_path.clone())
            .unwrap()
            .snapshot()
            .session_for(key)
            .map(str::to_string)
    };

    fake.inject("hi", "chat-1", "alice").await;
    fake.wait_for_sent(1, WAIT).await;
    let first = session_of("fake:chat-1").expect("a session");

    fake.inject("/new", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, WAIT).await;
    assert!(
        sent[1]
            .text
            .starts_with("Started a fresh chat on zai/glm-4.7."),
        "{sent:?}"
    );
    assert_eq!(session_of("fake:chat-1"), None);
    fake.inject("hi again", "chat-1", "alice").await;
    fake.wait_for_sent(3, WAIT).await;
    let second = session_of("fake:chat-1").expect("a new session");
    assert_ne!(first, second);

    fake.inject("/model", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(4, WAIT).await;
    assert!(
        sent[3]
            .text
            .starts_with("Current: zai/glm-4.7\nDefault for new chats: zai/glm-4.7\n"),
        "{sent:?}"
    );
    assert!(sent[3].text.contains("zai: "), "{}", sent[3].text);
    assert!(sent[3].text.contains("glm-4.5"), "{}", sent[3].text);

    fake.inject("/model nope/none", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(5, WAIT).await;
    assert!(
        sent[4].text == "No model nope/none. /model lists them.",
        "{}",
        sent[4].text
    );

    fake.inject("/model zai/glm-4.5", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(6, WAIT).await;
    assert_eq!(sent[5].text, "Switched to zai/glm-4.5.");
    fake.inject("and now?", "chat-1", "alice").await;
    fake.wait_for_sent(7, WAIT).await;
    let store = ilar::runtime::session_store(&config(dir.path()));
    let reader = store.load(&second).unwrap();
    assert_eq!(reader.effective_model(), "zai/glm-4.5");
    let on_new_model = reader.events().iter().any(|event| {
        matches!(event, ilar::session::SessionEvent::AssistantMessage { model, .. } if model == "zai/glm-4.5")
    });
    assert!(on_new_model);

    fake.inject("/help", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(8, WAIT).await;
    assert!(sent[7].text.contains("/new"), "{}", sent[7].text);
    gateway.cancel();
}

#[tokio::test]
async fn subagent_models_are_saved_for_this_chat_only() {
    let dir = tempfile::tempdir().unwrap();
    let quiet = GatewayConfig {
        announce: false,
        ..GatewayConfig::default()
    };
    let (gateway, fake) = gateway_with(dir.path(), vec![], quiet.clone());
    fake.inject(
        "/subagent_models zai/glm-4.5 zai/glm-4.7",
        "chat-1",
        "alice",
    )
    .await;
    let sent = fake.wait_for_sent(1, WAIT).await;
    assert_eq!(sent[0].text, "Subagent models: zai/glm-4.5, zai/glm-4.7.");

    fake.inject("/subagent_models zai/glm-4.5 nope/none", "chat-1", "alice")
        .await;
    let sent = fake.wait_for_sent(2, WAIT).await;
    assert!(sent[1].text.contains("No model nope/none"), "{sent:?}");
    gateway.cancel();

    let (gateway, fake) = gateway_with(dir.path(), vec![], quiet);
    fake.inject("/subagent_models", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(1, WAIT).await;
    assert!(
        sent[0]
            .text
            .starts_with("Subagent models: zai/glm-4.5, zai/glm-4.7.")
    );
    fake.inject("/subagent_models", "chat-2", "alice").await;
    let sent = fake.wait_for_sent(2, WAIT).await;
    assert!(
        sent[1]
            .text
            .starts_with("Subagent models: the parent model only.")
    );
    fake.inject("/subagent_models --none", "chat-1", "alice")
        .await;
    let sent = fake.wait_for_sent(3, WAIT).await;
    assert_eq!(sent[2].text, "Subagent models: none.");
    fake.inject("/subagent_models --parent", "chat-1", "alice")
        .await;
    let sent = fake.wait_for_sent(4, WAIT).await;
    assert_eq!(sent[3].text, "Subagent models: the parent model only.");
    gateway.cancel();
}

#[tokio::test]
async fn subagent_models_change_after_the_running_turn() {
    struct HeldProvider {
        started: Arc<tokio::sync::Notify>,
        finish: Arc<tokio::sync::Notify>,
    }

    impl ilar::provider::Provider for HeldProvider {
        fn stream(
            &self,
            _: ilar::provider::Request,
        ) -> anyhow::Result<ilar::provider::EventStream> {
            let started = self.started.clone();
            let finish = self.finish.clone();
            use futures::StreamExt;
            Ok(Box::pin(
                futures::stream::once(async move {
                    started.notify_one();
                    finish.notified().await;
                    futures::stream::iter(says("done"))
                })
                .flatten(),
            ))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    let resolver = Arc::new(FixedProviderResolver::new(Arc::new(HeldProvider {
        started: started.clone(),
        finish: finish.clone(),
    })));
    let fake = FakeChannel::new("fake");
    let gateway = Gateway::new(
        config(dir.path()),
        GatewayConfig {
            announce: false,
            status: false,
            ..GatewayConfig::default()
        },
        resolver,
        vec![fake.clone()],
    )
    .unwrap();
    tokio::spawn(gateway.clone().run());

    fake.inject("hi", "chat-1", "alice").await;
    tokio::time::timeout(WAIT, started.notified())
        .await
        .unwrap();
    fake.inject("/subagent_models --none", "chat-1", "alice")
        .await;
    let sent = fake.wait_for_sent(1, WAIT).await;
    assert!(sent[0].text.contains("when this turn ends"), "{sent:?}");
    fake.inject("/subagent_models", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, WAIT).await;
    assert!(
        sent[1]
            .text
            .starts_with("Subagent models: the parent model only.")
    );

    finish.notify_one();
    assert_eq!(fake.wait_for_sent(3, WAIT).await[2].text, "done");
    fake.inject("/subagent_models", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(4, WAIT).await;
    assert!(sent[3].text.starts_with("Subagent models: none."));
    gateway.cancel();
}

/// The console reads the chat's session, and a restart does not lose
/// it: the routes still name it. `/cost` used to say "No session open
/// for this chat yet" after every `/restart` or deploy.
#[tokio::test]
async fn the_console_reads_the_session_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (before, fake) = gateway(dir.path(), vec![says_costing("one", 1200, 30)]);
    fake.inject("hi", "chat-1", "alice").await;
    fake.wait_for_sent(1, WAIT).await;
    let session = session_of(dir.path(), "fake:chat-1");
    before.cancel();

    let (after, fake) = gateway(dir.path(), vec![]);
    fake.inject("/cost", "chat-1", "alice").await;
    fake.inject("/status", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, WAIT).await;
    assert!(!sent[0].text.contains("No session"), "{}", sent[0].text);
    assert!(
        sent[0].text.contains("1,200") || sent[0].text.contains("1200"),
        "{}",
        sent[0].text
    );
    // And the id, for `ilar --view` on the chat.
    assert!(sent[1].text.contains(&session), "{}", sent[1].text);
    // A chat that never spoke still has nothing to show.
    fake.inject("/cost", "chat-2", "bob").await;
    let sent = fake.wait_for_sent(3, WAIT).await;
    assert!(sent[2].text.contains("No session"), "{}", sent[2].text);
    after.cancel();
}

#[tokio::test]
async fn a_model_switch_outlives_a_restart_and_save_sets_the_default() {
    let dir = tempfile::tempdir().unwrap();
    let quiet = GatewayConfig {
        announce: false,
        ..GatewayConfig::default()
    };
    let (gateway, fake) = gateway_with(dir.path(), vec![says("one")], quiet.clone());
    fake.inject("hi", "chat-1", "alice").await;
    fake.wait_for_sent(1, WAIT).await;
    fake.inject("/model zai/glm-4.5", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, WAIT).await;
    assert_eq!(sent[1].text, "Switched to zai/glm-4.5.");
    gateway.cancel();

    // Started again on the same home, the chat is still on it.
    let (gateway, fake) = gateway_with(dir.path(), vec![says("two")], quiet.clone());
    fake.inject("/model", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(1, WAIT).await;
    assert!(
        sent[0]
            .text
            .starts_with("Current: zai/glm-4.5\nDefault for new chats: zai/glm-4.7\n"),
        "{}",
        sent[0].text
    );
    // Saved, it is what a fresh chat starts on.
    fake.inject("/model zai/glm-4.5 --save", "chat-1", "alice")
        .await;
    let sent = fake.wait_for_sent(2, WAIT).await;
    assert_eq!(
        sent[1].text,
        "Switched to zai/glm-4.5. It is the default for new chats now."
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("state/gateway/model")).unwrap(),
        "zai/glm-4.5\n"
    );
    fake.inject("/new", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(3, WAIT).await;
    assert!(
        sent[2]
            .text
            .starts_with("Started a fresh chat on zai/glm-4.5."),
        "{}",
        sent[2].text
    );
    fake.inject("hello", "chat-1", "alice").await;
    fake.wait_for_sent(4, WAIT).await;
    fake.inject("/model", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(5, WAIT).await;
    assert!(
        sent[4].text.starts_with("Current: zai/glm-4.5\n"),
        "{}",
        sent[4].text
    );
    // `/model --save` alone saves what the chat is on.
    fake.inject("/model zai/glm-4.7", "chat-1", "alice").await;
    fake.wait_for_sent(6, WAIT).await;
    fake.inject("/model --save", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(7, WAIT).await;
    assert_eq!(
        sent[6].text,
        "zai/glm-4.7 is the default for new chats now."
    );
    gateway.cancel();
}

#[tokio::test]
async fn a_message_during_a_turn_steers_it_and_one_reply_covers_both() {
    use ilar_gateway::channel::Seen;
    let dir = tempfile::tempdir().unwrap();
    let settings = GatewayConfig {
        status_interval_secs: 0,
        announce: false,
        ..GatewayConfig::default()
    };
    let (gateway, fake) = gateway_with(
        dir.path(),
        // The steer lands after the first tool; the second gives the
        // status line time to show it before the reply takes it down.
        vec![
            calls("bash", serde_json::json!({"command": "sleep 1"})),
            calls("bash", serde_json::json!({"command": "sleep 1"})),
            says("done, and noted"),
        ],
        settings,
    );
    fake.inject("run something slow", "chat-1", "alice").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    fake.inject("also this", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(1, Duration::from_secs(15)).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].text, "done, and noted");
    // No second turn follows: the steer was read inside the first.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(fake.sent().len(), 1, "{:?}", fake.sent());
    let seen = fake.seen();
    assert!(
        seen.iter()
            .any(|s| matches!(s, Seen::StatusEdited(line) if line == "steered: also this")),
        "{seen:?}"
    );
    let routes = RouteStore::open(dir.path().join("state/gateway/routes.json"))
        .unwrap()
        .snapshot();
    let session_id = routes.session_for("fake:chat-1").unwrap().to_string();
    let store = ilar::runtime::session_store(&config(dir.path()));
    let texts: Vec<String> = store
        .load(&session_id)
        .unwrap()
        .events()
        .iter()
        .filter_map(|event| match event {
            ilar::session::SessionEvent::UserMessage { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    // The turn's prompt arrives stamped with the time it arrived; a
    // steer rides into the turn already running and carries none.
    let stamped = texts[0]
        .strip_prefix("<now>")
        .and_then(|rest| rest.split_once("</now>\n\n"))
        .unwrap_or_else(|| panic!("the turn is stamped: {texts:?}"));
    assert_eq!(stamped.1, "run something slow", "{texts:?}");
    assert_eq!(texts[1], "also this", "{texts:?}");
    assert_eq!(texts.len(), 2, "{texts:?}");
    gateway.cancel();
}

#[tokio::test]
async fn a_message_posted_mid_turn_leaves_the_status_line_standing() {
    use ilar_gateway::channel::Seen;
    let dir = tempfile::tempdir().unwrap();
    let settings = GatewayConfig {
        status_interval_secs: 0,
        announce: false,
        ..GatewayConfig::default()
    };
    let (gateway, fake) = gateway_with(
        dir.path(),
        vec![
            calls("bash", serde_json::json!({"command": "sleep 4"})),
            says("done"),
        ],
        settings,
    );
    fake.inject("run something slow", "chat-1", "alice").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    // A command's reply — like a 🔑 grant ask or a cron job's message
    // — goes out while the turn runs. The line is not its to take
    // down: the person is still waiting for the turn's own answer.
    fake.inject("/help", "chat-1", "alice").await;
    fake.wait_for_sent(1, WAIT).await;
    let seen = fake.seen();
    assert!(
        seen.iter().any(|s| matches!(s, Seen::StatusPosted(_))),
        "{seen:?}"
    );
    assert!(!seen.contains(&Seen::StatusCleared), "{seen:?}");
    // The turn's own reply takes it down, once.
    let sent = fake.wait_for_sent(2, Duration::from_secs(15)).await;
    assert_eq!(sent[1].text, "done", "{sent:?}");
    let seen = fake.seen();
    assert_eq!(
        seen.iter().filter(|s| **s == Seen::StatusCleared).count(),
        1,
        "{seen:?}"
    );
    gateway.cancel();
}

#[tokio::test]
async fn a_steer_with_no_status_line_is_acknowledged() {
    let dir = tempfile::tempdir().unwrap();
    // No status line to show "steered: …" on: a folded-in correction
    // would otherwise look exactly like a dropped message.
    let settings = GatewayConfig {
        status: false,
        announce: false,
        ..GatewayConfig::default()
    };
    let (gateway, fake) = gateway_with(
        dir.path(),
        vec![
            // Long enough that a loaded machine still lands the steer
            // inside the running turn.
            calls("bash", serde_json::json!({"command": "sleep 4"})),
            says("done, and noted"),
        ],
        settings,
    );
    fake.inject("run something slow", "chat-1", "alice").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    fake.inject("also this", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, Duration::from_secs(15)).await;
    let texts: Vec<&str> = sent.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(
        texts,
        [ilar_gateway::gateway::STEER_ACK, "done, and noted"],
        "{sent:?}"
    );
    gateway.cancel();
}

#[tokio::test]
async fn slash_compact_replaces_the_conversation_with_a_handover() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, fake) = gateway(
        dir.path(),
        vec![says("one"), says("HANDOVER: we said hello"), says("two")],
    );
    fake.inject("/compact", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(1, WAIT).await;
    assert_eq!(sent[0].text, "Nothing to compact yet.");

    fake.inject("hi", "chat-1", "alice").await;
    fake.wait_for_sent(2, WAIT).await;
    fake.inject("/compact", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(3, WAIT).await;
    assert!(
        sent[2]
            .text
            .starts_with("Compacted. The conversation is now one handover of"),
        "{}",
        sent[2].text
    );
    let routes = RouteStore::open(dir.path().join("state/gateway/routes.json"))
        .unwrap()
        .snapshot();
    let session_id = routes.session_for("fake:chat-1").unwrap().to_string();
    let store = ilar::runtime::session_store(&config(dir.path()));
    let compacted = store
        .load(&session_id)
        .unwrap()
        .events()
        .iter()
        .any(|event| {
            matches!(event, ilar::session::SessionEvent::Compaction { summary, .. } if summary.contains("HANDOVER"))
        });
    assert!(compacted);
    let daily = std::fs::read_dir(dir.path().join("state/gateway/memory/daily"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let note = std::fs::read_to_string(daily).unwrap();
    assert!(note.contains("handover in fake:chat-1"), "{note}");
    // The chat goes on from the handover.
    fake.inject("and now?", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(4, WAIT).await;
    assert_eq!(sent[3].text, "two");
    gateway.cancel();
}

#[tokio::test]
async fn slash_abort_ends_the_turn_and_the_waiting_message_runs_after() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, fake) = gateway(
        dir.path(),
        vec![
            calls("bash", serde_json::json!({"command": "sleep 20"})),
            says("after the abort"),
        ],
    );
    fake.inject("/abort", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(1, WAIT).await;
    assert_eq!(sent[0].text, "Nothing is running.");

    fake.inject("run something slow", "chat-1", "alice").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    fake.inject("also this", "chat-1", "alice").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    fake.inject("/abort", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(4, Duration::from_secs(15)).await;
    let texts: Vec<&str> = sent.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(
        texts,
        [
            "Nothing is running.",
            "Aborting the running turn.",
            ilar_gateway::gateway::ABORTED_REPLY,
            "after the abort",
        ],
        "{sent:?}"
    );
    gateway.cancel();
}

#[tokio::test]
async fn slash_unlock_answers_with_a_usage_line_and_takes_the_password_back() {
    use ilar_gateway::channel::Seen;
    let dir = tempfile::tempdir().unwrap();
    let (gateway, fake) = gateway(dir.path(), vec![]);
    // Alone: the usage line, not a refusal with the whole help on it.
    fake.inject("/unlock", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(1, WAIT).await;
    assert_eq!(sent[0].text, ilar_gateway::commands::UNLOCK_USAGE);
    assert!(!sent[0].text.contains("/compact"), "{}", sent[0].text);

    fake.inject("/unlock open sesame", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, WAIT).await;
    // The store is not sealed here; the password is in the chat either
    // way, and the channel took the message back out.
    assert!(
        sent[1].text.starts_with("The secret store is not sealed"),
        "{}",
        sent[1].text
    );
    assert!(
        sent[1].text.contains("I deleted that message"),
        "{}",
        sent[1].text
    );
    assert!(
        fake.seen().iter().any(|s| matches!(s, Seen::Deleted(_))),
        "{:?}",
        fake.seen()
    );
    gateway.cancel();
}

/// A password does not stop being a password because the command in
/// front of it was misspelt: `/unlok hunter2` unlocks nothing, and the
/// message comes back out of the chat all the same.
#[tokio::test]
async fn a_mistyped_unlock_takes_the_password_back_out() {
    use ilar_gateway::channel::Seen;
    let dir = tempfile::tempdir().unwrap();
    let (gateway, fake) = gateway(dir.path(), vec![]);
    fake.inject("/unlok open sesame", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(1, WAIT).await;
    let reply = sent[0].text.as_str();
    assert!(reply.contains("/unlok"), "{reply}");
    assert!(reply.contains("did you mean /unlock"), "{reply}");
    // It ran nothing: the store is where it was, and the person has to
    // send it again.
    assert!(reply.contains("send it again"), "{reply}");
    // The reach that catches /unlok catches /lock and /block too, so
    // the advice is conditional: nobody is told to go audit their
    // devices for a password they never sent.
    assert!(
        reply.contains("I deleted that message, in case there was a password in it"),
        "{reply}"
    );
    assert!(
        !reply.contains("check that the password is gone"),
        "an unknown command was treated as a certain leak: {reply}"
    );
    // The guess may be wrong, and then the command list is what was
    // wanted — as for any other unknown command.
    assert!(reply.contains("/compact"), "{reply}");
    assert!(
        fake.seen().iter().any(|s| matches!(s, Seen::Deleted(_))),
        "{:?}",
        fake.seen()
    );

    // An unknown command with no password on it is an ordinary refusal
    // with the help under it, and nothing is deleted for it.
    let deletions = fake
        .seen()
        .iter()
        .filter(|s| matches!(s, Seen::Deleted(_)))
        .count();
    fake.inject("/dance all night", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, WAIT).await;
    assert!(sent[1].text.starts_with("No command /dance."), "{sent:?}");
    assert_eq!(
        fake.seen()
            .iter()
            .filter(|s| matches!(s, Seen::Deleted(_)))
            .count(),
        deletions,
        "{:?}",
        fake.seen()
    );
    gateway.cancel();
}

#[tokio::test]
async fn slash_new_stops_the_turn_it_replaces() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, fake) = gateway(
        dir.path(),
        vec![
            calls("bash", serde_json::json!({"command": "sleep 20"})),
            says("the old conversation's answer"),
        ],
    );
    fake.inject("run something slow", "chat-1", "alice").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    fake.inject("/new", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, Duration::from_secs(15)).await;
    let texts: Vec<String> = sent.iter().map(|m| m.text.clone()).collect();
    assert!(
        texts
            .iter()
            .any(|t| t == ilar_gateway::gateway::ABORTED_REPLY),
        "{texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.starts_with("Started a fresh chat")),
        "{texts:?}"
    );
    // Nothing of the old conversation lands in the fresh chat.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(fake.sent().len(), 2, "{:?}", fake.sent());
    gateway.cancel();
}

/// The guard `/new` leans on: a turn queued behind the one it
/// cancelled belongs to the conversation that was left behind, so it
/// does not run and says nothing to the chat. Without it the fresh
/// chat's first words were the old chat's answer, addressed to
/// somebody who had just started over.
#[tokio::test]
async fn a_turn_queued_behind_slash_new_never_speaks() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, fake) = gateway(
        dir.path(),
        vec![
            calls("bash", serde_json::json!({"command": "sleep 20"})),
            says("the old conversation's answer"),
            says("the queued message's answer"),
        ],
    );
    fake.inject("run something slow", "chat-1", "alice").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    // Queued behind the running turn, so it takes the seat's lock only
    // after `/new` has cancelled that conversation.
    fake.inject("and also this", "chat-1", "alice").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    fake.inject("/new", "chat-1", "alice").await;

    let sent = fake.wait_for_sent(2, Duration::from_secs(15)).await;
    let texts: Vec<String> = sent.iter().map(|m| m.text.clone()).collect();
    assert!(
        texts
            .iter()
            .any(|t| t == ilar_gateway::gateway::ABORTED_REPLY),
        "{texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.starts_with("Started a fresh chat")),
        "{texts:?}"
    );

    // And nothing else, ever: the queued turn was dropped rather than
    // run against a conversation nobody is in any more.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let texts: Vec<String> = fake.sent().iter().map(|m| m.text.clone()).collect();
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(
        !texts.iter().any(|t| t.contains("queued message")),
        "a turn from the abandoned conversation spoke: {texts:?}"
    );
    gateway.cancel();
}

#[tokio::test]
async fn a_restart_tells_the_chat_the_turn_it_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, fake) = gateway(
        dir.path(),
        vec![
            calls("bash", serde_json::json!({"command": "sleep 20"})),
            says("never got here"),
        ],
    );
    fake.inject("run something slow", "chat-1", "alice").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    gateway.cancel();
    let sent = fake.wait_for_sent(1, WAIT).await;
    assert_eq!(
        sent.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
        [ilar_gateway::gateway::RESTARTING_REPLY],
        "{sent:?}"
    );
}

/// An `/abort` that lands a second before a restart is still an
/// `/abort`. The reply used to decide by reading the gateway's own
/// shutdown flag when it came to answer, so the person who asked for
/// the turn to stop was told the gateway had stopped it and to send
/// the prompt again — the opposite of what they wanted.
///
/// A unit, not a scenario: the delivery usually wins the race against
/// the shutdown, so a timed integration test passes either way and
/// pins nothing.
#[test]
fn an_abort_just_before_a_restart_is_still_the_persons_abort() {
    use ilar_gateway::gateway::{ABORTED_REPLY, RESTARTING_REPLY, aborted_reply};

    // Nobody asked, and the gateway is going down: the prompt was
    // dropped mid-flight and nothing re-runs it.
    assert_eq!(aborted_reply(false, true), RESTARTING_REPLY);
    // Nobody asked and nothing is shutting down — an abort from
    // somewhere else, the watchdog say.
    assert_eq!(aborted_reply(false, false), ABORTED_REPLY);
    // The person asked. Both of these used to say "send that again".
    assert_eq!(aborted_reply(true, false), ABORTED_REPLY);
    assert_eq!(aborted_reply(true, true), ABORTED_REPLY);
}

/// A turn killed by the shutdown never reaches the `end` that takes
/// its own line down, so its "working…" bubble stayed in the chat —
/// still there at the next start, describing a turn that died with the
/// process. `clear_all` is the sweep the shutdown runs after the grace.
///
/// A unit, not a scenario: reproducing it end to end means waiting out
/// the fifteen-second grace before `abort_all` fires.
#[tokio::test]
async fn a_shutdown_takes_down_every_status_line_left_standing() {
    use ilar_gateway::channel::{Channel, Seen};
    use ilar_gateway::status::StatusBoard;

    let fake = FakeChannel::new("fake");
    let channels: std::collections::HashMap<String, std::sync::Arc<dyn Channel>> = [(
        "fake".to_string(),
        fake.clone() as std::sync::Arc<dyn Channel>,
    )]
    .into_iter()
    .collect();
    let board = StatusBoard::new(channels, true, Duration::from_secs(0));

    // Two seats mid-turn, each holding its own line.
    let one = board.begin("fake:chat-1", "fake", "chat-1").await;
    let two = board.begin("fake:chat-2", "fake", "chat-2").await;
    assert!(one.is_some() && two.is_some());
    assert!(board.is_up("fake:chat-1") && board.is_up("fake:chat-2"));

    // Neither turn ever calls `end`: the shutdown killed them both.
    board.clear_all().await;

    assert!(!board.is_up("fake:chat-1"), "a line was left standing");
    assert!(!board.is_up("fake:chat-2"), "a line was left standing");
    assert_eq!(
        fake.seen()
            .iter()
            .filter(|s| **s == Seen::StatusCleared)
            .count(),
        2,
        "{:?}",
        fake.seen()
    );
}

#[tokio::test]
async fn a_status_line_follows_the_turn_and_vanishes_before_the_reply() {
    use ilar_gateway::channel::Seen;
    let dir = tempfile::tempdir().unwrap();
    let settings = GatewayConfig {
        status_interval_secs: 0,
        ..GatewayConfig::default()
    };
    let (gateway, fake) = gateway_with(
        dir.path(),
        vec![
            calls("bash", serde_json::json!({"command": "echo hi"})),
            says("done"),
        ],
        settings,
    );
    fake.inject("run something", "chat-1", "alice").await;
    fake.wait_for_sent(1, WAIT).await;
    let seen = fake.seen();
    assert_eq!(
        seen.first(),
        Some(&Seen::StatusPosted("working…".into())),
        "{seen:?}"
    );
    // "calling bash…" or "running bash: echo hi": edits coalesce, and
    // on a fast machine the tool is done before the second one posts.
    assert!(
        seen.iter()
            .any(|s| matches!(s, Seen::StatusEdited(line) if line.contains("bash"))),
        "{seen:?}"
    );
    let cleared = seen
        .iter()
        .position(|s| *s == Seen::StatusCleared)
        .expect("cleared");
    let replied = seen
        .iter()
        .position(|s| *s == Seen::Sent("done".into()))
        .expect("replied");
    assert!(cleared < replied, "{seen:?}");
    assert_eq!(
        seen.iter().filter(|s| **s == Seen::StatusCleared).count(),
        1
    );
    gateway.cancel();
}

const REVIEW_PLAN: &str = "{\"memory\": [{\"file\": \"user\", \"action\": \"add\", \"text\": \
\"Likes earl grey\"}], \"notes\": [{\"kind\": \"preference\", \"title\": \"Tea\", \"summary\": \
\"prefers earl grey\"}]}";

#[tokio::test]
async fn the_review_after_an_idle_episode_keeps_what_was_worth_it() {
    let dir = tempfile::tempdir().unwrap();
    let settings = GatewayConfig {
        review: ilar_gateway::review::ReviewConfig {
            min_tool_calls: 1,
            after_idle_secs: Some(1),
            ..Default::default()
        },
        ..GatewayConfig::default()
    };
    // A turn with a tool call, then the aside answering the review.
    let (gateway, fake) = gateway_with(
        dir.path(),
        vec![
            calls("bash", serde_json::json!({"command": "true"})),
            says("done"),
            says(REVIEW_PLAN),
        ],
        settings,
    );
    fake.inject("run it", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, Duration::from_secs(20)).await;
    let texts: Vec<&str> = sent.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts[0], "done");
    assert!(
        texts[1].starts_with("💾 remembered: user: Likes earl grey"),
        "{texts:?}"
    );
    let user = std::fs::read_to_string(dir.path().join("state/gateway/memory/USER.md")).unwrap();
    assert_eq!(user, "Likes earl grey\n");
    let notes = std::fs::read_dir(dir.path().join("state/gateway/memory/notes")).unwrap();
    assert_eq!(notes.count(), 1);
    gateway.cancel();
}

#[tokio::test]
async fn a_quiet_episode_is_not_reviewed_and_approval_stages_the_plan() {
    let dir = tempfile::tempdir().unwrap();
    let settings = GatewayConfig {
        review: ilar_gateway::review::ReviewConfig {
            min_tool_calls: 1,
            after_idle_secs: Some(1),
            approval: true,
            ..Default::default()
        },
        ..GatewayConfig::default()
    };
    let (gateway, fake) = gateway_with(
        dir.path(),
        vec![
            says("just chatting"),
            calls("bash", serde_json::json!({"command": "true"})),
            says("done"),
            says(REVIEW_PLAN),
        ],
        settings,
    );
    // No tool call: nothing to review, nothing arrives.
    fake.inject("hi", "chat-1", "alice").await;
    fake.wait_for_sent(1, WAIT).await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(fake.sent().len(), 1, "{:?}", fake.sent());
    // A tool call: the review runs and, with approval on, stages.
    fake.inject("run it", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(3, Duration::from_secs(20)).await;
    assert!(
        sent[2]
            .text
            .starts_with("📝 I would remember: user: Likes earl grey"),
        "{sent:?}"
    );
    assert!(!dir.path().join("state/gateway/memory/USER.md").exists());
    fake.inject("/pending", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(4, WAIT).await;
    assert!(sent[3].text.contains("Likes earl grey"), "{sent:?}");
    // Bare, it asks which: on Telegram one tap on the menu, or on the
    // `/approve` inside the staging message, sends just the word.
    fake.inject("/approve", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(5, WAIT).await;
    assert!(sent[4].text.contains("Likes earl grey"), "{sent:?}");
    assert!(sent[4].text.contains("/approve all"), "{sent:?}");
    assert!(!dir.path().join("state/gateway/memory/USER.md").exists());
    // A mistyped id says what is staged instead of just refusing.
    fake.inject("/approve nope", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(6, WAIT).await;
    assert!(
        sent[5]
            .text
            .starts_with("Nothing pending as nope. Pending: "),
        "{sent:?}"
    );
    fake.inject("/approve all", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(7, WAIT).await;
    assert!(
        sent[6]
            .text
            .starts_with("💾 remembered: user: Likes earl grey"),
        "{sent:?}"
    );
    let user = std::fs::read_to_string(dir.path().join("state/gateway/memory/USER.md")).unwrap();
    assert_eq!(user, "Likes earl grey\n");
    fake.inject("/pending", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(8, WAIT).await;
    assert_eq!(sent[7].text, "Nothing pending.");
    fake.inject("/reject all", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(9, WAIT).await;
    assert_eq!(sent[8].text, "Nothing pending.");
    gateway.cancel();
}

/// A room is not the person's console: what the review wants to
/// remember about them, a restart of every chat, the default model for
/// every chat and the master password all reach past the room, and any
/// allowlisted member of it could send them.
#[tokio::test]
async fn a_room_cannot_reach_past_itself() {
    let dir = tempfile::tempdir().unwrap();
    let settings = GatewayConfig {
        announce: false,
        ..GatewayConfig::default()
    };
    let (gateway, fake) = gateway_with(dir.path(), vec![], settings);
    let reached = [
        "/pending",
        "/approve all",
        "/reject all",
        "/restart",
        "/model zai/glm-4.7 --save",
        "/unlock hunter2",
        "/password hunter2",
        "/grant always",
    ];
    for (n, command) in reached.iter().enumerate() {
        fake.inject_in_group(command, "room-1", "alice").await;
        let sent = fake.wait_for_sent(n + 1, WAIT).await;
        assert!(
            sent[n].text.contains("only in a private chat with me"),
            "{command}: {sent:?}"
        );
    }
    // The room's /restart stopped nothing.
    assert!(!gateway.restart_requested());
    // Nothing that reaches past the room is offered there either.
    let offered: Vec<&str> = ilar_gateway::commands::group_menu()
        .map(|(name, _)| name)
        .collect();
    for private in [
        "pending", "approve", "reject", "restart", "unlock", "password",
    ] {
        assert!(!offered.contains(&private), "{private}: {offered:?}");
    }
    assert!(offered.contains(&"new"), "{offered:?}");
    gateway.cancel();
}

#[tokio::test]
async fn a_skill_the_assistant_writes_is_listed_next_session_and_loads_now() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, fake) = gateway(
        dir.path(),
        vec![
            calls(
                "skill_manage",
                serde_json::json!({
                    "action": "create", "name": "deploy-check",
                    "description": "Check a deploy is up",
                    "triggers": ["is it up"],
                    "body": "# Deploy check\n\n1. curl the health URL.\n2. Read the journal.",
                }),
            ),
            says("saved it"),
            calls("skill", serde_json::json!({"name": "deploy-check"})),
            says("loaded it"),
            says("fresh"),
        ],
    );
    fake.inject("remember how we check deploys", "chat-1", "alice")
        .await;
    fake.wait_for_sent(1, WAIT).await;
    let path = dir
        .path()
        .join("state/gateway/skills/deploy-check/SKILL.md");
    assert!(path.is_file(), "{}", path.display());
    // Loadable at once through the core's skill tool, and counted.
    fake.inject("use it", "chat-1", "alice").await;
    fake.wait_for_sent(2, WAIT).await;
    assert!(has_tool_result(
        dir.path(),
        "fake:chat-1",
        |content, is_error| { !is_error && content.contains("curl the health URL") }
    ));
    let ledger = ilar_gateway::skills::SkillLibrary::new(dir.path().join("state/gateway/skills"))
        .ledger()
        .unwrap();
    assert_eq!(ledger["deploy-check"].views, 1);
    // Listed in the prompt of the next session.
    assert!(
        !gateway
            .system_prompt("fake:chat-1")
            .unwrap()
            .contains("Check a deploy is up")
    );
    fake.inject("/new", "chat-1", "alice").await;
    fake.wait_for_sent(3, WAIT).await;
    fake.inject("hi", "chat-1", "alice").await;
    fake.wait_for_sent(4, WAIT).await;
    let prompt = gateway.system_prompt("fake:chat-1").unwrap();
    assert!(
        prompt.contains("deploy-check: Check a deploy is up (use when: is it up)"),
        "{prompt}"
    );
    gateway.cancel();
}

#[tokio::test]
async fn the_gateway_announces_its_stop_and_its_start_to_the_last_chat() {
    let dir = tempfile::tempdir().unwrap();
    let announcing = GatewayConfig {
        announce: true,
        ..GatewayConfig::default()
    };
    let (gateway, fake) = gateway_with(dir.path(), vec![says("hi")], announcing.clone());
    // Nothing at start: no chat has written yet.
    fake.inject("hello", "chat-1", "alice").await;
    fake.wait_for_sent(1, WAIT).await;
    gateway.cancel();
    let sent = fake.wait_for_sent(2, WAIT).await;
    let texts: Vec<&str> = sent.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["hi", "⏹ ilar-gateway stopping"], "{sent:?}");

    // The next gateway on the same home says hello to that chat.
    let (gateway, fake) = gateway_with(dir.path(), vec![], announcing);
    let sent = fake.wait_for_sent(1, WAIT).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].chat_id, "chat-1");
    assert!(
        sent[0].text.starts_with("▶ ilar-gateway 0.")
            && sent[0].text.contains("started · default model "),
        "{}",
        sent[0].text
    );
    gateway.cancel();
    fake.wait_for_sent(2, WAIT).await;

    // And keeps quiet when told to.
    let quiet = GatewayConfig {
        announce: false,
        ..GatewayConfig::default()
    };
    let (gateway, fake) = gateway_with(dir.path(), vec![], quiet);
    tokio::time::sleep(Duration::from_millis(800)).await;
    gateway.cancel();
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(fake.sent().is_empty(), "{:?}", fake.sent());
}

#[tokio::test]
async fn the_preview_shows_the_whole_request_a_chat_would_get() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, _fake) = gateway(dir.path(), vec![]);
    let text = gateway.preview(true).unwrap();
    assert!(text.starts_with("model: zai/glm-4.7\n"), "{text}");
    assert!(text.contains("# Where you are"), "{text}");
    assert!(text.contains("\n--- message\n"), "{text}");
    assert!(text.contains("on fake"), "{text}");
    for tool in ["memory", "memory_search", "cron", "skill_manage", "read"] {
        assert!(text.contains(&format!("\n--- {tool}\n")), "{tool}: {text}");
    }
    // Nothing opened: no seat, no session.
    assert!(gateway.system_prompt("fake:chat").is_none());
    let store = ilar::runtime::session_store(&config(dir.path()));
    assert!(store.list().is_empty());
    gateway.cancel();
}

#[tokio::test]
async fn delta_chat_profile_tool_requires_opt_in_private_chat_and_tool_policy() {
    use ilar_gateway::deltachat::{DeltaChat, DeltaChatConfig};

    let dir = tempfile::tempdir().unwrap();
    for (opt_in, allowed, denied, visible) in [
        (true, true, false, true),
        (false, true, false, false),
        (true, false, false, false),
        (true, true, true, false),
    ] {
        let cfg = config(dir.path());
        let mut settings = GatewayConfig::default();
        if denied {
            settings.tools.deny.push("deltachat_profile".into());
        }
        let channel = DeltaChat::new(
            DeltaChatConfig {
                allow_profile_updates: opt_in,
                allow_from: allowed
                    .then(|| "owner@example.org".into())
                    .into_iter()
                    .collect(),
                allow_anyone: !allowed,
                ..Default::default()
            },
            &settings.home(&cfg),
        );
        let resolver = Arc::new(FixedProviderResolver::new(Arc::new(MockProvider::new(
            vec![],
        ))));
        let gateway = Gateway::new(cfg, settings, resolver, vec![channel]).unwrap();
        let has_tool = |private| {
            gateway
                .preview(private)
                .unwrap()
                .contains("\n--- deltachat_profile\n")
        };
        assert_eq!(has_tool(true), visible);
        assert!(!has_tool(false));
    }
}

#[tokio::test]
async fn the_weekly_review_is_a_job_the_gateway_owns_and_speaks_to_the_last_chat() {
    let dir = tempfile::tempdir().unwrap();
    let settings = GatewayConfig {
        scheduler_tick_secs: 1,
        weekly: ilar_gateway::weekly::WeeklyConfig {
            // Every second, so the test sees it fire.
            cron: "* * * * * *".into(),
            ..Default::default()
        },
        ..GatewayConfig::default()
    };
    let (gateway, fake) = gateway_with(
        dir.path(),
        vec![
            says("hi"),
            messages("weekly: nothing needed changing", None),
            says("(the job's final text)"),
        ],
        settings,
    );
    // Nobody has written yet: the job is scheduled but skipped.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let jobs = ilar_gateway::cron::CronStore::open(dir.path().join("state/gateway/cron.json"))
        .unwrap()
        .list();
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    assert_eq!(jobs[0].id, "weekly");
    assert_eq!(jobs[0].target, "last");
    assert!(fake.sent().is_empty());
    // Once a chat has written, the job speaks to it through the tool.
    fake.inject("hello", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, Duration::from_secs(15)).await;
    let texts: Vec<&str> = sent.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(
        &texts[..2],
        ["hi", "weekly: nothing needed changing"],
        "{sent:?}"
    );
    assert!(gateway.tool_names("cron:weekly").is_some());
    gateway.cancel();
}

#[tokio::test]
async fn a_room_has_no_memory_and_the_weekly_review_keeps_out_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let settings = GatewayConfig {
        scheduler_tick_secs: 1,
        weekly: ilar_gateway::weekly::WeeklyConfig {
            // Every second, so the test sees whether it fires.
            cron: "* * * * * *".into(),
            ..Default::default()
        },
        ..GatewayConfig::default()
    };
    let (gateway, fake) = gateway_with(
        dir.path(),
        vec![
            says("hello all"),
            messages("what I changed in the person's memory", None),
        ],
        settings,
    );
    fake.inject_in_group("hi bot", "room-1", "alice").await;
    let sent = fake.wait_for_sent(1, WAIT).await;
    assert_eq!(sent[0].text, "hello all");
    // No way to read or write the person's memory from a room.
    let names = gateway.tool_names("fake:room-1").expect("a seat");
    for gone in ["memory", "memory_search", "memory_get"] {
        assert!(!names.contains(&gone), "{gone} survived: {names:?}");
    }
    assert!(names.contains(&"message"), "{names:?}");
    // The room is the only chat that has written, so the weekly review
    // — which reads that memory aloud — does not run at all.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(fake.sent().len(), 1, "{:?}", fake.sent());
    assert!(gateway.tool_names("cron:weekly").is_none());
    gateway.cancel();
}

#[tokio::test]
async fn safe_mode_hides_the_unsafe_tools_from_the_chat_and_its_agents() {
    let dir = tempfile::tempdir().unwrap();
    let settings = GatewayConfig {
        tools: ilar_gateway::policy::ToolPolicy {
            safe_mode: true,
            deny: vec!["task".into()],
            ..Default::default()
        },
        ..GatewayConfig::default()
    };
    let (gateway, fake) = gateway_with(dir.path(), vec![says("hello")], settings);
    fake.inject("hi", "chat-1", "alice").await;
    fake.wait_for_sent(1, WAIT).await;
    let names = gateway.tool_names("fake:chat-1").expect("a seat");
    for gone in ["bash", "edit", "write", "task"] {
        assert!(!names.contains(&gone), "{gone} survived: {names:?}");
    }
    for kept in ["read", "grep", "message"] {
        assert!(names.contains(&kept), "{kept} missing: {names:?}");
    }
    // A subagent the chat spawns is under the same policy: the mutable
    // agent's definition was narrowed before the spawner was built.
    let agents = gateway.agent_tools("fake:chat-1").expect("a seat");
    let (_, build) = agents
        .iter()
        .find(|(name, _)| name == "build")
        .expect("the build agent");
    let build = build.as_ref().expect("narrowed to a list");
    assert!(!build.iter().any(|t| t == "bash"), "{build:?}");
    assert!(build.iter().any(|t| t == "read"), "{build:?}");
    gateway.cancel();
}

#[tokio::test]
async fn a_session_held_elsewhere_gets_the_busy_reply() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, fake) = gateway(dir.path(), vec![says("first"), says("never")]);

    fake.inject("hi", "chat-1", "alice").await;
    fake.wait_for_sent(1, WAIT).await;
    let routes = RouteStore::open(dir.path().join("state/gateway/routes.json"))
        .unwrap()
        .snapshot();
    let session_id = routes.session_for("fake:chat-1").unwrap().to_string();
    let store = ilar::runtime::session_store(&config(dir.path()));
    let _held = store
        .acquire_writer(&session_id)
        .expect("the lease, like a TUI would");

    fake.inject("again", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, WAIT).await;
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[1].text, BUSY_REPLY);
    gateway.cancel();
}

#[tokio::test]
async fn a_background_child_reports_back_through_the_chat() {
    let dir = tempfile::tempdir().unwrap();
    // The parent delegates and finishes; the child and the parent's
    // continuation both say "ok" (their order is a race the mock
    // cannot see); the child's completion then comes back as a
    // follow-up turn, whose answer reaches the chat.
    let (gateway, fake) = gateway(
        dir.path(),
        vec![
            delegates("look around"),
            says("ok"),
            says("ok"),
            says("follow-up delivered"),
        ],
    );

    fake.inject("survey the place", "chat-1", "alice").await;
    let sent = fake.wait_for_sent(2, WAIT).await;
    let texts: Vec<&str> = sent.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["ok", "follow-up delivered"], "{sent:?}");
    gateway.cancel();
}
