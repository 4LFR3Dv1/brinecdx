//! Native `codex-app-server` bridge to the FCD-001 cognitive session observation producer.
//!
//! Translates strictly typed runtime responses and notifications (`thread/start`,
//! `thread/resume`, `thread/fork`, `thread/started`, `thread/status/changed`,
//! `thread/settings/updated`, `turn/started`, `turn/completed`, `thread/tokenUsage/updated`,
//! `thread/closed`, `thread/archived`, `thread/deleted`) into bounded FCD-001 snapshots
//! over `AF_UNIX` `SOCK_DGRAM` when `CREACT_COGNITIVE_SOCKET` is explicitly configured.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_app_server_protocol::ClientResponsePayload;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadActiveFlag;
use codex_app_server_protocol::ThreadStatus;
use codex_app_server_protocol::ThreadTokenUsage;
use codex_app_server_protocol::TokenUsageBreakdown;
use codex_app_server_protocol::TurnStatus;
use codex_brine_runtime::cognitive::CognitiveObservationProducer;
use codex_brine_runtime::cognitive::DEFAULT_HEARTBEAT_INTERVAL;
use codex_brine_runtime::cognitive::HeartbeatGuard;
use codex_brine_runtime::cognitive::ObservedActiveFlag;
use codex_brine_runtime::cognitive::ObservedRoute;
use codex_brine_runtime::cognitive::ObservedThreadStatus;
use codex_brine_runtime::cognitive::ObservedTokenBreakdown;
use codex_brine_runtime::cognitive::ObservedTurnStatus;
use codex_brine_runtime::cognitive::ObservedUsage;
use codex_brine_runtime::cognitive::current_epoch_seconds;
use codex_brine_runtime::cognitive::valid_counter;

/// Runtime bridge connecting native `codex-app-server` lifecycle events to FCD-001 emission.
pub(crate) struct CognitiveObservationBridge {
    producer: Arc<CognitiveObservationProducer>,
    disconnected: AtomicBool,
    _heartbeat: HeartbeatGuard,
}

impl CognitiveObservationBridge {
    /// Creates an opt-in bridge when `CREACT_COGNITIVE_SOCKET` is set to an absolute socket path.
    pub(crate) fn from_env() -> Option<Arc<Self>> {
        let producer = CognitiveObservationProducer::from_env()?;
        Some(Arc::new(Self::new(producer, DEFAULT_HEARTBEAT_INTERVAL)))
    }

    pub(crate) fn new(
        producer: Arc<CognitiveObservationProducer>,
        heartbeat_interval: Duration,
    ) -> Self {
        let heartbeat = producer.spawn_heartbeat_thread(heartbeat_interval);
        Self {
            producer,
            disconnected: AtomicBool::new(false),
            _heartbeat: heartbeat,
        }
    }

    pub(crate) fn observe_client_response(&self, response: &ClientResponsePayload) {
        if self.disconnected.load(Ordering::Acquire) {
            return;
        }
        let now = current_epoch_seconds();
        match response {
            ClientResponsePayload::ThreadStart(payload) => {
                self.record_thread_snapshot(
                    &payload.thread.id,
                    &payload.thread.status,
                    &payload.model,
                    &payload.model_provider,
                    payload.reasoning_effort.as_ref().map(|e| e.as_str()),
                    now,
                );
            }
            ClientResponsePayload::ThreadResume(payload) => {
                self.record_thread_snapshot(
                    &payload.thread.id,
                    &payload.thread.status,
                    &payload.model,
                    &payload.model_provider,
                    payload.reasoning_effort.as_ref().map(|e| e.as_str()),
                    now,
                );
            }
            ClientResponsePayload::ThreadFork(payload) => {
                self.record_thread_snapshot(
                    &payload.thread.id,
                    &payload.thread.status,
                    &payload.model,
                    &payload.model_provider,
                    payload.reasoning_effort.as_ref().map(|e| e.as_str()),
                    now,
                );
            }
            _ => {}
        }
    }

    pub(crate) fn observe_server_notification(&self, notification: &ServerNotification) {
        if self.disconnected.load(Ordering::Acquire) {
            return;
        }
        let now = current_epoch_seconds();
        match notification {
            ServerNotification::ThreadStarted(payload) => {
                let thread_id = payload.thread.id.as_str();
                let status = map_thread_status(&payload.thread.status);
                let route = ObservedRoute::sanitized(
                    payload.thread.model.as_deref(),
                    Some(payload.thread.model_provider.as_str()),
                    payload.thread.reasoning_effort.as_ref().map(|e| e.as_str()),
                );
                let has_route =
                    route.model.is_some() || route.provider.is_some() || route.effort.is_some();
                let _ = self.producer.update_and_emit(now, |state, ts| {
                    let s = state.update_status(thread_id, status, ts);
                    let r = if has_route {
                        state.update_route(thread_id, route, ts)
                    } else {
                        false
                    };
                    s || r
                });
            }
            ServerNotification::ThreadStatusChanged(payload) => {
                let thread_id = payload.thread_id.as_str();
                let status = map_thread_status(&payload.status);
                let _ = self.producer.update_and_emit(now, |state, ts| {
                    state.update_status(thread_id, status, ts)
                });
            }
            ServerNotification::ThreadSettingsUpdated(payload) => {
                let thread_id = payload.thread_id.as_str();
                let route = ObservedRoute::sanitized(
                    Some(payload.thread_settings.model.as_str()),
                    Some(payload.thread_settings.model_provider.as_str()),
                    payload
                        .thread_settings
                        .effort
                        .as_ref()
                        .map(|e| e.as_str()),
                );
                let _ = self.producer.update_and_emit(now, |state, ts| {
                    state.update_route(thread_id, route, ts)
                });
            }
            ServerNotification::TurnStarted(payload) => {
                let thread_id = payload.thread_id.as_str();
                let turn_id = payload.turn.id.as_str();
                let status = map_turn_status(&payload.turn.status);
                let _ = self.producer.update_and_emit(now, |state, ts| {
                    state.update_turn(thread_id, turn_id, status, ts)
                });
            }
            ServerNotification::TurnCompleted(payload) => {
                let thread_id = payload.thread_id.as_str();
                let turn_id = payload.turn.id.as_str();
                let status = map_turn_status(&payload.turn.status);
                let _ = self.producer.update_and_emit(now, |state, ts| {
                    state.update_turn(thread_id, turn_id, status, ts)
                });
            }
            ServerNotification::ThreadTokenUsageUpdated(payload) => {
                if let Some(usage) = map_usage(&payload.turn_id, &payload.token_usage) {
                    let thread_id = payload.thread_id.as_str();
                    let _ = self.producer.update_and_emit(now, |state, ts| {
                        state.update_usage(thread_id, usage, ts)
                    });
                }
            }
            ServerNotification::ThreadClosed(payload) => {
                let thread_id = payload.thread_id.as_str();
                let _ = self
                    .producer
                    .update_and_emit(now, |state, _| state.remove_thread(thread_id));
            }
            ServerNotification::ThreadArchived(payload) => {
                let thread_id = payload.thread_id.as_str();
                let _ = self
                    .producer
                    .update_and_emit(now, |state, _| state.remove_thread(thread_id));
            }
            ServerNotification::ThreadDeleted(payload) => {
                let thread_id = payload.thread_id.as_str();
                let _ = self
                    .producer
                    .update_and_emit(now, |state, _| state.remove_thread(thread_id));
            }
            _ => {}
        }
    }

    pub(crate) fn shutdown(&self) {
        if !self.disconnected.swap(true, Ordering::AcqRel) {
            let _ = self.producer.disconnect();
        }
    }

    fn record_thread_snapshot(
        &self,
        thread_id: &str,
        status: &ThreadStatus,
        model: &str,
        provider: &str,
        effort: Option<&str>,
        now: f64,
    ) {
        let mapped_status = map_thread_status(status);
        let route = ObservedRoute::sanitized(Some(model), Some(provider), effort);
        let _ = self.producer.update_and_emit(now, |state, ts| {
            let r = state.update_route(thread_id, route, ts);
            let s = state.update_status(thread_id, mapped_status, ts);
            r || s
        });
    }
}

impl Drop for CognitiveObservationBridge {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn map_thread_status(status: &ThreadStatus) -> ObservedThreadStatus {
    match status {
        ThreadStatus::Idle => ObservedThreadStatus::Idle,
        ThreadStatus::NotLoaded => ObservedThreadStatus::NotLoaded,
        ThreadStatus::SystemError => ObservedThreadStatus::SystemError,
        ThreadStatus::Active { active_flags } => {
            ObservedThreadStatus::active(active_flags.iter().map(|flag| match flag {
                ThreadActiveFlag::WaitingOnApproval => ObservedActiveFlag::WaitingOnApproval,
                ThreadActiveFlag::WaitingOnUserInput => ObservedActiveFlag::WaitingOnUserInput,
            }))
        }
    }
}

fn map_turn_status(status: &TurnStatus) -> ObservedTurnStatus {
    match status {
        TurnStatus::Completed => ObservedTurnStatus::Completed,
        TurnStatus::Interrupted => ObservedTurnStatus::Interrupted,
        TurnStatus::Failed => ObservedTurnStatus::Failed,
        TurnStatus::InProgress => ObservedTurnStatus::InProgress,
    }
}

fn map_breakdown(breakdown: &TokenUsageBreakdown) -> Option<ObservedTokenBreakdown> {
    let cache_write = if breakdown.cache_write_input_tokens > 0 {
        Some(breakdown.cache_write_input_tokens)
    } else if breakdown.cache_write_input_tokens < 0 {
        return None;
    } else {
        None
    };
    ObservedTokenBreakdown::from_signed(
        breakdown.input_tokens,
        breakdown.cached_input_tokens,
        cache_write,
        breakdown.output_tokens,
        breakdown.reasoning_output_tokens,
        breakdown.total_tokens,
    )
}

fn map_usage(turn_id: &str, usage: &ThreadTokenUsage) -> Option<ObservedUsage> {
    let total = map_breakdown(&usage.total)?;
    let last = map_breakdown(&usage.last)?;
    let model_context_window = match usage.model_context_window {
        Some(w) => Some(valid_counter(w)?),
        None => None,
    };
    Some(ObservedUsage {
        turn_id: turn_id.to_owned(),
        total,
        last,
        model_context_window,
    })
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use std::io::BufRead;
    use std::io::BufReader;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixDatagram;
    use std::process::Command;
    use std::process::Stdio;

    use crate::outgoing_message::ConnectionId;
    use crate::outgoing_message::ConnectionRequestId;
    use crate::outgoing_message::OutgoingMessageSender;
    use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
    use codex_analytics::AnalyticsEventsClient;
    use codex_app_server_protocol::ApprovalsReviewer;
    use codex_app_server_protocol::AskForApproval;
    use codex_app_server_protocol::RequestId;
    use codex_app_server_protocol::SandboxPolicy;
    use codex_app_server_protocol::SessionSource;
    use codex_app_server_protocol::Thread;
    use codex_app_server_protocol::ThreadClosedNotification;
    use codex_app_server_protocol::ThreadHistoryMode;
    use codex_app_server_protocol::ThreadSettings;
    use codex_app_server_protocol::ThreadSettingsUpdatedNotification;
    use codex_app_server_protocol::ThreadStartResponse;
    use codex_app_server_protocol::ThreadStatusChangedNotification;
    use codex_app_server_protocol::ThreadTokenUsageUpdatedNotification;
    use codex_app_server_protocol::Turn;
    use codex_app_server_protocol::TurnCompletedNotification;
    use codex_app_server_protocol::TurnItemsView;
    use codex_app_server_protocol::TurnStartedNotification;
    use codex_brine_runtime::cognitive::MAX_PACKET_BYTES;
    use codex_protocol::ThreadId;
    use codex_protocol::config_types::CollaborationMode;
    use codex_protocol::config_types::ModeKind;
    use codex_protocol::config_types::MultiAgentMode;
    use codex_protocol::config_types::Settings;
    use codex_protocol::openai_models::ReasoningEffort;
    use codex_utils_absolute_path::AbsolutePathBuf;
    use serde_json::Value;
    use tokio::sync::mpsc;

    fn sample_thread(thread_id: &str, cwd: AbsolutePathBuf) -> Thread {
        Thread {
            id: thread_id.to_owned(),
            environments: None,
            extra: None,
            session_id: thread_id.to_owned(),
            forked_from_id: None,
            parent_thread_id: None,
            preview: String::new(),
            ephemeral: true,
            section: None,
            section_entered_at: None,
            project_id: None,
            history_mode: ThreadHistoryMode::default(),
            model_provider: "openai".to_owned(),
            model: Some("gpt-5.4".to_owned()),
            reasoning_effort: Some(ReasoningEffort::Medium),
            created_at: 1_700_000_000,
            updated_at: 1_700_000_000,
            recency_at: None,
            status: ThreadStatus::Idle,
            path: None,
            cwd,
            cli_version: "0.0.0-test".to_owned(),
            originator: None,
            source: SessionSource::Cli,
            can_accept_direct_input: Some(true),
            thread_source: None,
            agent_nickname: None,
            agent_role: None,
            git_info: None,
            name: None,
            daybreak_enabled: None,
            turns: Vec::new(),
        }
    }

    fn sample_settings(cwd: AbsolutePathBuf, model: &str, provider: &str) -> ThreadSettings {
        ThreadSettings {
            disabled_plugin_ids: Vec::new(),
            cwd,
            approval_policy: AskForApproval::Never,
            approvals_reviewer: ApprovalsReviewer::User,
            sandbox_policy: SandboxPolicy::ReadOnly {
                network_access: false,
            },
            active_permission_profile: None,
            model: model.to_owned(),
            model_provider: provider.to_owned(),
            service_tier: None,
            effort: Some(ReasoningEffort::XHigh),
            summary: None,
            collaboration_mode: CollaborationMode {
                mode: ModeKind::Default,
                settings: Settings {
                    model: model.to_owned(),
                    reasoning_effort: Some(ReasoningEffort::XHigh),
                    developer_instructions: None,
                },
            },
            multi_agent_mode: MultiAgentMode::ExplicitRequestOnly,
            personality: None,
        }
    }

    #[tokio::test]
    async fn outgoing_sender_emits_native_response_and_notifications_and_skips_replay() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))
            .expect("chmod");
        let sock_path = temp.path().join("cognitive.sock");
        let receiver = UnixDatagram::bind(&sock_path).expect("bind socket");
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");

        let producer = Arc::new(CognitiveObservationProducer::with_instance_id(
            sock_path,
            "11111111-1111-4111-8111-111111111111".to_owned(),
        ));
        let bridge = Arc::new(CognitiveObservationBridge::new(
            producer,
            Duration::from_secs(60),
        ));

        let (tx, _rx) = mpsc::channel(32);
        let outgoing = Arc::new(
            OutgoingMessageSender::new(tx, AnalyticsEventsClient::disabled())
                .with_cognitive_observer(Arc::clone(&bridge)),
        );
        let thread_id = ThreadId::new();
        let thread_id_str = thread_id.to_string();
        let turn_id = uuid::Uuid::now_v7().hyphenated().to_string();
        let scoped = ThreadScopedOutgoingMessageSender::new(
            Arc::clone(&outgoing),
            vec![ConnectionId(1)],
            thread_id,
        );

        let cwd = AbsolutePathBuf::from_absolute_path(temp.path()).expect("abs cwd");
        // 1. ThreadStart response establishes initial route + status.
        outgoing
            .send_response(
                ConnectionRequestId {
                    connection_id: ConnectionId(1),
                    request_id: RequestId::Integer(1),
                },
                ThreadStartResponse {
                    thread: sample_thread(&thread_id_str, cwd.clone()),
                    disabled_plugin_ids: Vec::new(),
                    model: "gpt-5.4".to_owned(),
                    model_provider: "openai".to_owned(),
                    service_tier: None,
                    cwd: cwd.clone(),
                    runtime_workspace_roots: Vec::new(),
                    instruction_sources: Vec::new(),
                    approval_policy: AskForApproval::Never,
                    approvals_reviewer: ApprovalsReviewer::User,
                    sandbox: SandboxPolicy::ReadOnly {
                        network_access: false,
                    },
                    active_permission_profile: None,
                    reasoning_effort: Some(ReasoningEffort::Medium),
                    multi_agent_mode: MultiAgentMode::ExplicitRequestOnly,
                },
            )
            .await;

        // Connection-scoped historical replay MUST NOT emit a live cognitive observation.
        outgoing
            .send_server_notification_to_connections(
                &[ConnectionId(1)],
                ServerNotification::ThreadTokenUsageUpdated(ThreadTokenUsageUpdatedNotification {
                    thread_id: thread_id_str.clone(),
                    turn_id: turn_id.clone(),
                    token_usage: ThreadTokenUsage {
                        total: TokenUsageBreakdown {
                            total_tokens: 9_999,
                            input_tokens: 9_000,
                            cached_input_tokens: 0,
                            cache_write_input_tokens: 0,
                            output_tokens: 999,
                            reasoning_output_tokens: 0,
                        },
                        last: TokenUsageBreakdown {
                            total_tokens: 9_999,
                            input_tokens: 9_000,
                            cached_input_tokens: 0,
                            cache_write_input_tokens: 0,
                            output_tokens: 999,
                            reasoning_output_tokens: 0,
                        },
                        model_context_window: Some(128_000),
                    },
                }),
            )
            .await;

        // 2. Live route switch via ThreadSettingsUpdated.
        scoped
            .send_server_notification(ServerNotification::ThreadSettingsUpdated(
                ThreadSettingsUpdatedNotification {
                    thread_id: thread_id_str.clone(),
                    thread_settings: sample_settings(cwd, "deepseek-v4-pro", "deepseek"),
                },
            ))
            .await;
        // 3. Global ThreadStatusChanged.
        outgoing
            .send_server_notification(ServerNotification::ThreadStatusChanged(
                ThreadStatusChangedNotification {
                    thread_id: thread_id_str.clone(),
                    status: ThreadStatus::Active {
                        active_flags: vec![ThreadActiveFlag::WaitingOnUserInput],
                    },
                },
            ))
            .await;
        // 4. TurnStarted.
        scoped
            .send_server_notification(ServerNotification::TurnStarted(TurnStartedNotification {
                thread_id: thread_id_str.clone(),
                turn: Turn {
                    id: turn_id.clone(),
                    items: Vec::new(),
                    items_view: TurnItemsView::NotLoaded,
                    status: TurnStatus::InProgress,
                    error: None,
                    started_at: None,
                    completed_at: None,
                    duration_ms: None,
                },
            }))
            .await;
        // 5. Live ThreadTokenUsageUpdated.
        scoped
            .send_server_notification(ServerNotification::ThreadTokenUsageUpdated(
                ThreadTokenUsageUpdatedNotification {
                    thread_id: thread_id_str.clone(),
                    turn_id: turn_id.clone(),
                    token_usage: ThreadTokenUsage {
                        total: TokenUsageBreakdown {
                            total_tokens: 500,
                            input_tokens: 400,
                            cached_input_tokens: 120,
                            cache_write_input_tokens: 30,
                            output_tokens: 100,
                            reasoning_output_tokens: 40,
                        },
                        last: TokenUsageBreakdown {
                            total_tokens: 250,
                            input_tokens: 200,
                            cached_input_tokens: 60,
                            cache_write_input_tokens: 15,
                            output_tokens: 50,
                            reasoning_output_tokens: 20,
                        },
                        model_context_window: Some(200_000),
                    },
                },
            ))
            .await;
        // 6. TurnCompleted.
        scoped
            .send_server_notification(ServerNotification::TurnCompleted(
                TurnCompletedNotification {
                    thread_id: thread_id_str.clone(),
                    turn: Turn {
                        id: turn_id.clone(),
                        items: Vec::new(),
                        items_view: TurnItemsView::NotLoaded,
                        status: TurnStatus::Completed,
                        error: None,
                        started_at: None,
                        completed_at: None,
                        duration_ms: None,
                    },
                },
            ))
            .await;
        // 7. ThreadClosed.
        outgoing
            .send_server_notification(ServerNotification::ThreadClosed(ThreadClosedNotification {
                thread_id: thread_id_str.clone(),
            }))
            .await;
        // 8. Graceful disconnect on shutdown.
        outgoing.shutdown_cognitive_observer();

        let mut packets = Vec::new();
        let mut buf = [0u8; MAX_PACKET_BYTES];
        for _ in 0..8 {
            let n = receiver.recv(&mut buf).expect("recv datagram");
            let val: Value = serde_json::from_slice(&buf[..n]).expect("valid json");
            packets.push(val);
        }

        // Verify strictly increasing sequence 1..=8 (replay produced 0 packets).
        for (idx, pkt) in packets.iter().enumerate() {
            assert_eq!(pkt["sequence"], (idx + 1) as u64);
            assert_eq!(pkt["schema"], "creact.cognitive-observation.v1");
        }
        assert_eq!(
            packets[0]["threads"][0]["facts"]["route"]["value"]["model"],
            "gpt-5.4"
        );
        assert_eq!(
            packets[0]["threads"][0]["facts"]["status"]["value"]["type"],
            "idle"
        );
        assert_eq!(
            packets[1]["threads"][0]["facts"]["route"]["value"]["provider"],
            "deepseek"
        );
        assert!(packets[1]["threads"][0]["facts"].get("usage").is_none());
        assert_eq!(
            packets[2]["threads"][0]["facts"]["status"]["value"]["activeFlags"],
            serde_json::json!(["waitingOnUserInput"])
        );
        assert_eq!(
            packets[3]["threads"][0]["facts"]["turn"]["value"]["status"],
            "inProgress"
        );
        assert_eq!(
            packets[4]["threads"][0]["facts"]["usage"]["value"]["total"]["cacheWriteInputTokens"],
            30
        );
        assert_eq!(
            packets[5]["threads"][0]["facts"]["turn"]["value"]["status"],
            "completed"
        );
        assert_eq!(packets[6]["threads"].as_array().expect("threads").len(), 0);
        assert_eq!(packets[7]["stream"], "disconnected");
    }

    #[tokio::test]
    async fn app_server_outgoing_sender_integrates_with_real_python_fcd_receiver() {
        let Some(py_dir) = std::env::var_os("FCD_COGNITIVE_PY_DIR") else {
            return;
        };
        let py_dir_path = std::path::PathBuf::from(py_dir);
        assert!(
            py_dir_path.join("foad").join("cognitive.py").exists(),
            "FCD_COGNITIVE_PY_DIR must contain foad/cognitive.py"
        );

        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))
            .expect("chmod");

        let harness = r#"
import json, pathlib, sys, time
sys.path.insert(0, sys.argv[1])
from foad.cognitive import Receiver

runtime_dir = pathlib.Path(sys.argv[2])
rx = Receiver(runtime_dir)
print(json.dumps({"ready": True, "socket": str(rx.path)}), flush=True)
for line in sys.stdin:
    cmd = line.strip()
    if cmd == "poll":
        snap = rx.poll(time.time())
        print(json.dumps(snap), flush=True)
    elif cmd == "quit":
        break
rx.close()
"#;

        let mut child = Command::new("/usr/bin/python3")
            .args([
                "-B",
                "-c",
                harness,
                py_dir_path.to_str().expect("py_dir utf8"),
                temp.path().to_str().expect("temp utf8"),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn python3");

        let mut stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("ready line");
        let ready: Value = serde_json::from_str(&line).expect("ready json");
        assert_eq!(ready["ready"], true);
        let sock_path = std::path::PathBuf::from(ready["socket"].as_str().expect("socket str"));

        let mut query_poll = || -> Value {
            stdin.write_all(b"poll\n").expect("write poll");
            stdin.flush().expect("flush");
            let mut reply = String::new();
            reader.read_line(&mut reply).expect("read poll");
            serde_json::from_str(&reply).expect("poll json")
        };

        let producer = Arc::new(CognitiveObservationProducer::with_instance_id(
            sock_path,
            "99999999-9999-4999-8999-999999999999".to_owned(),
        ));
        let bridge = Arc::new(CognitiveObservationBridge::new(
            Arc::clone(&producer),
            Duration::from_secs(60),
        ));
        let (tx, _rx) = mpsc::channel(32);
        let outgoing = Arc::new(
            OutgoingMessageSender::new(tx, AnalyticsEventsClient::disabled())
                .with_cognitive_observer(bridge),
        );
        let thread_id = ThreadId::new();
        let thread_id_str = thread_id.to_string();
        let turn_id = uuid::Uuid::now_v7().hyphenated().to_string();
        let scoped = ThreadScopedOutgoingMessageSender::new(
            Arc::clone(&outgoing),
            vec![ConnectionId(7)],
            thread_id,
        );
        let cwd = AbsolutePathBuf::from_absolute_path(temp.path()).expect("abs cwd");

        outgoing
            .send_response(
                ConnectionRequestId {
                    connection_id: ConnectionId(7),
                    request_id: RequestId::Integer(10),
                },
                ThreadStartResponse {
                    thread: sample_thread(&thread_id_str, cwd.clone()),
                    disabled_plugin_ids: Vec::new(),
                    model: "gpt-5.4".to_owned(),
                    model_provider: "openai".to_owned(),
                    service_tier: None,
                    cwd: cwd.clone(),
                    runtime_workspace_roots: Vec::new(),
                    instruction_sources: Vec::new(),
                    approval_policy: AskForApproval::Never,
                    approvals_reviewer: ApprovalsReviewer::User,
                    sandbox: SandboxPolicy::ReadOnly {
                        network_access: false,
                    },
                    active_permission_profile: None,
                    reasoning_effort: Some(ReasoningEffort::Medium),
                    multi_agent_mode: MultiAgentMode::ExplicitRequestOnly,
                },
            )
            .await;
        scoped
            .send_server_notification(ServerNotification::ThreadSettingsUpdated(
                ThreadSettingsUpdatedNotification {
                    thread_id: thread_id_str.clone(),
                    thread_settings: sample_settings(cwd, "claude-opus-4-6", "anthropic"),
                },
            ))
            .await;
        scoped
            .send_server_notification(ServerNotification::TurnStarted(TurnStartedNotification {
                thread_id: thread_id_str.clone(),
                turn: Turn {
                    id: turn_id.clone(),
                    items: Vec::new(),
                    items_view: TurnItemsView::NotLoaded,
                    status: TurnStatus::InProgress,
                    error: None,
                    started_at: None,
                    completed_at: None,
                    duration_ms: None,
                },
            }))
            .await;
        scoped
            .send_server_notification(ServerNotification::ThreadTokenUsageUpdated(
                ThreadTokenUsageUpdatedNotification {
                    thread_id: thread_id_str.clone(),
                    turn_id: turn_id.clone(),
                    token_usage: ThreadTokenUsage {
                        total: TokenUsageBreakdown {
                            total_tokens: 1_200,
                            input_tokens: 900,
                            cached_input_tokens: 300,
                            cache_write_input_tokens: 50,
                            output_tokens: 300,
                            reasoning_output_tokens: 120,
                        },
                        last: TokenUsageBreakdown {
                            total_tokens: 600,
                            input_tokens: 450,
                            cached_input_tokens: 150,
                            cache_write_input_tokens: 25,
                            output_tokens: 150,
                            reasoning_output_tokens: 60,
                        },
                        model_context_window: Some(200_000),
                    },
                },
            ))
            .await;

        let stats = producer.stats();
        assert_eq!(stats.sent_count, 4);
        assert_eq!(stats.dropped_count, 0);
        assert_eq!(stats.last_sequence, 4);
        let snap = query_poll();
        assert_eq!(snap["rejected"], 0);
        assert_eq!(snap["coverage"], "registered_local_peers_only");
        assert_eq!(snap["instances"].as_array().expect("instances").len(), 1);
        let inst = &snap["instances"][0];
        assert_eq!(inst["instance_id"], "99999999-9999-4999-8999-999999999999");
        assert_eq!(inst["pid"], i64::from(std::process::id()));
        assert!(inst["start_ticks"].as_i64().expect("start_ticks") > 0);
        assert_eq!(inst["presence"], "CURRENT");
        assert_eq!(inst["reason"], "observed");
        assert_eq!(inst["stream"], "connected");
        let thread = &inst["threads"][0];
        assert_eq!(thread["thread_id"], thread_id_str);
        assert_eq!(thread["facts"]["route"]["value"]["model"], "claude-opus-4-6");
        assert_eq!(thread["facts"]["route"]["value"]["provider"], "anthropic");
        assert_eq!(thread["facts"]["route"]["value"]["effort"], "xhigh");
        assert_eq!(thread["facts"]["turn"]["value"]["id"], turn_id);
        assert_eq!(thread["facts"]["turn"]["value"]["status"], "inProgress");
        assert_eq!(
            thread["facts"]["usage"]["value"]["total"]["totalTokens"],
            1_200
        );
        assert_eq!(
            thread["facts"]["usage"]["value"]["total"]["cacheWriteInputTokens"],
            50
        );

        outgoing.shutdown_cognitive_observer();
        let stats_after = producer.stats();
        assert_eq!(stats_after.sent_count, 5);
        assert_eq!(stats_after.dropped_count, 0);
        assert_eq!(stats_after.last_sequence, 5);
        let snap_after = query_poll();
        assert_eq!(snap_after["rejected"], 0);
        assert_eq!(snap_after["instances"][0]["stream"], "disconnected");
        let after_facts = &snap_after["instances"][0]["threads"][0]["facts"];
        assert!(after_facts.get("status").is_none());
        assert!(after_facts.get("turn").is_none());
        assert_eq!(after_facts["route"]["state"], "UNKNOWN");
        assert_eq!(after_facts["route"]["reason"], "semantic_unconfirmed");
        assert_eq!(after_facts["usage"]["state"], "UNKNOWN");
        assert_eq!(after_facts["usage"]["reason"], "semantic_unconfirmed");

        stdin.write_all(b"quit\n").expect("write quit");
        stdin.flush().expect("flush");
        assert!(child.wait().expect("wait").success());
    }
}
