use crate::{
    coordination::Workflow,
    event_log::{self, EventKind, WorkflowEvent, WorkflowProgress},
};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const DEFAULT_LEASE_MS: i64 = 300_000;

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
                    ON workflow_events(workflow_id, sequence);
                CREATE TABLE IF NOT EXISTS task_leases (
                    workflow_id TEXT NOT NULL,
                    task_id TEXT NOT NULL,
                    agent_id TEXT NOT NULL,
                    expires_at_ms INTEGER NOT NULL,
                    PRIMARY KEY (workflow_id, task_id)
                );",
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

    fn now_ms() -> Result<i64, String> {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| format!("system clock precedes Unix epoch: {error}"))?;
        i64::try_from(elapsed.as_millis()).map_err(|_| "system clock overflow".to_string())
    }

    fn insert_event(transaction: &Transaction<'_>, event: &WorkflowEvent) -> Result<(), String> {
        let event_json =
            serde_json::to_string(event).map_err(|error| format!("encode event: {error}"))?;
        let sequence = i64::try_from(event.sequence)
            .map_err(|_| "workflow event sequence exceeds SQLite integer range".to_string())?;
        transaction
            .execute(
                "INSERT INTO workflow_events (workflow_id, sequence, event_json)
                 VALUES (?1, ?2, ?3)",
                params![event.workflow_id, sequence, event_json],
            )
            .map_err(|error| format!("append workflow event: {error}"))?;
        Ok(())
    }

    fn reconcile_expired_leases(
        transaction: &Transaction<'_>,
        workflow: &Workflow,
    ) -> Result<(), String> {
        let now = Self::now_ms()?;
        let expired = {
            let mut statement = transaction
                .prepare(
                    "SELECT task_id, agent_id FROM task_leases
                     WHERE workflow_id = ?1 AND expires_at_ms <= ?2",
                )
                .map_err(|error| format!("prepare expired lease query: {error}"))?;
            let rows = statement
                .query_map(params![workflow.id, now], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|error| format!("query expired leases: {error}"))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| format!("read expired leases: {error}"))?
        };

        let mut events = Self::load_events(transaction, &workflow.id)?;
        let mut progress = event_log::replay_events(workflow, &events)?;
        for (task_id, agent_id) in expired {
            let active = progress.tasks.get(&task_id).is_some_and(|state| {
                state.status == "claimed" && state.agent_id.as_deref() == Some(agent_id.as_str())
            });
            if active {
                let sequence = u64::try_from(events.len())
                    .ok()
                    .and_then(|count| count.checked_add(1))
                    .ok_or_else(|| "workflow event sequence overflow".to_string())?;
                let event = WorkflowEvent {
                    sequence,
                    workflow_id: workflow.id.clone(),
                    task_id: task_id.clone(),
                    agent_id,
                    kind: EventKind::Failed,
                    evidence_refs: Vec::new(),
                    note: Some("lease expired before task completion".into()),
                };
                let mut candidate = events.clone();
                candidate.push(event.clone());
                progress = event_log::replay_events(workflow, &candidate)?;
                Self::insert_event(transaction, &event)?;
                events.push(event);
            }
            transaction
                .execute(
                    "DELETE FROM task_leases WHERE workflow_id = ?1 AND task_id = ?2",
                    params![workflow.id, task_id],
                )
                .map_err(|error| format!("remove expired task lease: {error}"))?;
        }
        Ok(())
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
        Self::reconcile_expired_leases(&transaction, workflow)?;

        let existing = Self::load_events(&transaction, &workflow.id)?;
        event_log::replay_events(workflow, &existing)?;
        match kind {
            EventKind::Claimed => {
                let lease: Option<(String, i64)> = transaction
                    .query_row(
                        "SELECT agent_id, expires_at_ms FROM task_leases
                         WHERE workflow_id = ?1 AND task_id = ?2",
                        params![workflow.id, task_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(|error| format!("read existing task lease: {error}"))?;
                if lease.is_some() {
                    return Err(format!("task {task_id} already has an active lease"));
                }
            }
            EventKind::Completed | EventKind::Failed => {
                let lease: Option<(String, i64)> = transaction
                    .query_row(
                        "SELECT agent_id, expires_at_ms FROM task_leases
                         WHERE workflow_id = ?1 AND task_id = ?2",
                        params![workflow.id, task_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(|error| format!("read active task lease: {error}"))?;
                let now = Self::now_ms()?;
                if !lease.is_some_and(|(owner, expiry)| owner == agent_id && expiry > now) {
                    return Err(format!(
                        "agent {agent_id} has no unexpired lease for task {task_id}"
                    ));
                }
            }
        }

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
        Self::insert_event(&transaction, &event)?;

        match kind {
            EventKind::Claimed => {
                let expires_at = Self::now_ms()?
                    .checked_add(DEFAULT_LEASE_MS)
                    .ok_or_else(|| "task lease expiry overflow".to_string())?;
                transaction
                    .execute(
                        "INSERT INTO task_leases (workflow_id, task_id, agent_id, expires_at_ms)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![workflow.id, task_id, agent_id, expires_at],
                    )
                    .map_err(|error| format!("create task lease: {error}"))?;
            }
            EventKind::Completed | EventKind::Failed => {
                transaction
                    .execute(
                        "DELETE FROM task_leases WHERE workflow_id = ?1 AND task_id = ?2",
                        params![workflow.id, task_id],
                    )
                    .map_err(|error| format!("release task lease: {error}"))?;
            }
        }

        transaction
            .commit()
            .map_err(|error| format!("commit workflow event: {error}"))?;
        Ok(progress)
    }

    pub fn heartbeat(
        &self,
        workflow: &Workflow,
        task_id: &str,
        agent_id: &str,
    ) -> Result<i64, String> {
        let mut connection = self.connect()?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("begin heartbeat transaction: {error}"))?;
        Self::reconcile_expired_leases(&transaction, workflow)?;
        let now = Self::now_ms()?;
        let expires_at = now
            .checked_add(DEFAULT_LEASE_MS)
            .ok_or_else(|| "task lease expiry overflow".to_string())?;
        let updated = transaction
            .execute(
                "UPDATE task_leases SET expires_at_ms = ?1
                 WHERE workflow_id = ?2 AND task_id = ?3
                   AND agent_id = ?4 AND expires_at_ms > ?5",
                params![expires_at, workflow.id, task_id, agent_id, now],
            )
            .map_err(|error| format!("extend task lease: {error}"))?;
        if updated != 1 {
            return Err(format!(
                "agent {agent_id} has no unexpired lease for task {task_id}"
            ));
        }
        transaction
            .commit()
            .map_err(|error| format!("commit heartbeat: {error}"))?;
        Ok(expires_at)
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
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("begin workflow read: {error}"))?;
        Self::reconcile_expired_leases(&transaction, workflow)?;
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
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("begin workflow read: {error}"))?;
        Self::reconcile_expired_leases(&transaction, workflow)?;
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
    fn heartbeat_extends_active_lease() {
        let path = database_path();
        let workflow = workflow();
        let store = WorkflowStore::open(&path).unwrap();
        store.claim(&workflow, "plan", "p").unwrap();
        let expiry = store.heartbeat(&workflow, "plan", "p").unwrap();
        assert!(expiry > WorkflowStore::now_ms().unwrap());
        assert!(store
            .complete(&workflow, "plan", "p", vec!["artifact://plan.md".into()])
            .is_ok());
        drop(store);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("db-wal"));
        let _ = fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn expired_lease_is_failed_and_task_becomes_claimable() {
        let path = database_path();
        let workflow = workflow();
        let store = WorkflowStore::open(&path).unwrap();
        store.claim(&workflow, "plan", "p").unwrap();
        let connection = store.connect().unwrap();
        connection
            .execute(
                "UPDATE task_leases SET expires_at_ms = 0
                 WHERE workflow_id = ?1 AND task_id = ?2",
                params![workflow.id, "plan"],
            )
            .unwrap();
        drop(connection);

        assert_eq!(store.ready_tasks(&workflow).unwrap(), vec!["plan"]);
        let progress = store.replay(&workflow).unwrap();
        assert_eq!(progress.tasks["plan"].status, "failed");
        assert_eq!(
            progress.tasks["plan"].note.as_deref(),
            Some("lease expired before task completion")
        );
        assert!(store.claim(&workflow, "plan", "p").is_ok());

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
