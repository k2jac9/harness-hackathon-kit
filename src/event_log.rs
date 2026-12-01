use crate::coordination::{self, Workflow};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
};

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Claimed,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WorkflowEvent {
    pub sequence: u64,
    pub workflow_id: String,
    pub task_id: String,
    pub agent_id: String,
    pub kind: EventKind,
    #[serde(default)]
    pub evidence_refs: Vec<String>,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct TaskProgress {
    pub status: String,
    pub agent_id: Option<String>,
    pub attempts: u32,
    pub evidence_refs: Vec<String>,
    pub note: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct WorkflowProgress {
    pub workflow_id: String,
    pub event_count: usize,
    pub completed_tasks: Vec<String>,
    pub tasks: BTreeMap<String, TaskProgress>,
}

fn initial_progress(workflow: &Workflow) -> BTreeMap<String, TaskProgress> {
    workflow
        .tasks
        .iter()
        .map(|task| {
            (
                task.id.clone(),
                TaskProgress {
                    status: "pending".into(),
                    agent_id: None,
                    attempts: 0,
                    evidence_refs: Vec::new(),
                    note: None,
                },
            )
        })
        .collect()
}

pub fn replay_events(
    workflow: &Workflow,
    events: &[WorkflowEvent],
) -> Result<WorkflowProgress, String> {
    coordination::validate(workflow)?;
    if !workflow.completed_tasks.is_empty() {
        return Err(
            "event-log workflows must keep completed_tasks empty; replay is the source of truth"
                .into(),
        );
    }
    let task_specs: HashMap<_, _> = workflow
        .tasks
        .iter()
        .map(|task| (task.id.as_str(), task))
        .collect();
    let mut tasks = initial_progress(workflow);

    for (index, event) in events.iter().enumerate() {
        let expected_sequence = index as u64 + 1;
        if event.sequence != expected_sequence {
            return Err(format!(
                "event sequence mismatch: expected {}, found {}",
                expected_sequence, event.sequence
            ));
        }
        if event.workflow_id != workflow.id {
            return Err(format!(
                "event {} belongs to workflow {}, expected {}",
                event.sequence, event.workflow_id, workflow.id
            ));
        }

        let spec = task_specs
            .get(event.task_id.as_str())
            .ok_or_else(|| format!("event references unknown task: {}", event.task_id))?;
        if spec.assignee != event.agent_id {
            return Err(format!(
                "agent {} is not assigned to task {}",
                event.agent_id, event.task_id
            ));
        }

        let current = tasks
            .get(&event.task_id)
            .expect("task progress initialized");
        let current_status = current.status.clone();
        let current_agent = current.agent_id.clone();

        match event.kind {
            EventKind::Claimed => {
                if current_status == "claimed" || current_status == "completed" {
                    return Err(format!(
                        "task {} cannot be claimed from state {}",
                        event.task_id, current_status
                    ));
                }
                if !event.evidence_refs.is_empty() || event.note.is_some() {
                    return Err("claim events cannot include evidence or a note".into());
                }
                for dependency in &spec.depends_on {
                    if tasks
                        .get(dependency)
                        .is_some_and(|dependency_state| dependency_state.status != "completed")
                    {
                        return Err(format!(
                            "task {} cannot be claimed before dependency {} completes",
                            event.task_id, dependency
                        ));
                    }
                }
                let state = tasks
                    .get_mut(&event.task_id)
                    .expect("task progress initialized");
                state.status = "claimed".into();
                state.agent_id = Some(event.agent_id.clone());
                state.attempts += 1;
                state.evidence_refs.clear();
                state.note = None;
            }
            EventKind::Completed => {
                if current_status != "claimed"
                    || current_agent.as_deref() != Some(event.agent_id.as_str())
                {
                    return Err(format!(
                        "task {} can only be completed by its active assignee",
                        event.task_id
                    ));
                }
                if event.evidence_refs.is_empty()
                    || event
                        .evidence_refs
                        .iter()
                        .any(|item| item.trim().is_empty())
                    || event.note.is_some()
                {
                    return Err(
                        "completion requires non-empty evidence references and no note".into(),
                    );
                }
                let state = tasks
                    .get_mut(&event.task_id)
                    .expect("task progress initialized");
                state.status = "completed".into();
                state.evidence_refs = event.evidence_refs.clone();
            }
            EventKind::Failed => {
                if current_status != "claimed"
                    || current_agent.as_deref() != Some(event.agent_id.as_str())
                {
                    return Err(format!(
                        "task {} can only be failed by its active assignee",
                        event.task_id
                    ));
                }
                let note = event
                    .note
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| "failure events require a non-empty note".to_string())?;
                if !event.evidence_refs.is_empty() {
                    return Err("failure events cannot include completion evidence".into());
                }
                let state = tasks
                    .get_mut(&event.task_id)
                    .expect("task progress initialized");
                state.status = "failed".into();
                state.note = Some(note.to_string());
            }
        }
    }

    let completed_tasks = tasks
        .iter()
        .filter(|(_, state)| state.status == "completed")
        .map(|(task_id, _)| task_id.clone())
        .collect();

    Ok(WorkflowProgress {
        workflow_id: workflow.id.clone(),
        event_count: events.len(),
        completed_tasks,
        tasks,
    })
}

pub fn read_events(path: &Path) -> Result<Vec<WorkflowEvent>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let contents =
        fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    contents
        .lines()
        .enumerate()
        .map(|(index, line)| {
            if line.trim().is_empty() {
                return Err(format!(
                    "{}:{}: blank event line",
                    path.display(),
                    index + 1
                ));
            }
            serde_json::from_str(line).map_err(|error| {
                format!(
                    "{}:{}: invalid event JSON: {error}",
                    path.display(),
                    index + 1
                )
            })
        })
        .collect()
}

pub fn ready_tasks(
    workflow: &Workflow,
    events: &[WorkflowEvent],
) -> Result<Vec<String>, String> {
    let progress = replay_events(workflow, events)?;
    Ok(workflow
        .tasks
        .iter()
        .filter(|task| {
            let state = progress
                .tasks
                .get(&task.id)
                .expect("task progress initialized");
            (state.status == "pending" || state.status == "failed")
                && task.depends_on.iter().all(|dependency| {
                    progress
                        .tasks
                        .get(dependency)
                        .is_some_and(|dependency_state| dependency_state.status == "completed")
                })
        })
        .map(|task| task.id.clone())
        .collect())
}

pub fn append_event(
    path: &Path,
    workflow: &Workflow,
    task_id: &str,
    agent_id: &str,
    kind: EventKind,
    evidence_refs: Vec<String>,
    note: Option<String>,
) -> Result<WorkflowProgress, String> {
    let existing = read_events(path)?;
    replay_events(workflow, &existing)?;

    let event = WorkflowEvent {
        sequence: existing.len() as u64 + 1,
        workflow_id: workflow.id.clone(),
        task_id: task_id.to_string(),
        agent_id: agent_id.to_string(),
        kind,
        evidence_refs,
        note,
    };
    let mut candidate = existing;
    candidate.push(event.clone());
    let progress = replay_events(workflow, &candidate)?;

    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    serde_json::to_writer(&mut file, &event).map_err(|error| error.to_string())?;
    file.write_all(b"\n")
        .and_then(|_| file.sync_all())
        .map_err(|error| format!("{}: {error}", path.display()))?;

    Ok(progress)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::{Agent, Task};

    fn workflow() -> Workflow {
        Workflow {
            id: "event-demo".into(),
            agents: vec![
                Agent {
                    id: "p".into(),
                    role: "planner".into(),
                },
                Agent {
                    id: "i".into(),
                    role: "implementer".into(),
                },
                Agent {
                    id: "r".into(),
                    role: "reviewer".into(),
                },
                Agent {
                    id: "t".into(),
                    role: "tester".into(),
                },
            ],
            completed_tasks: vec![],
            tasks: vec![
                Task {
                    id: "plan".into(),
                    title: "Plan".into(),
                    role: "planning".into(),
                    assignee: "p".into(),
                    depends_on: vec![],
                    review_by: None,
                },
                Task {
                    id: "build".into(),
                    title: "Build".into(),
                    role: "implementation".into(),
                    assignee: "i".into(),
                    depends_on: vec!["plan".into()],
                    review_by: Some("r".into()),
                },
                Task {
                    id: "review".into(),
                    title: "Review".into(),
                    role: "review".into(),
                    assignee: "r".into(),
                    depends_on: vec!["build".into()],
                    review_by: None,
                },
                Task {
                    id: "test".into(),
                    title: "Test".into(),
                    role: "testing".into(),
                    assignee: "t".into(),
                    depends_on: vec!["review".into()],
                    review_by: None,
                },
            ],
        }
    }

    fn event(sequence: u64, task_id: &str, agent_id: &str, kind: EventKind) -> WorkflowEvent {
        WorkflowEvent {
            sequence,
            workflow_id: "event-demo".into(),
            task_id: task_id.into(),
            agent_id: agent_id.into(),
            kind,
            evidence_refs: Vec::new(),
            note: None,
        }
    }

    #[test]
    fn replays_claim_and_evidence_backed_completion() {
        let mut events = vec![
            event(1, "plan", "p", EventKind::Claimed),
            event(2, "plan", "p", EventKind::Completed),
        ];
        events[1].evidence_refs = vec!["artifact://plan.md".into()];
        let progress = replay_events(&workflow(), &events).unwrap();
        assert_eq!(progress.tasks["plan"].status, "completed");
        assert_eq!(progress.completed_tasks, vec!["plan"]);
    }

    #[test]
    fn rejects_claim_before_dependencies_complete() {
        let events = vec![event(1, "build", "i", EventKind::Claimed)];
        assert!(replay_events(&workflow(), &events)
            .unwrap_err()
            .contains("before dependency"));
    }

    #[test]
    fn rejects_completion_without_evidence() {
        let events = vec![
            event(1, "plan", "p", EventKind::Claimed),
            event(2, "plan", "p", EventKind::Completed),
        ];
        assert!(replay_events(&workflow(), &events)
            .unwrap_err()
            .contains("completion requires"));
    }

    #[test]
    fn allows_retry_after_failure() {
        let events = vec![
            event(1, "plan", "p", EventKind::Claimed),
            {
                let mut failed = event(2, "plan", "p", EventKind::Failed);
                failed.note = Some("transient failure".into());
                failed
            },
            event(3, "plan", "p", EventKind::Claimed),
        ];
        let progress = replay_events(&workflow(), &events).unwrap();
        assert_eq!(progress.tasks["plan"].status, "claimed");
        assert_eq!(progress.tasks["plan"].attempts, 2);
    }

    #[test]
    fn rejects_sequence_gaps() {
        let events = vec![event(2, "plan", "p", EventKind::Claimed)];
        assert!(replay_events(&workflow(), &events)
            .unwrap_err()
            .contains("sequence mismatch"));
    }

    #[test]
    fn event_frontier_advances_after_evidence_backed_completion() {
        let mut completed = event(2, "plan", "p", EventKind::Completed);
        completed.evidence_refs = vec!["artifact://plan.md".into()];
        let events = vec![event(1, "plan", "p", EventKind::Claimed), completed];
        assert_eq!(ready_tasks(&workflow(), &events).unwrap(), vec!["build"]);
    }

    #[test]
    fn rejects_events_from_an_unassigned_agent() {
        let events = vec![event(1, "plan", "i", EventKind::Claimed)];
        assert!(replay_events(&workflow(), &events)
            .unwrap_err()
            .contains("not assigned"));
    }

    #[test]
    fn event_log_is_the_only_completion_source() {
        let mut flow = workflow();
        flow.completed_tasks = vec!["plan".into()];
        assert!(replay_events(&flow, &[])
            .unwrap_err()
            .contains("replay is the source of truth"));
    }

    #[test]
    fn appends_and_replays_jsonl_events() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "harness-arena-events-{}-{}.jsonl",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let flow = workflow();

        append_event(&path, &flow, "plan", "p", EventKind::Claimed, vec![], None).unwrap();
        let progress = append_event(
            &path,
            &flow,
            "plan",
            "p",
            EventKind::Completed,
            vec!["artifact://plan.md".into()],
            None,
        )
        .unwrap();

        let events = read_events(&path).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(progress.tasks["plan"].status, "completed");
        assert_eq!(
            replay_events(&flow, &events).unwrap().completed_tasks,
            vec!["plan"]
        );

        fs::remove_file(path).unwrap();
    }
}
