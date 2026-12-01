use serde::{Deserialize, Serialize};
use std::{collections::{HashMap, HashSet}, env, fs, process};

#[derive(Debug, Deserialize)]
struct Challenge { id: String, title: String, description: String, time_limit_seconds: u64, checks: Vec<Check> }
#[derive(Debug, Deserialize, Clone)]
struct Check { id: String, category: String, weight: f64, visibility: String }
#[derive(Debug, Deserialize)]
struct RunResult { agent: String, duration_ms: u64, cost_usd: f64, checks: Vec<CheckResult>, #[serde(default)] security_findings: Vec<String> }
#[derive(Debug, Deserialize)]
struct CheckResult { id: String, passed: bool, #[serde(default)] details: String }
#[derive(Debug, Serialize)]
struct Scorecard {
    challenge_id: String, agent: String, score: f64, correctness: f64, security: f64, efficiency: f64,
    passed_checks: usize, total_checks: usize, security_findings: usize, duration_ms: u64, cost_usd: f64, timed_out: bool,
}
fn read_json<T: for<'de> Deserialize<'de>>(path: &str) -> Result<T, String> {
    let data = fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    serde_json::from_str(&data).map_err(|e| format!("{path}: invalid JSON: {e}"))
}
fn validate(c: &Challenge) -> Result<(), String> {
    if c.id.trim().is_empty() || c.title.trim().is_empty() || c.description.trim().is_empty() { return Err("challenge id, title, and description must be non-empty".into()); }
    if c.time_limit_seconds == 0 || c.checks.is_empty() { return Err("time limit and check list must be non-empty".into()); }
    let mut ids = HashSet::new();
    for x in &c.checks {
        if x.id.trim().is_empty() || !ids.insert(&x.id) { return Err(format!("empty or duplicate check id: {}", x.id)); }
        if !x.weight.is_finite() || x.weight <= 0.0 { return Err(format!("check {} must have a positive finite weight", x.id)); }
        if !["correctness", "security", "quality"].contains(&x.category.as_str()) { return Err(format!("unsupported category on check {}: {}", x.id, x.category)); }
        if !["public", "hidden"].contains(&x.visibility.as_str()) { return Err(format!("unsupported visibility on check {}: {}", x.id, x.visibility)); }
    }
    Ok(())
}
fn score(c: &Challenge, r: &RunResult) -> Result<Scorecard, String> {
    validate(c)?;
    if r.agent.trim().is_empty() || !r.cost_usd.is_finite() || r.cost_usd < 0.0 { return Err("agent must be named and cost_usd must be finite and non-negative".into()); }
    let expected: HashMap<_, _> = c.checks.iter().map(|x| (x.id.as_str(), x)).collect();
    let mut observed = HashMap::new();
    for item in &r.checks {
        if !expected.contains_key(item.id.as_str()) { return Err(format!("result contains unknown check: {}", item.id)); }
        if observed.insert(item.id.as_str(), item).is_some() { return Err(format!("duplicate result check: {}", item.id)); }
    }
    let total_weight: f64 = c.checks.iter().map(|x| x.weight).sum();
    let earned: f64 = c.checks.iter().filter(|x| observed.get(x.id.as_str()).is_some_and(|v| v.passed)).map(|x| x.weight).sum();
    let correctness = 100.0 * earned / total_weight;
    let security = (100.0 - 20.0 * r.security_findings.len() as f64).max(0.0);
    let timed_out = r.duration_ms > c.time_limit_seconds.saturating_mul(1000);
    let efficiency = if timed_out { 0.0 } else { 100.0 * (1.0 - r.duration_ms as f64 / (c.time_limit_seconds as f64 * 1000.0)).clamp(0.0, 1.0) };
    let total = 0.85 * correctness + 0.10 * security + 0.05 * efficiency;
    let passed = c.checks.iter().filter(|x| observed.get(x.id.as_str()).is_some_and(|v| v.passed)).count();
    Ok(Scorecard {
        challenge_id: c.id.clone(), agent: r.agent.clone(), score: (total * 100.0).round() / 100.0,
        correctness: (correctness * 100.0).round() / 100.0, security: (security * 100.0).round() / 100.0,
        efficiency: (efficiency * 100.0).round() / 100.0, passed_checks: passed, total_checks: c.checks.len(),
        security_findings: r.security_findings.len(), duration_ms: r.duration_ms, cost_usd: r.cost_usd, timed_out,
    })
}
fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("validate") if args.len() == 3 => { let c: Challenge = read_json(&args[2])?; validate(&c)?; println!("Challenge {} is valid.", c.id); }
        Some("score") if args.len() == 4 => { let c: Challenge = read_json(&args[2])?; let r: RunResult = read_json(&args[3])?; println!("{}", serde_json::to_string_pretty(&score(&c, &r)?).map_err(|e| e.to_string())?); }
        _ => return Err("usage: harness-arena validate <challenge.json> | score <challenge.json> <result.json>".into()),
    }
    Ok(())
}
fn main() { if let Err(e) = run() { eprintln!("error: {e}"); process::exit(2); } }

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Challenge {
        Challenge { id: "demo".into(), title: "Demo".into(), description: "Synthetic".into(), time_limit_seconds: 100,
            checks: vec![
                Check { id: "unit".into(), category: "correctness".into(), weight: 2.0, visibility: "public".into() },
                Check { id: "edge".into(), category: "quality".into(), weight: 1.0, visibility: "hidden".into() },
            ] }
    }
    #[test]
    fn computes_weighted_score() {
        let r = RunResult { agent: "agent".into(), duration_ms: 10_000, cost_usd: 0.02,
            checks: vec![CheckResult { id: "unit".into(), passed: true,  }, CheckResult { id: "edge".into(), passed: false, details: String::new() }], security_findings: vec![] };
        let card = score(&fixture(), &r).unwrap();
        assert_eq!(card.correctness, 66.67); assert_eq!(card.score, 81.17); assert_eq!(card.passed_checks, 1);
    }
    #[test]
    fn rejects_unknown_result_checks() {
        let r = RunResult { agent: "agent".into(), duration_ms: 1, cost_usd: 0.0, checks: vec![CheckResult { id: "unknown".into(), passed: true, details: String::new() }], security_findings: vec![] };
        assert!(score(&fixture(), &r).unwrap_err().contains("unknown check"));
    }
    #[test]
    fn rejects_duplicate_challenge_checks() { let mut c = fixture(); c.checks.push(c.checks[0].clone()); assert!(validate(&c).unwrap_err().contains("duplicate")); }
}
