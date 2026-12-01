use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Debug, Deserialize)]
pub struct Workflow {
    pub id: String,
    pub agents: Vec<Agent>,
    pub tasks: Vec<Task>,
    #[serde(default)]
    pub completed_tasks: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct Agent {
    pub id: String,
    pub role: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Task {
    pub id: String,
    pub title: String,
    pub role: String,
    pub assignee: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub review_by: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct WorkflowStatus {
    pub workflow_id: String,
    pub topological_order: Vec<String>,
    pub ready_tasks: Vec<String>,
    pub task_count: usize,
}

pub fn validate(workflow: &Workflow) -> Result<WorkflowStatus, String> {
    if workflow.id.trim().is_empty() || workflow.agents.is_empty() || workflow.tasks.is_empty() {
        return Err("workflow id, agents, and tasks must be non-empty".into());
    }

    let mut agents = HashMap::new();
    for agent in &workflow.agents {
        if agent.id.trim().is_empty()
            || !["planner", "implementer", "reviewer", "tester"].contains(&agent.role.as_str())
        {
            return Err(format!("invalid agent id or role: {}", agent.id));
        }
        if agents
            .insert(agent.id.as_str(), agent.role.as_str())
            .is_some()
        {
            return Err(format!("duplicate agent id: {}", agent.id));
        }
    }

    let mut tasks = HashMap::new();
    for task in &workflow.tasks {
        if task.id.trim().is_empty() || task.title.trim().is_empty() {
            return Err("task id and title must be non-empty".into());
        }
        if !["planning", "implementation", "review", "testing"].contains(&task.role.as_str()) {
            return Err(format!("unsupported task role: {}", task.role));
        }
        let assigned_role = agents
            .get(task.assignee.as_str())
            .ok_or_else(|| format!("unknown assignee {} on task {}", task.assignee, task.id))?;
        let expected_role = match task.role.as_str() {
            "planning" => "planner",
            "implementation" => "implementer",
            "review" => "reviewer",
            "testing" => "tester",
            _ => unreachable!(),
        };
        if *assigned_role != expected_role {
            return Err(format!(
                "assignee {} has role {}, expected {} for task {}",
                task.assignee, assigned_role, expected_role, task.id
            ));
        }
        if tasks.insert(task.id.as_str(), task).is_some() {
            return Err(format!("duplicate task id: {}", task.id));
        }
    }

    let completed: HashSet<&str> = workflow
        .completed_tasks
        .iter()
        .map(String::as_str)
        .collect();
    if completed.len() != workflow.completed_tasks.len() {
        return Err("completed task list contains duplicates".into());
    }
    for completed_id in &completed {
        if !tasks.contains_key(completed_id) {
            return Err(format!("unknown completed task: {}", completed_id));
        }
    }

    let mut indegree: HashMap<&str, usize> = workflow
        .tasks
        .iter()
        .map(|task| (task.id.as_str(), 0))
        .collect();
    let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();

    for task in &workflow.tasks {
        let mut seen = HashSet::new();
        for dependency in &task.depends_on {
            if dependency == &task.id || !seen.insert(dependency.as_str()) {
                return Err(format!("self or duplicate dependency on task {}", task.id));
            }
            if !tasks.contains_key(dependency.as_str()) {
                return Err(format!(
                    "unknown dependency {} on task {}",
                    dependency, task.id
                ));
            }
            *indegree.get_mut(task.id.as_str()).expect("task indexed") += 1;
            dependents
                .entry(dependency.as_str())
                .or_default()
                .push(task.id.as_str());
        }

        if let Some(reviewer) = &task.review_by {
            let reviewer_role = agents
                .get(reviewer.as_str())
                .ok_or_else(|| format!("unknown reviewer {} on task {}", reviewer, task.id))?;
            if *reviewer_role != "reviewer" || reviewer == &task.assignee {
                return Err(format!(
                    "reviewer must be a distinct reviewer agent for task {}",
                    task.id
                ));
            }
        }

        if completed.contains(task.id.as_str())
            && task
                .depends_on
                .iter()
                .any(|dependency| !completed.contains(dependency.as_str()))
        {
            return Err(format!(
                "completed task {} has incomplete dependencies",
                task.id
            ));
        }
        if task.role == "implementation" && task.review_by.is_none() {
            return Err(format!(
                "implementation task {} requires independent review",
                task.id
            ));
        }
        if task.role == "testing"
            && !task.depends_on.iter().any(|dependency| {
                tasks
                    .get(dependency.as_str())
                    .is_some_and(|dependency_task| dependency_task.role == "review")
            })
        {
            return Err(format!(
                "testing task {} must depend on a review task",
                task.id
            ));
        }

        if task.role == "implementation" {
            let reviewer = task.review_by.as_deref().expect("checked above");
            let has_review_gate = workflow.tasks.iter().any(|candidate| {
                candidate.role == "review"
                    && candidate.assignee == reviewer
                    && candidate
                        .depends_on
                        .iter()
                        .any(|dependency| dependency == &task.id)
            });
            if !has_review_gate {
                return Err(format!(
                    "implementation task {} needs a dependent review task assigned to {}",
                    task.id, reviewer
                ));
            }
        }
    }

    let ready_tasks: Vec<String> = workflow
        .tasks
        .iter()
        .filter(|task| {
            !completed.contains(task.id.as_str())
                && task
                    .depends_on
                    .iter()
                    .all(|dependency| completed.contains(dependency.as_str()))
        })
        .map(|task| task.id.clone())
        .collect();
    let mut queue: VecDeque<&str> = workflow
        .tasks
        .iter()
        .filter(|task| indegree.get(task.id.as_str()) == Some(&0))
        .map(|task| task.id.as_str())
        .collect();
    let mut order = Vec::with_capacity(workflow.tasks.len());

    while let Some(id) = queue.pop_front() {
        order.push(id.to_string());
        if let Some(children) = dependents.get(id) {
            for child in children {
                let degree = indegree.get_mut(child).expect("dependent indexed");
                *degree -= 1;
                if *degree == 0 {
                    queue.push_back(child);
                }
            }
        }
    }

    if order.len() != workflow.tasks.len() {
        return Err("workflow dependency graph contains a cycle".into());
    }

    Ok(WorkflowStatus {
        workflow_id: workflow.id.clone(),
        topological_order: order,
        ready_tasks,
        task_count: workflow.tasks.len(),
    })
}

pub fn ready_tasks(workflow: &Workflow) -> Result<Vec<String>, String> {
    let status = validate(workflow)?;
    Ok(status.ready_tasks)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workflow() -> Workflow {
        Workflow {
            id: "demo".into(),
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

    #[test]
    fn produces_dependency_order_and_initial_frontier() {
        let status = validate(&workflow()).unwrap();
        assert_eq!(
            status.topological_order,
            vec!["plan", "build", "review", "test"]
        );
        assert_eq!(status.ready_tasks, vec!["plan"]);
    }

    #[test]
    fn advances_ready_frontier_after_completion() {
        let mut flow = workflow();
        flow.completed_tasks = vec!["plan".into()];
        assert_eq!(ready_tasks(&flow).unwrap(), vec!["build"]);
    }

    #[test]
    fn rejects_completed_task_with_incomplete_dependency() {
        let mut flow = workflow();
        flow.completed_tasks = vec!["build".into()];
        assert!(validate(&flow)
            .unwrap_err()
            .contains("incomplete dependencies"));
    }

    #[test]
    fn rejects_duplicate_completed_task_ids() {
        let mut flow = workflow();
        flow.completed_tasks = vec!["plan".into(), "plan".into()];
        assert!(validate(&flow).unwrap_err().contains("duplicates"));
    }

    #[test]
    fn rejects_implementation_without_independent_review() {
        let mut flow = workflow();
        flow.tasks[1].review_by = None;
        assert!(validate(&flow)
            .unwrap_err()
            .contains("requires independent review"));
    }

    #[test]
    fn rejects_missing_review_task_gate() {
        let mut flow = workflow();
        flow.tasks.remove(2);
        flow.tasks[2].depends_on = vec!["build".into()];
        assert!(validate(&flow)
            .unwrap_err()
            .contains("needs a dependent review task"));
    }

    #[test]
    fn rejects_testing_before_review() {
        let mut flow = workflow();
        flow.tasks[3].depends_on = vec!["build".into()];
        assert!(validate(&flow)
            .unwrap_err()
            .contains("must depend on a review task"));
    }

    #[test]
    fn rejects_dependency_cycles() {
        let mut flow = workflow();
        flow.tasks[0].depends_on = vec!["test".into()];
        assert!(validate(&flow).unwrap_err().contains("cycle"));
    }

    #[test]
    fn rejects_self_review() {
        let mut flow = workflow();
        flow.tasks[1].review_by = Some("i".into());
        assert!(validate(&flow).unwrap_err().contains("distinct reviewer"));
    }
}
