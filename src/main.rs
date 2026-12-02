mod artifact_staging;
mod cgroup_discovery;
mod cgroup_v2;
mod coordination;
mod event_log;
#[allow(dead_code)]
mod execution_registry;
#[allow(dead_code)]
mod execution_runner;
mod host_preflight;
#[allow(dead_code)]
mod output_capture;
mod podman_backend;
mod podman_runsc;
#[allow(dead_code)]
mod process_supervisor;
#[allow(dead_code)]
mod recovery;
mod sqlite_store;
mod worker_adapter;
mod worker_protocol;

use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    path::Path,
    process,
    time::Duration,
};

#[derive(Debug, Deserialize)]
struct Challenge {
    id: String,
    title: String,
    description: String,
    time_limit_seconds: u64,
    checks: Vec<Check>,
}

#[derive(Debug, Deserialize, Clone)]
struct Check {
    id: String,
    category: String,
    weight: f64,
    visibility: String,
}

#[derive(Debug, Deserialize)]
struct RunResult {
    agent: String,
    duration_ms: u64,
    cost_usd: f64,
    checks: Vec<CheckResult>,
    #[serde(default)]
    security_findings: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct CheckResult {
    id: String,
    passed: bool,
}

#[derive(Debug, Serialize)]
struct Scorecard {
    challenge_id: String,
    agent: String,
    score: f64,
    correctness: f64,
    security: f64,
    efficiency: f64,
    passed_checks: usize,
    total_checks: usize,
    security_findings: usize,
    duration_ms: u64,
    cost_usd: f64,
    timed_out: bool,
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &str) -> Result<T, String> {
    let data = fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
    serde_json::from_str(&data).map_err(|error| format!("{path}: invalid JSON: {error}"))
}

fn validate(challenge: &Challenge) -> Result<(), String> {
    if challenge.id.trim().is_empty()
        || challenge.title.trim().is_empty()
        || challenge.description.trim().is_empty()
    {
        return Err("challenge id, title, and description must be non-empty".into());
    }
    if challenge.time_limit_seconds == 0 || challenge.checks.is_empty() {
        return Err("time limit and check list must be non-empty".into());
    }

    let mut ids = HashSet::new();
    for check in &challenge.checks {
        if check.id.trim().is_empty() || !ids.insert(&check.id) {
            return Err(format!("empty or duplicate check id: {}", check.id));
        }
        if !check.weight.is_finite() || check.weight <= 0.0 {
            return Err(format!(
                "check {} must have a positive finite weight",
                check.id
            ));
        }
        if !["correctness", "security", "quality"].contains(&check.category.as_str()) {
            return Err(format!(
                "unsupported category on check {}: {}",
                check.id, check.category
            ));
        }
        if !["public", "hidden"].contains(&check.visibility.as_str()) {
            return Err(format!(
                "unsupported visibility on check {}: {}",
                check.id, check.visibility
            ));
        }
    }
    Ok(())
}

fn score(challenge: &Challenge, result: &RunResult) -> Result<Scorecard, String> {
    validate(challenge)?;
    if result.agent.trim().is_empty() || !result.cost_usd.is_finite() || result.cost_usd < 0.0 {
        return Err("agent must be named and cost_usd must be finite and non-negative".into());
    }

    let expected: HashMap<_, _> = challenge
        .checks
        .iter()
        .map(|check| (check.id.as_str(), check))
        .collect();
    let mut observed = HashMap::new();

    for item in &result.checks {
        if !expected.contains_key(item.id.as_str()) {
            return Err(format!("result contains unknown check: {}", item.id));
        }
        if observed.insert(item.id.as_str(), item).is_some() {
            return Err(format!("duplicate result check: {}", item.id));
        }
    }

    let total_weight: f64 = challenge.checks.iter().map(|check| check.weight).sum();
    let earned: f64 = challenge
        .checks
        .iter()
        .filter(|check| {
            observed
                .get(check.id.as_str())
                .is_some_and(|outcome| outcome.passed)
        })
        .map(|check| check.weight)
        .sum();

    let correctness = 100.0 * earned / total_weight;
    let security = (100.0 - 20.0 * result.security_findings.len() as f64).max(0.0);
    let timed_out = result.duration_ms > challenge.time_limit_seconds.saturating_mul(1000);
    let efficiency = if timed_out {
        0.0
    } else {
        100.0
            * (1.0 - result.duration_ms as f64 / (challenge.time_limit_seconds as f64 * 1000.0))
                .clamp(0.0, 1.0)
    };
    let total = 0.85 * correctness + 0.10 * security + 0.05 * efficiency;
    let passed_checks = challenge
        .checks
        .iter()
        .filter(|check| {
            observed
                .get(check.id.as_str())
                .is_some_and(|outcome| outcome.passed)
        })
        .count();

    Ok(Scorecard {
        challenge_id: challenge.id.clone(),
        agent: result.agent.clone(),
        score: (total * 100.0).round() / 100.0,
        correctness: (correctness * 100.0).round() / 100.0,
        security: (security * 100.0).round() / 100.0,
        efficiency: (efficiency * 100.0).round() / 100.0,
        passed_checks,
        total_checks: challenge.checks.len(),
        security_findings: result.security_findings.len(),
        duration_ms: result.duration_ms,
        cost_usd: result.cost_usd,
        timed_out,
    })
}

fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("validate") if args.len() == 3 => {
            let challenge: Challenge = read_json(&args[2])?;
            validate(&challenge)?;
            println!("Challenge {} is valid.", challenge.id);
        }
        Some("workflow") if args.len() == 4 && args[2] == "validate" => {
            let workflow: coordination::Workflow = read_json(&args[3])?;
            let status = coordination::validate(&workflow)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&status).map_err(|error| error.to_string())?
            );
        }
        Some("workflow") if args.len() == 4 && args[2] == "ready" => {
            let workflow: coordination::Workflow = read_json(&args[3])?;
            let ready = coordination::ready_tasks(&workflow)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&ready).map_err(|error| error.to_string())?
            );
        }
        Some("workflow") if args.len() == 5 && args[2] == "ready" => {
            let workflow: coordination::Workflow = read_json(&args[3])?;
            let events = event_log::read_events(Path::new(&args[4]))?;
            let ready = event_log::ready_tasks(&workflow, &events)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&ready).map_err(|error| error.to_string())?
            );
        }
        Some("workflow") if args.len() == 5 && args[2] == "replay" => {
            let workflow: coordination::Workflow = read_json(&args[3])?;
            let events = event_log::read_events(Path::new(&args[4]))?;
            let progress = event_log::replay_events(&workflow, &events)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&progress).map_err(|error| error.to_string())?
            );
        }
        Some("workflow") if args.len() == 7 && args[2] == "claim" => {
            let workflow: coordination::Workflow = read_json(&args[3])?;
            let progress = event_log::append_event(
                Path::new(&args[4]),
                &workflow,
                &args[5],
                &args[6],
                event_log::EventKind::Claimed,
                vec![],
                None,
            )?;
            println!(
                "{}",
                serde_json::to_string_pretty(&progress).map_err(|error| error.to_string())?
            );
        }
        Some("workflow") if args.len() >= 8 && args[2] == "complete" => {
            let workflow: coordination::Workflow = read_json(&args[3])?;
            let progress = event_log::append_event(
                Path::new(&args[4]),
                &workflow,
                &args[5],
                &args[6],
                event_log::EventKind::Completed,
                args[7..].to_vec(),
                None,
            )?;
            println!(
                "{}",
                serde_json::to_string_pretty(&progress).map_err(|error| error.to_string())?
            );
        }
        Some("workflow") if args.len() == 8 && args[2] == "fail" => {
            let workflow: coordination::Workflow = read_json(&args[3])?;
            let progress = event_log::append_event(
                Path::new(&args[4]),
                &workflow,
                &args[5],
                &args[6],
                event_log::EventKind::Failed,
                vec![],
                Some(args[7].clone()),
            )?;
            println!(
                "{}",
                serde_json::to_string_pretty(&progress).map_err(|error| error.to_string())?
            );
        }
        Some("workflow") if args.len() == 5 && args[2] == "db-ready" => {
            let workflow: coordination::Workflow = read_json(&args[3])?;
            let store = sqlite_store::WorkflowStore::open(&args[4])?;
            let ready = store.ready_tasks(&workflow)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&ready).map_err(|error| error.to_string())?
            );
        }
        Some("workflow") if args.len() == 5 && args[2] == "db-replay" => {
            let workflow: coordination::Workflow = read_json(&args[3])?;
            let store = sqlite_store::WorkflowStore::open(&args[4])?;
            let progress = store.replay(&workflow)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&progress).map_err(|error| error.to_string())?
            );
        }
        Some("workflow") if args.len() == 7 && args[2] == "db-heartbeat" => {
            let workflow: coordination::Workflow = read_json(&args[3])?;
            let store = sqlite_store::WorkflowStore::open(&args[4])?;
            let expires_at = store.heartbeat(&workflow, &args[5], &args[6])?;
            println!("lease_expires_at_ms={expires_at}");
        }
        Some("workflow") if args.len() == 7 && args[2] == "db-claim" => {
            let workflow: coordination::Workflow = read_json(&args[3])?;
            let store = sqlite_store::WorkflowStore::open(&args[4])?;
            let progress = store.claim(&workflow, &args[5], &args[6])?;
            println!(
                "{}",
                serde_json::to_string_pretty(&progress).map_err(|error| error.to_string())?
            );
        }
        Some("workflow") if args.len() >= 8 && args[2] == "db-complete" => {
            let workflow: coordination::Workflow = read_json(&args[3])?;
            let store = sqlite_store::WorkflowStore::open(&args[4])?;
            let progress = store.complete(&workflow, &args[5], &args[6], args[7..].to_vec())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&progress).map_err(|error| error.to_string())?
            );
        }
        Some("workflow") if args.len() == 8 && args[2] == "db-fail" => {
            let workflow: coordination::Workflow = read_json(&args[3])?;
            let store = sqlite_store::WorkflowStore::open(&args[4])?;
            let progress = store.fail(&workflow, &args[5], &args[6], args[7].clone())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&progress).map_err(|error| error.to_string())?
            );
        }
        Some("runner") if args.len() == 10 && args[2] == "execute" => {
            if env::var("HARNESS_ARENA_ENABLE_EXPERIMENTAL_RUNNER")
                .ok()
                .as_deref()
                != Some("1")
            {
                return Err(
                    "local sandbox execution is experimental; set HARNESS_ARENA_ENABLE_EXPERIMENTAL_RUNNER=1 to explicitly enable it".into()
                );
            }
            let spec: execution_runner::ExecutionSpec = read_json(&args[3])?;
            execution_runner::validate_spec(&spec).map_err(|error| error.to_string())?;
            let preflight = host_preflight::run(
                Path::new(&args[6]),
                Path::new(&args[7]),
                Path::new(&args[8]),
            );
            let preflight_json = serde_json::json!({
                "passed": preflight.passed(),
                "checks": preflight.checks.iter().map(|check| serde_json::json!({
                    "name": check.name,
                    "passed": check.passed,
                    "detail": check.detail
                })).collect::<Vec<_>>()
            });
            if !preflight.passed() {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&preflight_json)
                        .map_err(|error| error.to_string())?
                );
                return Err("host preflight failed; workload was not executed".into());
            }
            let registry = execution_registry::ExecutionRegistry::open(&args[9])?;
            let backend = podman_backend::PodmanRunscBackend::new(
                &args[6], &args[7], &args[8], &args[4], &args[5], registry, &preflight,
            )
            .map_err(|error| error.to_string())?;
            let result = execution_runner::execute_isolated(&backend, &spec)
                .map_err(|error| error.to_string())?;
            let output = serde_json::json!({
                "backend": "experimental-rootless-podman-gvisor",
                "experimental": true,
                "execution_performed": true,
                "host_isolation_attested": false,
                "preflight": preflight_json,
                "result": result
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&output).map_err(|error| error.to_string())?
            );
        }
        Some("runner") if (args.len() == 6 || args.len() == 7) && args[2] == "recover" => {
            let timeout_ms = args[5]
                .parse::<u64>()
                .map_err(|_| "recovery timeout must be an integer number of milliseconds")?;
            let registry = execution_registry::ExecutionRegistry::open(&args[3])?;
            let staging_root = args.get(6).map(|path| Path::new(path.as_str()));
            let report = recovery::recover_unresolved(
                Path::new(&args[4]),
                &registry,
                Duration::from_millis(timeout_ms),
                staging_root,
            )?;
            let output = serde_json::json!({
                "reconciled": report.reconciled,
                "already_absent": report.already_absent,
                "artifact_cleanup_requested": staging_root.is_some(),
                "unresolved": report.unresolved
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&output).map_err(|error| error.to_string())?
            );
            if !report.unresolved.is_empty() {
                return Err("one or more executions remain unresolved".into());
            }
        }
        Some("runner") if args.len() == 5 && args[2] == "cleanup-artifacts" => {
            let cleaned = artifact_staging::cleanup_execution(Path::new(&args[3]), &args[4])
                .map_err(|error| error.to_string())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "execution_id": args[4],
                    "removed": cleaned
                }))
                .map_err(|error| error.to_string())?
            );
        }
        Some("runner") if args.len() == 6 && args[2] == "preflight" => {
            let report = host_preflight::run(
                Path::new(&args[3]),
                Path::new(&args[4]),
                Path::new(&args[5]),
            );
            let output = serde_json::json!({
                "passed": report.passed(),
                "checks": report.checks.iter().map(|check| serde_json::json!({
                    "name": check.name, "passed": check.passed, "detail": check.detail
                })).collect::<Vec<_>>(),
                "execution_performed": false
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&output).map_err(|error| error.to_string())?
            );
            if !report.passed() {
                return Err("host preflight failed; execution must remain disabled".into());
            }
        }
        Some("runner") if args.len() == 5 && args[2] == "cgroup-container" => {
            let directory = cgroup_discovery::discover(Path::new(&args[3]), &args[4])
                .map_err(|error| error.to_string())?;
            let snapshot =
                cgroup_v2::read_snapshot(&directory).map_err(|error| error.to_string())?;
            let output = serde_json::json!({
                "cgroup_directory": directory,
                "memory_current_bytes": snapshot.memory_current_bytes,
                "memory_peak_bytes": snapshot.memory_peak_bytes,
                "process_count_current": snapshot.process_count_current,
                "process_count_peak": snapshot.process_count_peak,
                "cpu_usage_usec": snapshot.cpu_usage_usec,
                "oom_events": snapshot.oom_events,
                "oom_kill_events": snapshot.oom_kill_events,
                "memory_limit_events": snapshot.memory_limit_events,
                "process_limit_events": snapshot.process_limit_events
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&output).map_err(|error| error.to_string())?
            );
        }
        Some("runner") if args.len() == 4 && args[2] == "cgroup-snapshot" => {
            let snapshot =
                cgroup_v2::read_snapshot(Path::new(&args[3])).map_err(|error| error.to_string())?;
            let output = serde_json::json!({
                "memory_current_bytes": snapshot.memory_current_bytes,
                "memory_peak_bytes": snapshot.memory_peak_bytes,
                "process_count_current": snapshot.process_count_current,
                "cpu_usage_usec": snapshot.cpu_usage_usec,
                "oom_events": snapshot.oom_events,
                "oom_kill_events": snapshot.oom_kill_events,
                "memory_limit_events": snapshot.memory_limit_events,
                "process_limit_events": snapshot.process_limit_events
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&output).map_err(|error| error.to_string())?
            );
        }
        Some("runner") if args.len() == 4 && args[2] == "validate" => {
            let spec: execution_runner::ExecutionSpec = read_json(&args[3])?;
            execution_runner::validate_spec(&spec).map_err(|error| error.to_string())?;
            println!(
                "Execution spec {} is valid; no workload was executed.",
                spec.execution_id
            );
        }
        Some("runner") if args.len() == 7 && args[2] == "plan" => {
            let spec: execution_runner::ExecutionSpec = read_json(&args[3])?;
            let plan = podman_runsc::build_plan(&spec, &args[4], &args[5], &args[6])
                .map_err(|error| error.to_string())?;
            let output = serde_json::json!({
                "backend": "rootless-podman+gvisor-runsc",
                "executable": plan.executable,
                "args": plan.redacted_args(),
                "environment_keys": plan
                    .args
                    .iter()
                    .filter_map(|argument| {
                        argument
                            .strip_prefix("--env=")
                            .and_then(|entry| entry.split_once('=').map(|(key, _)| key))
                    })
                    .collect::<Vec<_>>(),
                "execution_performed": false,
                "note": "Review this launch plan; this command does not execute a workload or attest host isolation."
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&output).map_err(|error| error.to_string())?
            );
        }
        Some("runner") if args.len() == 9 && args[2] == "stage-plan" => {
            let spec: execution_runner::ExecutionSpec = read_json(&args[3])?;
            let staged =
                artifact_staging::stage_inputs(&spec, Path::new(&args[4]), Path::new(&args[5]))
                    .map_err(|error| error.to_string())?;
            let plan = podman_runsc::build_plan_with_staged_inputs(
                &spec,
                &args[6],
                &args[7],
                &args[8],
                Path::new(&args[5]),
                &staged,
            )
            .map_err(|error| error.to_string())?;
            let output = serde_json::json!({
                "backend": "rootless-podman+gvisor-runsc",
                "executable": plan.executable,
                "args": plan.redacted_args(),
                "environment_keys": plan
                    .args
                    .iter()
                    .filter_map(|argument| {
                        argument
                            .strip_prefix("--env=")
                            .and_then(|entry| entry.split_once('=').map(|(key, _)| key))
                    })
                    .collect::<Vec<_>>(),
                "staged_inputs": staged.iter().map(|input| serde_json::json!({
                    "target": input.target,
                    "sha256": input.sha256,
                    "host_path": input.host_path,
                    "read_only": true
                })).collect::<Vec<_>>(),
                "execution_performed": false,
                "note": "Artifacts were copied and digest-verified into the staging root. Review this launch plan; no workload was executed and host isolation was not attested."
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&output).map_err(|error| error.to_string())?
            );
        }
        Some("adapter") if args.len() == 4 && args[2] == "mock" => {
            let request: worker_protocol::WorkerRequest = read_json(&args[3])?;
            let response =
                worker_adapter::execute_validated(&worker_adapter::MockAdapter, &request)
                    .map_err(|error| error.to_string())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&response).map_err(|error| error.to_string())?
            );
        }
        Some("protocol") if args.len() == 4 && args[2] == "validate-request" => {
            let request: worker_protocol::WorkerRequest = read_json(&args[3])?;
            request.validate()?;
            println!("Worker request {} is valid.", request.request_id);
        }
        Some("protocol") if args.len() == 5 && args[2] == "validate-response" => {
            let request: worker_protocol::WorkerRequest = read_json(&args[3])?;
            let response: worker_protocol::WorkerResponse = read_json(&args[4])?;
            request.validate()?;
            response.validate(&request)?;
            println!("Worker response {} is valid.", response.request_id);
        }
        Some("score") if args.len() == 4 => {
            let challenge: Challenge = read_json(&args[2])?;
            let result: RunResult = read_json(&args[3])?;
            let scorecard = score(&challenge, &result)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&scorecard).map_err(|error| error.to_string())?
            );
        }
        _ => {
            return Err(
                "usage: harness-arena validate <challenge.json> | score <challenge.json> <result.json> | workflow validate <workflow.json> | workflow ready <workflow.json> [events.jsonl] | workflow replay <workflow.json> <events.jsonl> | workflow claim <workflow.json> <events.jsonl> <task_id> <agent_id> | workflow complete <workflow.json> <events.jsonl> <task_id> <agent_id> <evidence_ref...> | workflow fail <workflow.json> <events.jsonl> <task_id> <agent_id> <reason> | workflow db-ready <workflow.json> <db.sqlite> | db-replay <workflow.json> <db.sqlite> | db-claim <workflow.json> <db.sqlite> <task_id> <agent_id> | db-heartbeat <workflow.json> <db.sqlite> <task_id> <agent_id> | db-complete <workflow.json> <db.sqlite> <task_id> <agent_id> <evidence_ref...> | db-fail <workflow.json> <db.sqlite> <task_id> <agent_id> <reason> | adapter mock <request.json> | runner validate <execution-spec.json> | runner cgroup-snapshot <cgroup-v2-directory> | runner cgroup-container <podman-absolute-path> <container-name> | runner execute <execution-spec.json> <artifact-source-root> <staging-root> <podman> <runsc> <seccomp> <registry.sqlite> (set HARNESS_ARENA_ENABLE_EXPERIMENTAL_RUNNER=1) | runner recover <registry.sqlite> <podman-absolute-path> <timeout-ms> [staging-root] | runner cleanup-artifacts <staging-root> <execution-id> | runner preflight <podman-absolute-path> <runsc-absolute-path> <seccomp-profile> | runner plan <execution-spec.json> <podman-absolute-path> <runsc-absolute-path> <seccomp-absolute-path> | runner stage-plan <execution-spec.json> <artifact-source-root> <staging-root> <podman-absolute-path> <runsc-absolute-path> <seccomp-absolute-path> | protocol validate-request <request.json> | protocol validate-response <request.json> <response.json>"
                    .into(),
            );
        }
    }
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error}");
        process::exit(2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Challenge {
        Challenge {
            id: "demo".into(),
            title: "Demo".into(),
            description: "Synthetic".into(),
            time_limit_seconds: 100,
            checks: vec![
                Check {
                    id: "unit".into(),
                    category: "correctness".into(),
                    weight: 2.0,
                    visibility: "public".into(),
                },
                Check {
                    id: "edge".into(),
                    category: "quality".into(),
                    weight: 1.0,
                    visibility: "hidden".into(),
                },
            ],
        }
    }

    #[test]
    fn computes_weighted_score() {
        let result = RunResult {
            agent: "agent".into(),
            duration_ms: 10_000,
            cost_usd: 0.02,
            checks: vec![
                CheckResult {
                    id: "unit".into(),
                    passed: true,
                },
                CheckResult {
                    id: "edge".into(),
                    passed: false,
                },
            ],
            security_findings: vec![],
        };
        let card = score(&fixture(), &result).unwrap();
        assert_eq!(card.correctness, 66.67);
        assert_eq!(card.score, 71.17);
        assert_eq!(card.passed_checks, 1);
    }

    #[test]
    fn rejects_unknown_result_checks() {
        let result = RunResult {
            agent: "agent".into(),
            duration_ms: 1,
            cost_usd: 0.0,
            checks: vec![CheckResult {
                id: "unknown".into(),
                passed: true,
            }],
            security_findings: vec![],
        };
        assert!(score(&fixture(), &result)
            .unwrap_err()
            .contains("unknown check"));
    }

    #[test]
    fn rejects_duplicate_challenge_checks() {
        let mut challenge = fixture();
        challenge.checks.push(challenge.checks[0].clone());
        assert!(validate(&challenge).unwrap_err().contains("duplicate"));
    }
}
