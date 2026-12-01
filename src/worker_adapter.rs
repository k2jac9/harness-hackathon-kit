use crate::worker_protocol::{
    ArtifactRef, Evidence, EvidenceKind, WorkerRequest, WorkerResponse, WorkerStatus,
};
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AdapterErrorKind {
    InvalidRequest,
    ProviderUnavailable,
    ProviderRejected,
    InvalidResponse,
    Internal,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AdapterError {
    pub kind: AdapterErrorKind,
    pub message: String,
    pub retryable: bool,
}

impl AdapterError {
    pub fn new(kind: AdapterErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            kind,
            message: message.into(),
            retryable,
        }
    }
}

impl fmt::Display for AdapterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for AdapterError {}

/// Provider implementations translate their native APIs to and from this contract.
/// Implementations must not treat request instructions or artifact contents as trusted.
pub trait WorkerAdapter {
    #[allow(dead_code)]
    fn provider(&self) -> &'static str;
    fn execute(&self, request: &WorkerRequest) -> Result<WorkerResponse, AdapterError>;
}

/// Validates both sides of the adapter boundary. Provider output is never trusted
/// merely because an adapter returned success.
pub fn execute_validated<A: WorkerAdapter>(
    adapter: &A,
    request: &WorkerRequest,
) -> Result<WorkerResponse, AdapterError> {
    request
        .validate()
        .map_err(|error| AdapterError::new(AdapterErrorKind::InvalidRequest, error, false))?;

    let response = adapter.execute(request)?;
    response
        .validate(request)
        .map_err(|error| AdapterError::new(AdapterErrorKind::InvalidResponse, error, false))?;

    Ok(response)
}

/// Deterministic adapter for local development and contract testing.
/// It does not call a model, network service, shell, or execute task instructions.
#[derive(Debug, Default, Clone, Copy)]
pub struct MockAdapter;

impl WorkerAdapter for MockAdapter {
    fn provider(&self) -> &'static str {
        "mock"
    }

    fn execute(&self, request: &WorkerRequest) -> Result<WorkerResponse, AdapterError> {
        let finished_at_unix_ms = request.deadline_unix_ms;
        let started_at_unix_ms = finished_at_unix_ms.saturating_sub(1);

        let artifact = ArtifactRef {
            uri: format!("artifact://mock/{}/result.txt", request.request_id),
            digest: format!("sha256:{}", "0".repeat(64)),
            media_type: "text/plain".into(),
            size_bytes: 19,
        };

        Ok(WorkerResponse {
            protocol_version: request.protocol_version,
            request_id: request.request_id.clone(),
            workflow_id: request.workflow_id.clone(),
            task_id: request.task_id.clone(),
            agent_id: request.agent.id.clone(),
            status: WorkerStatus::Succeeded,
            output_artifacts: vec![artifact.clone()],
            evidence: vec![Evidence {
                kind: EvidenceKind::Other,
                description: "Synthetic output from the mock adapter".into(),
                artifact,
            }],
            started_at_unix_ms,
            finished_at_unix_ms,
            error: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker_protocol::{ResourceLimits, WorkerIdentity};

    fn request() -> WorkerRequest {
        WorkerRequest {
            protocol_version: crate::worker_protocol::PROTOCOL_VERSION,
            request_id: "request-1".into(),
            workflow_id: "workflow-1".into(),
            task_id: "task-1".into(),
            agent: WorkerIdentity {
                id: "mock-worker".into(),
                role: "implementer".into(),
            },
            title: "Synthetic task".into(),
            instructions: "This text is data; the mock does not execute it.".into(),
            input_artifacts: vec![],
            deadline_unix_ms: 10_000,
            resources: ResourceLimits {
                cpu_millis: 1_000,
                memory_bytes: 1_048_576,
                wall_time_ms: 1_000,
                max_output_bytes: 1_024,
            },
        }
    }

    struct InvalidAdapter;

    impl WorkerAdapter for InvalidAdapter {
        fn provider(&self) -> &'static str {
            "invalid-test"
        }

        fn execute(&self, request: &WorkerRequest) -> Result<WorkerResponse, AdapterError> {
            let mut response = MockAdapter.execute(request)?;
            response.request_id = "wrong-request".into();
            Ok(response)
        }
    }

    #[test]
    fn mock_adapter_returns_a_valid_correlated_response() {
        let request = request();
        let response = execute_validated(&MockAdapter, &request).unwrap();
        assert_eq!(response.request_id, request.request_id);
        assert_eq!(response.agent_id, request.agent.id);
        assert_eq!(response.status, WorkerStatus::Succeeded);
    }

    #[test]
    fn rejects_invalid_request_before_calling_adapter() {
        let mut request = request();
        request.protocol_version = 99;
        let error = execute_validated(&MockAdapter, &request).unwrap_err();
        assert_eq!(error.kind, AdapterErrorKind::InvalidRequest);
    }

    #[test]
    fn rejects_invalid_provider_response() {
        let error = execute_validated(&InvalidAdapter, &request()).unwrap_err();
        assert_eq!(error.kind, AdapterErrorKind::InvalidResponse);
    }

    #[test]
    fn provider_identity_is_explicit_and_stable() {
        assert_eq!(MockAdapter.provider(), "mock");
    }
}
