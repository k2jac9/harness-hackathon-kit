use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u16 = 1;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerRequest {
    pub protocol_version: u16,
    pub request_id: String,
    pub workflow_id: String,
    pub task_id: String,
    pub agent: WorkerIdentity,
    pub title: String,
    pub instructions: String,
    #[serde(default)]
    pub input_artifacts: Vec<ArtifactRef>,
    pub deadline_unix_ms: u64,
    pub resources: ResourceLimits,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerIdentity {
    pub id: String,
    pub role: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceLimits {
    pub cpu_millis: u32,
    pub memory_bytes: u64,
    pub wall_time_ms: u64,
    pub max_output_bytes: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRef {
    pub uri: String,
    pub digest: String,
    pub media_type: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerResponse {
    pub protocol_version: u16,
    pub request_id: String,
    pub workflow_id: String,
    pub task_id: String,
    pub agent_id: String,
    pub status: WorkerStatus,
    #[serde(default)]
    pub output_artifacts: Vec<ArtifactRef>,
    #[serde(default)]
    pub evidence: Vec<Evidence>,
    pub started_at_unix_ms: u64,
    pub finished_at_unix_ms: u64,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    pub kind: EvidenceKind,
    pub description: String,
    pub artifact: ArtifactRef,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    Patch,
    TestReport,
    Review,
    BuildLog,
    Benchmark,
    Other,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkerStatus {
    Succeeded,
    Failed,
    Cancelled,
}

impl ArtifactRef {
    pub fn validate(&self) -> Result<(), String> {
        let uri = self.uri.trim();
        if uri.is_empty() || uri.chars().any(char::is_whitespace) {
            return Err("artifact URI must be non-empty and contain no whitespace".into());
        }
        let scheme_allowed = uri.starts_with("artifact://") || uri.starts_with("https://");
        if !scheme_allowed {
            return Err("artifact URI must use artifact:// or https://".into());
        }
        if uri.contains('\\') || uri.split('/').any(|part| part == "..") {
            return Err("artifact URI must not contain path traversal segments".into());
        }
        if self.digest.len() != 71
            || !self.digest.starts_with("sha256:")
            || !self.digest[7..]
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(
                "artifact digest must be sha256 followed by 64 lowercase hex characters".into(),
            );
        }
        if !self.media_type.contains('/')
            || self.media_type.starts_with('/')
            || self.media_type.ends_with('/')
            || self.media_type.chars().any(char::is_whitespace)
        {
            return Err("artifact media_type must be a valid type/subtype value".into());
        }
        Ok(())
    }
}

impl WorkerRequest {
    pub fn validate(&self) -> Result<(), String> {
        if self.protocol_version != PROTOCOL_VERSION {
            return Err(format!(
                "unsupported protocol version: {}",
                self.protocol_version
            ));
        }
        for (name, value) in [
            ("request_id", self.request_id.as_str()),
            ("workflow_id", self.workflow_id.as_str()),
            ("task_id", self.task_id.as_str()),
            ("agent.id", self.agent.id.as_str()),
            ("agent.role", self.agent.role.as_str()),
            ("title", self.title.as_str()),
            ("instructions", self.instructions.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(format!("{name} must be non-empty"));
            }
        }
        if self.deadline_unix_ms == 0 {
            return Err("deadline_unix_ms must be greater than zero".into());
        }
        if self.resources.cpu_millis == 0
            || self.resources.memory_bytes == 0
            || self.resources.wall_time_ms == 0
            || self.resources.max_output_bytes == 0
        {
            return Err("all resource limits must be greater than zero".into());
        }
        if self.resources.wall_time_ms > 86_400_000 {
            return Err("wall_time_ms must not exceed 24 hours".into());
        }
        for artifact in &self.input_artifacts {
            artifact.validate()?;
        }
        Ok(())
    }
}

impl WorkerResponse {
    pub fn validate(&self, request: &WorkerRequest) -> Result<(), String> {
        if self.protocol_version != PROTOCOL_VERSION {
            return Err(format!(
                "unsupported protocol version: {}",
                self.protocol_version
            ));
        }
        if self.request_id != request.request_id
            || self.workflow_id != request.workflow_id
            || self.task_id != request.task_id
            || self.agent_id != request.agent.id
        {
            return Err("response correlation fields do not match the request".into());
        }
        if self.started_at_unix_ms == 0 || self.finished_at_unix_ms < self.started_at_unix_ms {
            return Err("response timestamps are invalid".into());
        }
        if self.finished_at_unix_ms > request.deadline_unix_ms {
            return Err("response finished after the request deadline".into());
        }
        if self.finished_at_unix_ms - self.started_at_unix_ms > request.resources.wall_time_ms {
            return Err("response exceeded wall_time_ms".into());
        }
        let mut output_bytes = 0_u64;
        for artifact in &self.output_artifacts {
            artifact.validate()?;
            output_bytes = output_bytes
                .checked_add(artifact.size_bytes)
                .ok_or_else(|| "total output artifact size overflowed".to_string())?;
        }
        if output_bytes > request.resources.max_output_bytes {
            return Err("response output artifacts exceed max_output_bytes".into());
        }
        for evidence in &self.evidence {
            if evidence.description.trim().is_empty() {
                return Err("evidence description must be non-empty".into());
            }
            evidence.artifact.validate()?;
            if evidence.artifact.size_bytes > request.resources.max_output_bytes {
                return Err("evidence artifact exceeds max_output_bytes".into());
            }
        }
        match &self.status {
            WorkerStatus::Succeeded => {
                if self.output_artifacts.is_empty() && self.evidence.is_empty() {
                    return Err(
                        "successful response must include an output artifact or evidence".into(),
                    );
                }
                if self
                    .error
                    .as_ref()
                    .is_some_and(|message| !message.trim().is_empty())
                {
                    return Err("successful response must not include an error".into());
                }
            }
            WorkerStatus::Failed => {
                if !self
                    .error
                    .as_ref()
                    .is_some_and(|message| !message.trim().is_empty())
                {
                    return Err("failed response must include a non-empty error".into());
                }
            }
            WorkerStatus::Cancelled => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn artifact(uri: &str) -> ArtifactRef {
        ArtifactRef {
            uri: uri.into(),
            digest: format!("sha256:{}", "a".repeat(64)),
            media_type: "application/json".into(),
            size_bytes: 12,
        }
    }

    fn request() -> WorkerRequest {
        WorkerRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: "req-1".into(),
            workflow_id: "workflow-1".into(),
            task_id: "task-1".into(),
            agent: WorkerIdentity {
                id: "worker-1".into(),
                role: "implementer".into(),
            },
            title: "Implement feature".into(),
            instructions: "Implement the requested change and report evidence.".into(),
            input_artifacts: vec![artifact("artifact://inputs/spec.json")],
            deadline_unix_ms: 2_000,
            resources: ResourceLimits {
                cpu_millis: 2_000,
                memory_bytes: 1_073_741_824,
                wall_time_ms: 60_000,
                max_output_bytes: 10_000_000,
            },
        }
    }

    fn response() -> WorkerResponse {
        WorkerResponse {
            protocol_version: PROTOCOL_VERSION,
            request_id: "req-1".into(),
            workflow_id: "workflow-1".into(),
            task_id: "task-1".into(),
            agent_id: "worker-1".into(),
            status: WorkerStatus::Succeeded,
            output_artifacts: vec![artifact("artifact://outputs/patch.diff")],
            evidence: vec![Evidence {
                kind: EvidenceKind::Patch,
                description: "Produced implementation patch".into(),
                artifact: artifact("artifact://outputs/patch.diff"),
            }],
            started_at_unix_ms: 1_000,
            finished_at_unix_ms: 1_500,
            error: None,
        }
    }

    #[test]
    fn accepts_valid_request_and_correlated_response() {
        let request = request();
        request.validate().unwrap();
        response().validate(&request).unwrap();
    }

    #[test]
    fn rejects_unsupported_protocol_version() {
        let mut request = request();
        request.protocol_version = 2;
        assert!(request
            .validate()
            .unwrap_err()
            .contains("unsupported protocol"));
    }

    #[test]
    fn rejects_local_file_and_path_traversal_artifacts() {
        assert!(artifact("file:///etc/passwd").validate().is_err());
        assert!(artifact("artifact://bucket/../secret").validate().is_err());
    }

    #[test]
    fn rejects_invalid_digest() {
        let mut item = artifact("artifact://outputs/file");
        item.digest = "sha256:not-a-hash".into();
        assert!(item.validate().unwrap_err().contains("digest"));
    }

    #[test]
    fn rejects_response_for_another_request() {
        let request = request();
        let mut response = response();
        response.request_id = "different".into();
        assert!(response
            .validate(&request)
            .unwrap_err()
            .contains("correlation"));
    }

    #[test]
    fn rejects_success_without_evidence_or_artifacts() {
        let request = request();
        let mut response = response();
        response.output_artifacts.clear();
        response.evidence.clear();
        assert!(response
            .validate(&request)
            .unwrap_err()
            .contains("must include"));
    }

    #[test]
    fn rejects_execution_longer_than_wall_time_limit() {
        let mut request = request();
        request.deadline_unix_ms = 100_000;
        let mut response = response();
        response.finished_at_unix_ms =
            response.started_at_unix_ms + request.resources.wall_time_ms + 1;
        assert!(response
            .validate(&request)
            .unwrap_err()
            .contains("wall_time_ms"));
    }

    #[test]
    fn rejects_output_larger_than_request_limit() {
        let request = request();
        let mut response = response();
        response.output_artifacts[0].size_bytes = request.resources.max_output_bytes + 1;
        assert!(response
            .validate(&request)
            .unwrap_err()
            .contains("max_output_bytes"));
    }

    #[test]
    fn rejects_response_after_deadline() {
        let request = request();
        let mut response = response();
        response.finished_at_unix_ms = 2_001;
        assert!(response
            .validate(&request)
            .unwrap_err()
            .contains("deadline"));
    }

    #[test]
    fn rejects_unknown_json_fields() {
        let json = r#"{"protocol_version":1,"unexpected":true}"#;
        assert!(serde_json::from_str::<WorkerIdentity>(json).is_err());
    }
}
