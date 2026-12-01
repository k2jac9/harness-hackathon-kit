use crate::{
    coordination::Workflow,
    event_log::{self, EventKind, WorkflowEvent, WorkflowProgress},
};
use rusqlite::{params, Connection, Transaction, TransactionBehavior};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub struct WorkflowStore {
    path: PathBuf,
}

impl WorkflowStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
        }

        let store = Self { path };
        let connection = store.connect()?;
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS workflow_events (
                    workflow_id TEXT NOT NULL,
                    sequence INTEGER NOT NULL,
                    event_json TEXT NOT NULL,
                    PRIMARY KEY (workflow_id, sequence)
                );
                CREATE INDEX IF NOT EXISTS workflow_events_by_workflow
                    ON workflow_events(workflow_id, sequence);",
            )
            .map_err(|error| format!("initialize workflow store: {error}"))?;
        Ok(store)
    }

    fn connect(&self) -> Result<Connection, String> {
        let connection = Connection::open(&self.path)
            .map_err(|error| format!("{}: {error}", self.path.display()))?;
        connection
            .busy_timeout(Duration::from_secs(10))
            .map_err(|error| format!("configure SQLite busy timeout: {error}"))?;
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(|error| format!("enable SQLite WAL: {error}"))?;
        connection
            .pragma_update(None, "synchronous", "FULL")
            .map_err(|error| format!("configure SQLite durability: {error}"))?;
        Ok(connection)
    }

    fn load_events(
        transaction: &Transaction<'_>,
        workflow_id: &str,
    ) -> Result<Vec<WorkflowEvent>, String> {
        let mut statement = transaction
            .prepare(
                "SELECT event_json FROM workflow_events
                 WHERE workflow_id = ?1 ORDER BY sequence ASC",
            )
            .map_err(|error| format!("prepare event query: {error}"))?;
        let rows = statement
            .query_map(params![workflow_id], |row| row.get::<_, String>(0))
            .map_err(|error| format!("query workflow events: {error}"))?;

        rows.map(|row| {
            let json = row.map_err(|error| format!("read workflow event: {error}"))?;
            serde_json::from_str(&json).map_err(|error| format!("decode workflow event: {error}"))
        })
        .collect()
    }

    fn append(
        &self,
        workflow: &Workflow,
        task_id: &str,
        agent_id: &str,
        kind: EventKind,
        evidence_refs: Vec<String>,
        note: Option<String>,
    ) -> Result<WorkflowProgress, String> {
        let mut connection = self.connect()?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("begin workflow transaction: {error}"))?;

        let existing = Self::load_events(&transaction, &workflow.id)?;
        event_log::replay_events(workflow, &existing)?;
        let sequence = u64::try_from(existing.len())
            .ok()
            .and_then(|count| count.checked_add(1))
            .ok_or_else(|| "workflow event sequence overflow".to_string())?;

        let event = WorkflowEvent {
            sequence,
            workflow_id: workflow.id.clone(),
            task_id: task_id.to_string(),
            agent_id: agent_id.to_string(),
            kind,
            evidence_refs,
            note,
        };
        let mut candidate = existing;
        candidate.push(event.clone());
        let progress = event_log::replay_events(workflow, &candidate)?;
        let event_json =
            serde_json::to_string(&event).map_err(|error| format!("encode event: {error}"))?;
        let sequence = i64::try_from(sequence)
            .map_err(|_| "workflow event sequence exceeds SQLite integer range".to_string())?;

        transaction
            .execute(
                "INSERT INTO workflow_events (workflow_id, sequence, event_json)
                 VALUES (?1, ?2, ?3)",
                params![workflow.id, sequence, event_json],
            )
            .map_err(|error| format!("append workflow event: {error}"))?;
        transaction
            .commit()
            .map_err(|error| format!("commit workflow event: {error}"))?;

        Ok(progress)
    }

    pub fn claim(
        &self,
        workflow: &Workflow,
        task_id: &str,
        agent_id: &str,
    ) -> Result<WorkflowProgress, String> {
        self.append(
            workflow,
            task_id,
            agent_id,
            EventKind::Claimed,
            Vec::new(),
            None,
        )
    }

    pub fn complete(
        &self,
        workflow: &Workflow,
        task_id: &str,
        agent_id: &str,
        evidence_refs: Vec<String>,
    ) -> Result<WorkflowProgress, String> {
        self.append(
            workflow,
            task_id,
            agent_id,
            EventKind::Completed,
            evidence_refs,
            None,
        )
    }

    pub fn fail(
        &self,
        workflow: &Workflow,
        task_id: &str,
        agent_id: &str,
        reason: String,
    ) -> Result<WorkflowProgress, String> {
        self.append(
            workflow,
            task_id,
            agent_id,
            EventKind::Failed,
            Vec::new(),
            Some(reason),
        )
    }

    pub fn replay(&self, workflow: &Workflow) -> Result<WorkflowProgress, String> {
        let mut connection = self.connect()?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(|error| format!("begin workflow read: {error}"))?;
        let events = Self::load_events(&transaction, &workflow.id)?;
        let progress = event_log::replay_events(workflow, &events)?;
        transaction
            .commit()
            .map_err(|error| format!("finish workflow read: {error}"))?;
        Ok(progress)
    }

    pub fn ready_tasks(&self, workflow: &Workflow) -> Result<Vec<String>, String> {
        let mut connection = self.connect()?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(|error| format!("begin workflow read: {error}"))?;
        let events = Self::load_events(&transaction, &workflow.id)?;
        let ready = event_log::ready_tasks(workflow, &events)?;
        transaction
            .commit()
            .map_err(|error| format!("finish workflow read: {error}"))?;
        Ok(ready)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::{Agent, Task};
    use std::{
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Barrier,
        },
        thread,
    };

    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

    fn database_path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "harness-arena-sqlite-{}-{}.db",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn workflow() -> Workflow {
        Workflow {
            id: "sqlite-demo".into(),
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
            completed_tasks: vec![],
        }
    }

    #[test]
    fn persists_events_and_reconstructs_progress() {
        let path = database_path();
        let workflow = workflow();
        let store = WorkflowStore::open(&path).unwrap();
        store.claim(&workflow, "plan", "p").unwrap();
        let progress = store
            .complete(&workflow, "plan", "p", vec!["artifact://plan.md".into()])
            .unwrap();
        assert_eq!(progress.tasks["plan"].status, "completed");

        let reopened = WorkflowStore::open(&path).unwrap();
        assert_eq!(
            reopened.replay(&workflow).unwrap().completed_tasks,
            vec!["plan"]
        );
        assert_eq!(reopened.ready_tasks(&workflow).unwrap(), vec!["build"]);

        drop(reopened);
        drop(store);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("db-wal"));
        let _ = fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn concurrent_claims_are_serialized_and_only_one_wins() {
        let path = database_path();
        let workflow = Arc::new(workflow());
        WorkflowStore::open(&path).unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let mut workers = Vec::new();

        for _ in 0..2 {
            let path = path.clone();
            let workflow = Arc::clone(&workflow);
            let barrier = Arc::clone(&barrier);
            workers.push(thread::spawn(move || {
                let store = WorkflowStore::open(path).unwrap();
                barrier.wait();
                store.claim(&workflow, "plan", "p")
            }));
        }

        barrier.wait();
        let outcomes: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();
        assert_eq!(outcomes.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(outcomes.iter().filter(|result| result.is_err()).count(), 1);

        let store = WorkflowStore::open(&path).unwrap();
        assert_eq!(store.replay(&workflow).unwrap().event_count, 1);
        drop(store);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("db-wal"));
        let _ = fs::remove_file(path.with_extension("db-shm"));
    }
}
