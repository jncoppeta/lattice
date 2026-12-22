pub mod api_adapter;
pub mod engine;
pub mod eval;
pub mod eval_evaluators;
pub mod eval_mesh;
pub mod http_codec;
pub mod loop_engine;
pub mod orchestrator;
pub mod pipeline_transform;
pub mod worktree;

pub use api_adapter::{
    AdapterInvokeRequest, AdapterInvokeResult, AdapterResilienceRegistry, RemoteEnqueueIntent,
    decode_protobuf_to_json, encode_protobuf_from_json, global_resilience_registry,
    invoke_api_adapter,
};
pub use engine::{ControllerSeatRecord, ControllerSeatRequest, ExecutionEngine, RuntimeError};
pub use eval::{
    EvalError, EvalLoopStartRequest, EvalRunner, GuardrailDecision, GuardrailReport,
    LiveTraceEvalSnapshot, ParsedJudgeDecision, build_decision_judge_prompt,
    parse_judge_decision_json, resolve_eval_judge_status, run_local_evaluation,
    verify_bundle_mutation_guardrails,
};
pub use eval_evaluators::{
    EvaluatorSpec, RunComparisonItemDelta, RunMetricSummary, build_nonce_isolated_judge_prompt,
    calibrate_judge_vs_human, compare_eval_runs, redact_eval_text, redact_eval_value,
    run_budget_evaluator, run_deterministic_evaluator, run_sandbox_verifier,
    run_trajectory_evaluator,
};
pub use eval_mesh::{
    EvalProgressEvent, FEDERATION_OUTBOX_QUEUE, FederatedPushOutcome, FederationClient,
    MultiMachineCollectResult, MultiMachineTraceCollector, MultiMachineTraceQuery, PeerEndpoint,
    PeerFetchStatus, PeerOpStatus, ProviderRateLimiter, RemoteRpcError,
    collect_multimachine_queue_overview, collect_multimachine_resource_overview, rpc_peer,
    rpc_peer_passthrough,
};
pub use loop_engine::{
    ActionError, ActionExecutionOutcome, LoopRuntimeContext, LoopSupervisorHandle, ParsedCron,
    SeatMailboxHub, SeatSessionGuard, SeatWaiterGuard, TokenBucket, execute_loop_action,
    is_seat_idle, sanitize_prompt_for_pty, validate_watch_path,
};
pub use orchestrator::{
    BundleSuggestion, ORCHESTRATOR_SEAT_ID, OrchestratorMessage, OrchestratorSeat, suggest_bundles,
};

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::sync::{Arc, Mutex};

    use lattice_core::validate::SchemaRegistry;
    use lattice_pty::PtyManager;
    use lattice_storage::Storage;
    use serde_json::json;

    use super::*;

    fn init_temp_git_repo(dir: &std::path::Path) {
        Command::new("git")
            .args(["init", dir.to_str().unwrap()])
            .output()
            .unwrap();
        std::fs::write(dir.join("README.md"), "# Demo Repo\n").unwrap();
        Command::new("git")
            .args(["-C", dir.to_str().unwrap(), "add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .args([
                "-C",
                dir.to_str().unwrap(),
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@lattice.dev",
                "commit",
                "-m",
                "initial commit",
            ])
            .output()
            .unwrap();
    }

    #[tokio::test]
    async fn at01_at04_at05_at06_at07_at09_runtime_acceptance_core() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let repo_dir = tmp.path().join("repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        init_temp_git_repo(&repo_dir);

        let orig_head = String::from_utf8(
            Command::new("git")
                .args(["-C", repo_dir.to_str().unwrap(), "rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();

        let schemas = Arc::new(SchemaRegistry::new());
        let mut store = Storage::open(&data_dir).unwrap();
        for yaml in [
            include_str!("../../../documentation/reference/examples/single-agent.bundle.yaml"),
            include_str!("../../../documentation/reference/examples/coding.bundle.yaml"),
            include_str!("../../../documentation/reference/examples/parallel-coding.bundle.yaml"),
        ] {
            let doc = schemas.validate_bundle_yaml(yaml).unwrap();
            store.register_bundle(yaml, &doc).unwrap();
        }
        let store = Arc::new(Mutex::new(store));
        let engine = ExecutionEngine::new(store.clone(), schemas.clone(), PtyManager::new());

        // AT-01: Planner -> Coder (worktree) -> Reviewer (with mock:reject_once testing bounded cycle!)
        let (pcr_run, ver) = store
            .lock()
            .unwrap()
            .start_bundle_run(
                "lattice.coding-pcr",
                Some("1.0.0"),
                &json!({
                    "repo": repo_dir.display().to_string(),
                    "requirements": "Implement retry helper [mock:reject_once]"
                }),
                None,
                None,
            )
            .unwrap();
        assert_eq!(ver, "1.0.0");

        let res = engine
            .execute_run(&pcr_run, Some("mock".into()))
            .await
            .unwrap();
        assert_eq!(res["status"], "completed");

        // Verify cycle guard counter incremented on rejection loop (AT-10 / ADR-0012)
        let graph = store.lock().unwrap().get_bundle_graph(&pcr_run).unwrap();
        assert_eq!(graph.cycle_guards[0].iterations, 1);

        // AT-05: Concurrent isolated Git worktrees + nested bundle (`parallel-coding.bundle.yaml`)
        let (par_run, _) = store
            .lock()
            .unwrap()
            .start_bundle_run(
                "lattice.parallel-feature-and-audit",
                Some("1.0.0"),
                &json!({
                    "repo": repo_dir.display().to_string(),
                    "backend_spec": "Add backend endpoint",
                    "tui_spec": "Add TUI pane",
                    "audit_question": "Check read-only invariants"
                }),
                None,
                None,
            )
            .unwrap();
        let par_res = engine
            .execute_run(&par_run, Some("mock".into()))
            .await
            .unwrap();
        assert_eq!(par_res["status"], "completed");

        // User's checked-out branch HEAD MUST remain untouched (ADR-0016, AT-05)!
        let cur_head = String::from_utf8(
            Command::new("git")
                .args(["-C", repo_dir.to_str().unwrap(), "rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        assert_eq!(
            cur_head, orig_head,
            "user branch must never be silently modified"
        );

        // AT-06: Clarification escalation -> durable waiting -> Orchestrator answer -> resumes to completion!
        let (esc_run, _) = store
            .lock()
            .unwrap()
            .start_bundle_run(
                "lattice.single-agent-investigate",
                Some("1.0.0"),
                &json!({
                    "repo": repo_dir.display().to_string(),
                    "question": "Check module X [mock:clarify]"
                }),
                None,
                None,
            )
            .unwrap();

        let eng_clone = engine.clone();
        let esc_run_c = esc_run.clone();
        let handle = tokio::spawn(async move {
            eng_clone
                .execute_run(&esc_run_c, Some("mock".into()))
                .await
                .unwrap()
        });

        let mut esc_id = None;
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            let recs = store
                .lock()
                .unwrap()
                .list_records(Some("escalation"), Some("pending"))
                .unwrap();
            if let Some(first) = recs.first() {
                esc_id = first["record_id"].as_str().map(String::from);
                break;
            }
        }
        let esc_id = esc_id.expect("expected pending escalation record");
        engine
            .respond_to_escalation(&esc_id, "Inspect auth/mod.rs only.", Some("mock".into()))
            .unwrap();
        let esc_res = handle.await.unwrap();
        assert_eq!(esc_res["status"], "completed");

        // AT-04: Cross-harness Seat swap with explicit fidelity_tier
        let seat_id = format!("{pcr_run}:coder");
        let swapped = engine
            .swap_seat_harness(&seat_id, "opencode", 10, 8192)
            .unwrap();
        assert_eq!(swapped["to_harness"], "opencode");
        assert_eq!(swapped["fidelity_tier"], "reconstructed_history");

        // AT-09 & SEC-03: Native local evaluation succeeds for Tier 1, hard-blocks Tier 3 permission expansion
        let base_yaml =
            include_str!("../../../documentation/reference/examples/coding.bundle.yaml");
        let tier1_yaml = base_yaml
            .replace("version: \"1.0.0\"", "version: \"1.0.1\"")
            .replace(
                "Produce a concrete, file-level implementation and test plan.",
                "Produce a concrete, file-level implementation, edge-case list, and test plan.",
            );
        let eval_ok = run_local_evaluation(
            &mut store.lock().unwrap(),
            &schemas,
            "lattice.coding-pcr",
            Some(&tier1_yaml),
            true,
        )
        .unwrap();
        assert_eq!(eval_ok["candidate"]["applied_version"], "1.0.1");
        assert!(
            eval_ok["metrics"]["analyzed_spans"].as_u64().unwrap() >= 5,
            "expected local OTel trace spans to be persisted and analyzed: {eval_ok}"
        );
        assert!(eval_ok["metrics"]["completed_runs"].as_u64().unwrap() >= 1);

        let tier3_bad_yaml = base_yaml
            .replace("version: \"1.0.0\"", "version: \"1.0.2\"")
            .replace("network: deny", "network: allow");
        let eval_blocked = run_local_evaluation(
            &mut store.lock().unwrap(),
            &schemas,
            "lattice.coding-pcr",
            Some(&tier3_bad_yaml),
            true,
        );
        assert!(matches!(eval_blocked, Err(EvalError::GuardrailBlocked(_))));
    }

    #[tokio::test]
    async fn parallel_branches_materialize_distinct_artifacts() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let repo_dir = tmp.path().join("repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        init_temp_git_repo(&repo_dir);

        let schemas = Arc::new(SchemaRegistry::new());
        let mut store = Storage::open(&data_dir).unwrap();
        let yaml = include_str!("../../../bundles/cheap-research.bundle.yaml");
        let doc = schemas.validate_bundle_yaml(yaml).unwrap();
        store.register_bundle(yaml, &doc).unwrap();
        let store = Arc::new(Mutex::new(store));
        let engine = ExecutionEngine::new(store.clone(), schemas.clone(), PtyManager::new());

        let (run_id, _) = store
            .lock()
            .unwrap()
            .start_bundle_run(
                "user.cheap-research",
                Some("1.0.0"),
                &json!({
                    "repo": repo_dir.display().to_string(),
                    "question": "Compare parallel artifact output isolation"
                }),
                None,
                None,
            )
            .unwrap();

        let res = engine
            .execute_run(&run_id, Some("mock".into()))
            .await
            .unwrap();
        assert_eq!(res["status"], "completed");

        let artifacts = store.lock().unwrap().list_artifacts(&run_id).unwrap();
        let names: Vec<String> = artifacts
            .iter()
            .filter_map(|a| a["name"].as_str().map(String::from))
            .collect();
        for expected in [
            "research-codebase-report.md",
            "research-usage-report.md",
            "research-risks-report.md",
            "summarize-summary_doc.md",
        ] {
            assert!(
                names.iter().any(|n| n == expected),
                "expected distinct artifact '{expected}', got: {names:?}"
            );
        }

        // Verify each branch file contains its own step_key header (zero overwrites)
        let art_dir = data_dir.join("runs").join(&run_id).join("artifacts");
        for (fname, key) in [
            ("research-codebase-report.md", "research.codebase.report"),
            ("research-usage-report.md", "research.usage.report"),
            ("research-risks-report.md", "research.risks.report"),
        ] {
            let body = std::fs::read_to_string(art_dir.join(fname)).unwrap();
            assert!(
                body.contains(key),
                "artifact {fname} should contain '{key}', got:\n{body}"
            );
        }
    }

    #[tokio::test]
    async fn at08_semantic_memory_opt_in_disable_and_hotwash_bundle_valid() {
        use lattice_storage::MemoryStore;

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let repo_dir = tmp.path().join("repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        init_temp_git_repo(&repo_dir);

        let schemas = Arc::new(SchemaRegistry::new());
        let mut store = Storage::open(&data_dir).unwrap();
        let pcr_yaml = include_str!("../../../documentation/reference/examples/coding.bundle.yaml");
        let hotwash_yaml = include_str!("../../../bundles/hotwash-postmortem.bundle.yaml");
        for y in [pcr_yaml, hotwash_yaml] {
            let doc = schemas.validate_bundle_yaml(y).unwrap();
            store.register_bundle(y, &doc).unwrap();
        }
        // Disable semantic memory (AT-08 / CON-10): runs must execute cleanly with zero memory writes
        store
            .save_settings(&json!({ "semantic_memory_enabled": false }))
            .unwrap();
        let store = Arc::new(Mutex::new(store));
        let engine = ExecutionEngine::new(store.clone(), schemas.clone(), PtyManager::new());

        let (r1, _) = store
            .lock()
            .unwrap()
            .start_bundle_run(
                "lattice.coding-pcr",
                Some("1.0.0"),
                &json!({
                    "repo": repo_dir.display().to_string(),
                    "requirements": "Test AT-08 disabled memory [mock:reject_once]"
                }),
                None,
                None,
            )
            .unwrap();
        let res1 = engine.execute_run(&r1, Some("mock".into())).await.unwrap();
        assert_eq!(res1["status"], "completed");
        assert!(
            store
                .lock()
                .unwrap()
                .list_memories(None, None, None, 50)
                .unwrap()
                .is_empty(),
            "AT-08 violated: memories written while semantic_memory_enabled=false"
        );

        // Re-enable semantic memory: rejection auto-captures a durable episodic memory
        store
            .lock()
            .unwrap()
            .save_settings(&json!({ "semantic_memory_enabled": true }))
            .unwrap();
        let (r2, _) = store
            .lock()
            .unwrap()
            .start_bundle_run(
                "lattice.coding-pcr",
                Some("1.0.0"),
                &json!({
                    "repo": repo_dir.display().to_string(),
                    "requirements": "Test auto-capture episodic memory [mock:reject_once]"
                }),
                None,
                None,
            )
            .unwrap();
        let res2 = engine.execute_run(&r2, Some("mock".into())).await.unwrap();
        assert_eq!(res2["status"], "completed");
        let mems = store
            .lock()
            .unwrap()
            .list_memories(None, None, None, 50)
            .unwrap();
        assert!(
            mems.iter().any(|m| m.category == "episodic" && m.scope == "bundle"),
            "expected auto-captured rejection episodic memory, got: {mems:?}"
        );

        // Execute built-in Hotwash / Post-Mortem bundle with mock harness
        let (hw_run, _) = store
            .lock()
            .unwrap()
            .start_bundle_run(
                "lattice.hotwash",
                Some("1.1.0"),
                &json!({ "window_hours": "24", "focus": "all" }),
                None,
                None,
            )
            .unwrap();
        let hw_res = engine.execute_run(&hw_run, Some("mock".into())).await.unwrap();
        assert_eq!(hw_res["status"], "completed");
    }

    #[tokio::test]
    async fn interactive_step_pauses_then_advances_on_finish_step() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let repo_dir = tmp.path().join("repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        init_temp_git_repo(&repo_dir);

        let schemas = Arc::new(SchemaRegistry::new());
        let mut store = Storage::open(&data_dir).unwrap();
        let yaml = include_str!("../../../bundles/repo-walkthrough.bundle.yaml");
        let doc = schemas.validate_bundle_yaml(yaml).unwrap();
        store.register_bundle(yaml, &doc).unwrap();
        let store = Arc::new(Mutex::new(store));
        let engine = ExecutionEngine::new(store.clone(), schemas.clone(), PtyManager::new());

        let (run_id, _) = store
            .lock()
            .unwrap()
            .start_bundle_run(
                "user.repo-walkthrough",
                Some("1.0.0"),
                &json!({
                    "repo": repo_dir.display().to_string(),
                    "focus": "architecture and tests",
                    "task_label": "Repo Tour"
                }),
                None,
                None,
            )
            .unwrap();

        let eng_bg = engine.clone();
        let rid_bg = run_id.clone();
        let handle = tokio::spawn(async move { eng_bg.execute_run(&rid_bg, Some("mock".into())).await });

        // Wait until `walkthrough` hits waiting + interactive=true
        let mut reached_interactive = false;
        for _ in 0..80 {
            let runs = store.lock().unwrap().list_runs(10).unwrap();
            if let Some(r) = runs.iter().find(|r| r["run_id"].as_str() == Some(run_id.as_str()))
                && r["status"].as_str() == Some("waiting")
                && r["interactive"].as_bool() == Some(true)
                && r["interactive_step_id"].as_str() == Some("walkthrough")
            {
                reached_interactive = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            reached_interactive,
            "expected interactive walkthrough step to pause in waiting state"
        );

        // Finish the interactive step (auto-detecting step_id) and confirm the graph finishes `notes` -> completed
        let fin = engine
            .finish_interactive_step(
                &run_id,
                None,
                Some("Emphasize test runner invariants in final study guide".into()),
                Some("mock".into()),
            )
            .unwrap();
        assert_eq!(fin["step_id"], "walkthrough");

        let final_res = handle.await.unwrap().unwrap();
        assert_eq!(final_res["status"], "completed");

        let arts = store.lock().unwrap().list_artifacts(&run_id).unwrap();
        let names: Vec<String> = arts
            .iter()
            .filter_map(|a| a["name"].as_str().map(String::from))
            .collect();
        assert!(
            names.iter().any(|n| n == "notes-study_guide.md"),
            "expected final study_guide artifact, got: {names:?}"
        );
    }
}
