#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use codex_brine_runtime::cognitive::COGNITIVE_OBSERVATION_SCHEMA;
use codex_brine_runtime::cognitive::CognitiveObservationProducer;
use codex_brine_runtime::cognitive::CognitiveObservationState;
use codex_brine_runtime::cognitive::MAX_PACKET_BYTES;
use codex_brine_runtime::cognitive::MAX_THREADS;
use codex_brine_runtime::cognitive::ObservedActiveFlag;
use codex_brine_runtime::cognitive::ObservedRoute;
use codex_brine_runtime::cognitive::ObservedThreadStatus;
use codex_brine_runtime::cognitive::ObservedTokenBreakdown;
use codex_brine_runtime::cognitive::ObservedTurnStatus;
use codex_brine_runtime::cognitive::ObservedUsage;
use codex_brine_runtime::cognitive::StreamState;
use codex_brine_runtime::cognitive::current_epoch_seconds;
use codex_brine_runtime::cognitive::is_valid_uuid;
use codex_brine_runtime::cognitive::sanitize_slug;
use serde_json::Value;

const INSTANCE_A: &str = "11111111-1111-4111-8111-111111111111";
const INSTANCE_B: &str = "22222222-2222-4222-8222-222222222222";
const THREAD_1: &str = "aaaaaaaa-aaaa-7aaa-8aaa-aaaaaaaaaaa1";
const THREAD_2: &str = "aaaaaaaa-aaaa-7aaa-8aaa-aaaaaaaaaaa2";
const TURN_1: &str = "bbbbbbbb-bbbb-7bbb-8bbb-bbbbbbbbbbb1";
const TURN_2: &str = "bbbbbbbb-bbbb-7bbb-8bbb-bbbbbbbbbbb2";
const TURN_3: &str = "bbbbbbbb-bbbb-7bbb-8bbb-bbbbbbbbbbb3";

fn sample_breakdown(scale: u64, with_cache_write: bool) -> ObservedTokenBreakdown {
    ObservedTokenBreakdown {
        input_tokens: 100 * scale,
        cached_input_tokens: 20 * scale,
        cache_write_input_tokens: with_cache_write.then_some(5 * scale),
        output_tokens: 30 * scale,
        reasoning_output_tokens: 10 * scale,
        total_tokens: 130 * scale,
    }
}

#[test]
fn schema_wire_format_matches_fcd_001_exactly() {
    let mut state = CognitiveObservationState::with_instance_id(INSTANCE_A.to_owned());
    assert!(state.update_route(
        THREAD_1,
        ObservedRoute::sanitized(Some("gpt-5.6-luna"), Some("openai"), None),
        1000.0,
    ));
    assert!(state.update_status(
        THREAD_1,
        ObservedThreadStatus::active([
            ObservedActiveFlag::WaitingOnApproval,
            ObservedActiveFlag::WaitingOnApproval,
            ObservedActiveFlag::WaitingOnUserInput,
        ]),
        1001.0,
    ));
    assert!(state.update_turn(THREAD_1, TURN_1, ObservedTurnStatus::InProgress, 1002.0));
    assert!(state.update_usage(
        THREAD_1,
        ObservedUsage {
            turn_id: TURN_1.to_owned(),
            total: sample_breakdown(2, true),
            last: sample_breakdown(1, false),
            model_context_window: Some(128_000),
        },
        1003.0,
    ));

    let raw = state.encode_snapshot(1003.5).expect("encoded snapshot");
    assert!(raw.len() <= MAX_PACKET_BYTES);
    let json: Value = serde_json::from_slice(&raw).expect("valid json");

    let top_obj = json.as_object().expect("top object");
    assert_eq!(top_obj.len(), 6);
    assert_eq!(json["schema"], COGNITIVE_OBSERVATION_SCHEMA);
    assert_eq!(json["instance_id"], INSTANCE_A);
    assert_eq!(json["sequence"], 1);
    assert_eq!(json["observed_at"], 1003.5);
    assert_eq!(json["stream"], "connected");

    let thread = &json["threads"][0];
    assert_eq!(thread["thread_id"], THREAD_1);

    let route = thread["facts"]["route"]["value"].as_object().expect("route");
    assert_eq!(route.len(), 3);
    assert_eq!(route["model"], "gpt-5.6-luna");
    assert_eq!(route["provider"], "openai");
    assert!(route["effort"].is_null());

    let status = thread["facts"]["status"]["value"].as_object().expect("status");
    assert_eq!(status["type"], "active");
    assert_eq!(
        status["activeFlags"],
        serde_json::json!(["waitingOnApproval", "waitingOnUserInput"])
    );

    // Idle must omit activeFlags completely per cognitive.py:status.
    assert!(state.update_status(THREAD_1, ObservedThreadStatus::Idle, 1004.0));
    let raw_idle = state.encode_snapshot(1004.0).expect("idle snapshot");
    let json_idle: Value = serde_json::from_slice(&raw_idle).expect("valid json");
    let idle_status = json_idle["threads"][0]["facts"]["status"]["value"]
        .as_object()
        .expect("idle status");
    assert_eq!(idle_status.len(), 1);
    assert_eq!(idle_status["type"], "idle");
    assert!(!idle_status.contains_key("activeFlags"));
}

#[test]
fn rejects_invalid_identifiers_slugs_and_negative_counters_fail_closed() {
    assert!(is_valid_uuid(INSTANCE_A));
    assert!(!is_valid_uuid("turn-1"));
    assert!(!is_valid_uuid("11111111-1111-4111-8111-11111111111A"));
    assert_eq!(sanitize_slug(Some("moonshotai/Kimi-K3.1-Pro")), Some("moonshotai/Kimi-K3.1-Pro".to_owned()));
    assert_eq!(sanitize_slug(Some("has space")), None);
    assert_eq!(sanitize_slug(Some("-bad-leading-dash")), None);
    assert!(ObservedTokenBreakdown::from_signed(-1, 0, None, 0, 0, 0).is_none());

    let mut state = CognitiveObservationState::with_instance_id(INSTANCE_A.to_owned());
    assert!(!state.ensure_thread("not-a-uuid", 1000.0));
    assert!(!state.update_turn(THREAD_1, "turn-1", ObservedTurnStatus::InProgress, 1000.0));
    assert_eq!(state.thread_count(), 0);
}

#[test]
fn bounds_threads_to_max_four_prioritizing_active_threads() {
    let mut state = CognitiveObservationState::with_instance_id(INSTANCE_A.to_owned());
    for i in 1..=6u8 {
        let tid = format!("aaaaaaaa-aaaa-7aaa-8aaa-aaaaaaaaaaa{i}");
        assert!(state.update_status(&tid, ObservedThreadStatus::Idle, 1000.0 + f64::from(i)));
    }
    let active_tid = "aaaaaaaa-aaaa-7aaa-8aaa-aaaaaaaaaaa1";
    assert!(state.update_status(active_tid, ObservedThreadStatus::active([]), 1001.0));

    let snap = state.build_snapshot(1010.0);
    assert_eq!(snap.threads.len(), MAX_THREADS);
    assert_eq!(snap.threads[0].thread_id, active_tid);
}

#[test]
fn heartbeat_advances_sequence_and_clock_without_renewing_fact_timestamps() {
    let mut state = CognitiveObservationState::with_instance_id(INSTANCE_A.to_owned());
    assert!(state.update_status(THREAD_1, ObservedThreadStatus::active([]), 1000.0));
    let first = state.build_snapshot(1000.0);
    let second = state.build_snapshot(1200.0);

    assert_eq!(first.sequence, 1);
    assert_eq!(second.sequence, 2);
    assert_eq!(second.observed_at, 1200.0);
    assert_eq!(
        second.threads[0].facts.status.as_ref().expect("status").observed_at,
        1000.0
    );
}

#[test]
fn stream_disconnect_clears_invalidated_live_facts_and_reconnect_resumes() {
    let mut state = CognitiveObservationState::with_instance_id(INSTANCE_A.to_owned());
    assert!(state.update_route(
        THREAD_1,
        ObservedRoute::sanitized(Some("deepseek-v4-pro"), Some("deepseek"), Some("high")),
        1000.0,
    ));
    assert!(state.update_status(THREAD_1, ObservedThreadStatus::active([]), 1000.0));
    assert!(state.update_turn(THREAD_1, TURN_1, ObservedTurnStatus::InProgress, 1000.0));

    state.set_stream(StreamState::Disconnected, true, 1005.0);
    let disconnected = state.build_snapshot(1005.0);
    assert_eq!(disconnected.stream, StreamState::Disconnected);
    assert!(disconnected.threads[0].facts.status.is_none());
    assert!(disconnected.threads[0].facts.turn.is_none());
    assert!(disconnected.threads[0].facts.route.is_some());

    state.set_stream(StreamState::Connected, false, 1010.0);
    assert!(state.update_status(THREAD_1, ObservedThreadStatus::Idle, 1010.0));
    let reconnected = state.build_snapshot(1010.0);
    assert_eq!(reconnected.stream, StreamState::Connected);
    assert_eq!(
        reconnected.threads[0].facts.status.as_ref().expect("status").value,
        ObservedThreadStatus::Idle
    );
}

#[cfg(unix)]
#[test]
fn unix_datagram_delivery_rejects_symlinks_reconnects_after_rebind_and_handles_concurrency() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixDatagram;

    let temp = tempfile::tempdir().expect("tempdir");
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).expect("chmod");
    let sock_path = temp.path().join("cognitive.sock");

    // 1. Missing socket drops cleanly without panicking.
    let producer = Arc::new(CognitiveObservationProducer::with_instance_id(
        sock_path.clone(),
        INSTANCE_A.to_owned(),
    ));
    let now = current_epoch_seconds();
    assert!(!producer.update_and_emit(now, |s, t| {
        s.update_status(THREAD_1, ObservedThreadStatus::Idle, t)
    }));
    assert_eq!(producer.stats().dropped_count, 1);

    // 2. Symlink at socket path must be rejected.
    let real_sock = temp.path().join("real.sock");
    let _bound_real = UnixDatagram::bind(&real_sock).expect("bind real");
    symlink(&real_sock, &sock_path).expect("symlink");
    assert!(!producer.heartbeat(current_epoch_seconds()));
    std::fs::remove_file(&sock_path).expect("remove symlink");

    // 3. Bind real socket and receive packets concurrently.
    let receiver = UnixDatagram::bind(&sock_path).expect("bind sock");
    receiver
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");

    let mut handles = Vec::new();
    for i in 0..4u64 {
        let p = Arc::clone(&producer);
        handles.push(thread::spawn(move || {
            let tid = format!("aaaaaaaa-aaaa-7aaa-8aaa-aaaaaaaaaaa{}", i + 1);
            p.update_and_emit(current_epoch_seconds(), |s, t| {
                s.update_route(
                    &tid,
                    ObservedRoute::sanitized(Some("gpt-5.6-luna"), Some("openai"), Some("high")),
                    t,
                )
            })
        }));
    }
    for h in handles {
        assert!(h.join().expect("thread join"));
    }

    let mut buf = [0u8; MAX_PACKET_BYTES];
    let mut seqs = Vec::new();
    for _ in 0..4 {
        let n = receiver.recv(&mut buf).expect("recv");
        let parsed: Value = serde_json::from_slice(&buf[..n]).expect("json");
        seqs.push(parsed["sequence"].as_u64().expect("seq"));
    }
    assert_eq!(seqs.len(), 4);
    let mut sorted = seqs.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), 4);

    // 4. Reconnection: close + unlink + rebind receiver at the same path.
    drop(receiver);
    std::fs::remove_file(&sock_path).expect("unlink");
    let receiver2 = UnixDatagram::bind(&sock_path).expect("rebind");
    receiver2
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");

    let guard = producer.spawn_heartbeat_thread(Duration::from_millis(40));
    let n = receiver2.recv(&mut buf).expect("heartbeat after rebind");
    guard.stop();
    let hb: Value = serde_json::from_slice(&buf[..n]).expect("hb json");
    assert!(hb["sequence"].as_u64().expect("seq") > *sorted.last().expect("max"));
    assert_eq!(hb["instance_id"], INSTANCE_A);
}

#[cfg(target_os = "linux")]
#[test]
fn real_python_fcd_cognitive_receiver_end_to_end() {
    use std::io::BufRead;
    use std::io::BufReader;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use std::process::Stdio;

    let Ok(py_dir) = std::env::var("FCD_COGNITIVE_PY_DIR") else {
        // Opt-in cross-repository integration test pointing at brine-factory/ops/creact.
        return;
    };

    let temp = tempfile::tempdir().expect("tempdir");
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).expect("chmod");
    let sock_path = temp.path().join("cognitive.sock");

    let script = r#"
import json, sys, time
from pathlib import Path
sys.path.insert(0, sys.argv[1])
from foad.cognitive import Receiver

directory = Path(sys.argv[2])
receiver = Receiver(directory)
print(json.dumps({"ready": str(receiver.path)}), flush=True)
try:
    for line in sys.stdin:
        cmd = json.loads(line)
        op = cmd["op"]
        if op == "poll":
            now = cmd.get("now", time.time())
            print(json.dumps(receiver.poll(now)), flush=True)
        elif op == "restart":
            receiver.close()
            receiver = Receiver(directory)
            print(json.dumps({"restarted": str(receiver.path)}), flush=True)
        elif op == "quit":
            break
finally:
    receiver.close()
"#;

    let mut child = Command::new("python3")
        .arg("-B")
        .arg("-c")
        .arg(script)
        .arg(&py_dir)
        .arg(temp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn python receiver");

    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);

    let mut line_buf = String::new();
    let read_reply = |reader: &mut BufReader<_>, buf: &mut String| -> Value {
        buf.clear();
        let n = reader.read_line(buf).expect("read python reply");
        assert!(n > 0, "python receiver closed stdout unexpectedly");
        serde_json::from_str(buf).expect("valid python json")
    };
    let ready = read_reply(&mut reader, &mut line_buf);
    assert_eq!(ready["ready"], sock_path.to_string_lossy().as_ref());

    let mut send_cmd = |cmd: Value| -> Value {
        writeln!(stdin, "{cmd}").expect("write cmd");
        stdin.flush().expect("flush");
        read_reply(&mut reader, &mut line_buf)
    };

    let producer_a = CognitiveObservationProducer::with_instance_id(
        sock_path.clone(),
        INSTANCE_A.to_owned(),
    );
    let t0 = current_epoch_seconds();

    // 1. Initial route + active status + inProgress turn -> verified with real kernel PID/UID/start_ticks.
    assert!(producer_a.update_and_emit(t0, |s, t| {
        s.update_route(
            THREAD_1,
            ObservedRoute::sanitized(Some("gpt-5.6-luna"), Some("openai"), Some("high")),
            t,
        ) && s.update_status(
            THREAD_1,
            ObservedThreadStatus::active([ObservedActiveFlag::WaitingOnApproval]),
            t,
        ) && s.update_turn(THREAD_1, TURN_1, ObservedTurnStatus::InProgress, t)
    }));

    let p1 = send_cmd(serde_json::json!({"op": "poll", "now": t0 + 0.5}));
    assert_eq!(p1["rejected"], 0);
    assert_eq!(p1["coverage"], "registered_local_peers_only");
    assert_eq!(p1["instances"].as_array().expect("instances").len(), 1);
    let inst = &p1["instances"][0];
    assert_eq!(inst["instance_id"], INSTANCE_A);
    assert_eq!(inst["pid"], i64::from(std::process::id()));
    assert!(inst["start_ticks"].as_i64().expect("ticks") > 0);
    assert_eq!(inst["presence"], "CURRENT");
    assert_eq!(inst["stream"], "connected");
    assert_eq!(
        inst["threads"][0]["facts"]["route"]["value"]["provider"],
        "openai"
    );
    assert_eq!(
        inst["threads"][0]["facts"]["status"]["value"]["activeFlags"],
        serde_json::json!(["waitingOnApproval"])
    );
    assert_eq!(
        inst["threads"][0]["facts"]["turn"]["value"]["status"],
        "inProgress"
    );

    // 2. Live provider/model switch (OpenAI -> DeepSeek -> Nebius), usage counters & turn completion/interruption/failure.
    assert!(producer_a.update_and_emit(t0 + 1.0, |s, t| {
        s.update_route(
            THREAD_1,
            ObservedRoute::sanitized(Some("deepseek-v4-pro"), Some("deepseek"), Some("xhigh")),
            t,
        ) && s.update_usage(
            THREAD_1,
            ObservedUsage {
                turn_id: TURN_1.to_owned(),
                total: sample_breakdown(2, true),
                last: sample_breakdown(1, true),
                model_context_window: Some(128_000),
            },
            t,
        ) && s.update_turn(THREAD_1, TURN_1, ObservedTurnStatus::Completed, t)
            && s.update_status(THREAD_1, ObservedThreadStatus::Idle, t)
    }));
    let p2 = send_cmd(serde_json::json!({"op": "poll", "now": t0 + 1.5}));
    assert_eq!(p2["rejected"], 0);
    let facts2 = &p2["instances"][0]["threads"][0]["facts"];
    assert_eq!(facts2["route"]["value"]["provider"], "deepseek");
    assert_eq!(facts2["route"]["value"]["model"], "deepseek-v4-pro");
    assert_eq!(facts2["route"]["value"]["effort"], "xhigh");
    assert_eq!(facts2["turn"]["value"]["status"], "completed");
    assert_eq!(facts2["status"]["value"]["type"], "idle");
    assert_eq!(facts2["usage"]["value"]["total"]["cachedInputTokens"], 40);
    assert_eq!(facts2["usage"]["value"]["total"]["cacheWriteInputTokens"], 10);
    assert_eq!(facts2["usage"]["value"]["modelContextWindow"], 128_000);

    // Interrupted & failed turns on second thread.
    assert!(producer_a.update_and_emit(t0 + 2.0, |s, t| {
        s.update_route(
            THREAD_2,
            ObservedRoute::sanitized(Some("moonshotai/Kimi-K3.1-Pro"), Some("nebius"), Some("medium")),
            t,
        ) && s.update_turn(THREAD_2, TURN_2, ObservedTurnStatus::Interrupted, t)
    }));
    assert!(producer_a.update_and_emit(t0 + 2.5, |s, t| {
        s.update_turn(THREAD_2, TURN_3, ObservedTurnStatus::Failed, t)
    }));
    let p2b = send_cmd(serde_json::json!({"op": "poll", "now": t0 + 2.6}));
    assert_eq!(p2b["rejected"], 0);
    let threads2b = p2b["instances"][0]["threads"].as_array().expect("threads");
    assert_eq!(threads2b.len(), 2);
    let t2 = threads2b
        .iter()
        .find(|row| row["thread_id"] == THREAD_2)
        .expect("thread 2");
    assert_eq!(t2["facts"]["route"]["value"]["provider"], "nebius");
    assert_eq!(t2["facts"]["turn"]["value"]["id"], TURN_3);
    assert_eq!(t2["facts"]["turn"]["value"]["status"], "failed");

    // 3. Heartbeat 190s later keeps presence CURRENT while older facts naturally become STALE!
    let t_hb = t0 + 190.0;
    assert!(producer_a.heartbeat(t_hb));
    let p3 = send_cmd(serde_json::json!({"op": "poll", "now": t_hb + 1.0}));
    assert_eq!(p3["rejected"], 0);
    assert_eq!(p3["instances"][0]["presence"], "CURRENT");
    assert_eq!(
        p3["instances"][0]["threads"][0]["facts"]["route"]["state"],
        "STALE"
    );
    assert_eq!(
        p3["instances"][0]["threads"][0]["facts"]["route"]["reason"],
        "age_exceeded"
    );

    // 4. Receiver restart (new inode on cognitive.sock) + multi-instance peer coexistence!
    let restarted = send_cmd(serde_json::json!({"op": "restart"}));
    assert_eq!(restarted["restarted"], sock_path.to_string_lossy().as_ref());

    let producer_b = CognitiveObservationProducer::with_instance_id(
        sock_path.clone(),
        INSTANCE_B.to_owned(),
    );
    let t_re = t_hb + 5.0;
    assert!(producer_a.heartbeat(t_re));
    assert!(producer_b.update_and_emit(t_re, |s, t| {
        s.update_route(
            THREAD_1,
            ObservedRoute::sanitized(Some("gpt-5.6-luna"), Some("openai"), Some("low")),
            t,
        ) && s.update_status(THREAD_1, ObservedThreadStatus::Idle, t)
    }));

    let p4 = send_cmd(serde_json::json!({"op": "poll", "now": t_re + 0.5}));
    assert_eq!(p4["rejected"], 0);
    assert_eq!(p4["instances"].as_array().expect("two instances").len(), 2);

    // 5. Graceful disconnect clears live facts and marks remaining facts UNKNOWN/semantic_unconfirmed.
    assert!(producer_a.set_stream(StreamState::Disconnected, true, t_re + 1.0));
    let p5 = send_cmd(serde_json::json!({"op": "poll", "now": t_re + 1.5}));
    drop(send_cmd);
    assert_eq!(p5["rejected"], 0);
    let inst_a = p5["instances"]
        .as_array()
        .expect("instances")
        .iter()
        .find(|row| row["instance_id"] == INSTANCE_A)
        .expect("instance A");
    assert_eq!(inst_a["stream"], "disconnected");
    assert_eq!(inst_a["presence"], "CURRENT");
    let t1_facts = inst_a["threads"]
        .as_array()
        .expect("threads")
        .iter()
        .find(|row| row["thread_id"] == THREAD_1)
        .expect("thread 1")["facts"]
        .as_object()
        .expect("facts");
    assert!(!t1_facts.contains_key("status"));
    assert!(!t1_facts.contains_key("turn"));
    assert_eq!(t1_facts["route"]["state"], "UNKNOWN");
    assert_eq!(t1_facts["route"]["reason"], "semantic_unconfirmed");

    writeln!(stdin, "{}", serde_json::json!({"op": "quit"})).expect("quit");
    stdin.flush().expect("flush");
    let status = child.wait().expect("wait python");
    assert!(status.success());
}
