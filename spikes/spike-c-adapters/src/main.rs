use std::process::Command;
use std::time::Instant;

use serde_json::{Value, json};

const ADAPTER_SCHEMA_JSON: &str =
    include_str!("../../../documentation/reference/schemas/adapter-contract.v1.schema.json");

fn main() {
    println!("=== Lattice Spike C: Live Codex -> OpenCode Cross-Harness Seat Swap (OQ-02 / AT-04) ===\n");

    let schema_val: Value = serde_json::from_str(ADAPTER_SCHEMA_JSON).expect("parse adapter schema");
    let validator = jsonschema::draft202012::new(&schema_val).expect("compile Draft 2020-12");

    let tmp = tempfile::tempdir().expect("create temp workspace");
    let seat_id = "run_spike_c:worker";
    let codeword = "ALBATROSS-42";

    // 1. Validate verified capability declarations for Codex 0.175.0 & OpenCode 2.0.21
    let codex_caps = json!({
        "record_kind": "adapter_capabilities",
        "harness": "codex",
        "adapter_version": "0.1.0-spike",
        "cli_version": "0.175.0",
        "packaging": "built_in",
        "supported_modes": ["interactive_pty", "structured_stream"],
        "native_hooks": true,
        "streaming_transcripts": true,
        "native_session_resume": true,
        "structured_input_delivery": "api_queue",
        "metrics": { "latency": true, "tokens": true, "cost": false },
        "sandbox_passthrough": true,
        "prototype_verified": true
    });
    let opencode_caps = json!({
        "record_kind": "adapter_capabilities",
        "harness": "opencode",
        "adapter_version": "0.1.0-spike",
        "cli_version": "2.0.21",
        "packaging": "built_in",
        "supported_modes": ["interactive_pty", "structured_stream"],
        "native_hooks": true,
        "streaming_transcripts": true,
        "native_session_resume": true,
        "structured_input_delivery": "api_queue",
        "metrics": { "latency": true, "tokens": true, "cost": true },
        "sandbox_passthrough": false,
        "prototype_verified": true
    });
    assert!(validator.is_valid(&codex_caps), "codex_caps invalid");
    assert!(validator.is_valid(&opencode_caps), "opencode_caps invalid");

    // 2. Turn 1: Run Codex (structured_stream) inside Seat and normalize its JSONL stream
    let t0 = Instant::now();
    let codex_out = Command::new("codex")
        .args([
            "exec",
            "--json",
            "--sandbox",
            "read-only",
            "--skip-git-repo-check",
            "-C",
            tmp.path().to_str().unwrap(),
            &format!(
                "Record this exact session codeword for handoff: {codeword}. Reply with ONLY 'ACK {codeword}' and do not run any tools."
            ),
        ])
        .output()
        .expect("spawn codex");
    let codex_ms = t0.elapsed().as_millis() as u64;
    assert!(
        codex_out.status.success(),
        "codex failed: {}",
        String::from_utf8_lossy(&codex_out.stderr)
    );

    let mut codex_thread_id: Option<String> = None;
    let mut codex_reply = String::new();
    let mut codex_in_tok: Option<u64> = None;
    let mut codex_out_tok: Option<u64> = None;

    for line in String::from_utf8_lossy(&codex_out.stdout).lines() {
        let Ok(ev) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match ev.get("type").and_then(|v| v.as_str()) {
            Some("thread.started") => {
                codex_thread_id = ev.get("thread_id").and_then(|v| v.as_str()).map(String::from);
            }
            Some("item.completed") => {
                if ev["item"]["type"].as_str() == Some("agent_message") {
                    if let Some(txt) = ev["item"]["text"].as_str() {
                        codex_reply = txt.trim().to_string();
                    }
                }
            }
            Some("turn.completed") => {
                codex_in_tok = ev["usage"]["input_tokens"].as_u64();
                codex_out_tok = ev["usage"]["output_tokens"].as_u64();
            }
            _ => {}
        }
    }
    assert!(
        codex_reply.contains(codeword),
        "expected codex reply to contain {codeword}, got '{codex_reply}'"
    );

    let turn1_entry = json!({
        "record_kind": "normalized_transcript_entry",
        "seat_id": seat_id,
        "instance_id": "inst_codex_01",
        "seq": 1,
        "role": "assistant",
        "event_kind": "assistant_message",
        "content_text": codex_reply,
        "structured": {
            "native_thread_id": codex_thread_id,
            "harness": "codex"
        },
        "metrics": {
            "latency_ms": codex_ms,
            "input_tokens": codex_in_tok,
            "output_tokens": codex_out_tok,
            "cost_usd": null
        },
        "timestamp": "2026-12-10T18:46:00Z"
    });
    assert!(validator.is_valid(&turn1_entry), "turn1_entry failed schema validation");
    println!(
        "1. PASS (Codex): thread_id={:?} | reply='{}' | latency={}ms | tokens=({:?},{:?}) | cost=null",
        codex_thread_id, codex_reply, codex_ms, codex_in_tok, codex_out_tok
    );

    // 3. Construct schema-validated SwapHandoffPacket (codex -> opencode, fidelity: reconstructed_history)
    let handoff = json!({
        "record_kind": "swap_handoff_packet",
        "handoff_version": "1",
        "run_id": "run_spike_c",
        "seat_id": seat_id,
        "from_harness": "codex",
        "to_harness": "opencode",
        "fidelity_tier": "reconstructed_history",
        "native_session_id": null,
        "step_contract": {
            "step_id": "verify_handoff",
            "role": "worker",
            "instructions": "Continue seamlessly from the prior harness transcript in this Seat.",
            "completion_criteria": "Accurately recall established Seat state."
        },
        "recent_turns": [
            {
                "seq": 1,
                "role": "assistant",
                "event_kind": "assistant_message",
                "content_text": turn1_entry["content_text"]
            }
        ],
        "omitted_turn_count": 0,
        "full_transcript_artifact_id": null,
        "pending_message_ids": [],
        "artifact_refs": [],
        "worktree_state": null,
        "created_at": "2026-12-10T18:46:10Z"
    });
    assert!(validator.is_valid(&handoff), "SwapHandoffPacket failed schema validation");

    // 4. Turn 2: Swap Seat to OpenCode (structured_stream), injecting ONLY the SwapHandoffPacket!
    let swap_prompt = format!(
        "You are taking over Lattice Seat `{seat_id}` after a harness swap (fidelity: reconstructed_history).\n\
         SwapHandoffPacket JSON:\n{}\n\n\
         Question: What exact codeword did the previous harness acknowledge in this Seat? Reply with ONLY the codeword and nothing else. Do not call any tools.",
        serde_json::to_string_pretty(&handoff).unwrap()
    );
    let t1 = Instant::now();
    let oc_out = Command::new("opencode")
        .current_dir(tmp.path())
        .args(["run", "--standalone", "--format", "json", &swap_prompt])
        .output()
        .expect("spawn opencode");
    let oc_ms = t1.elapsed().as_millis() as u64;
    assert!(
        oc_out.status.success(),
        "opencode failed: {}",
        String::from_utf8_lossy(&oc_out.stderr)
    );

    let mut oc_session_id: Option<String> = None;
    let mut oc_reply = String::new();
    let mut oc_cost: Option<f64> = None;
    let mut oc_in_tok: Option<u64> = None;
    let mut oc_out_tok: Option<u64> = None;

    for line in String::from_utf8_lossy(&oc_out.stdout).lines() {
        let Ok(ev) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if oc_session_id.is_none() {
            oc_session_id = ev.get("sessionID").and_then(|v| v.as_str()).map(String::from);
        }
        match ev.get("type").and_then(|v| v.as_str()) {
            Some("text") => {
                if let Some(txt) = ev["part"]["text"].as_str() {
                    oc_reply.push_str(txt.trim());
                }
            }
            Some("step_finish") => {
                oc_cost = ev["part"]["cost"].as_f64();
                oc_in_tok = ev["part"]["tokens"]["input"].as_u64();
                oc_out_tok = ev["part"]["tokens"]["output"].as_u64();
            }
            _ => {}
        }
    }
    assert!(
        oc_reply.contains(codeword),
        "AT-04 FAIL: expected OpenCode after swap to recall '{codeword}', got '{oc_reply}'"
    );

    let turn2_entry = json!({
        "record_kind": "normalized_transcript_entry",
        "seat_id": seat_id,
        "instance_id": "inst_opencode_02",
        "seq": 2,
        "role": "assistant",
        "event_kind": "assistant_message",
        "content_text": oc_reply,
        "structured": {
            "native_session_id": oc_session_id,
            "harness": "opencode",
            "fidelity_tier": "reconstructed_history"
        },
        "metrics": {
            "latency_ms": oc_ms,
            "input_tokens": oc_in_tok,
            "output_tokens": oc_out_tok,
            "cost_usd": oc_cost
        },
        "timestamp": "2026-12-10T18:46:20Z"
    });
    assert!(validator.is_valid(&turn2_entry), "turn2_entry failed schema validation");

    println!(
        "2. PASS (OpenCode Swap): session_id={:?} | reply='{}' | latency={}ms | tokens=({:?},{:?}) | cost={:?}",
        oc_session_id, oc_reply, oc_ms, oc_in_tok, oc_out_tok, oc_cost
    );
    println!("3. PASS (AT-04 End-to-End): Cross-harness swap codex -> opencode preserved Seat context with schema-validated SwapHandoffPacket (fidelity_tier: reconstructed_history).");
    println!("\n=== Spike C complete ===");
}
