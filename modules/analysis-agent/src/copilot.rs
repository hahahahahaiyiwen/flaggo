//! Copilot SDK adapter for the analysis-agent boundary.
//!
//! This module translates workspace and analysis-tool contracts into an
//! empty-mode Copilot session. It does not own analysis scheduling or durable
//! workspace semantics.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::AgentRunOutcome;
use crate::{AgentProvider, AgentSession, AgentSessionSpec, AnalysisTask, AnalysisTools};
use async_trait::async_trait;
use flaggo_analysis_domain::AnalysisError;
use flaggo_analysis_workspace::{WorkspaceEntryKind, WorkspaceFileSystem};
use github_copilot_sdk::{
    Client, ClientOptions,
    mode::ClientMode,
    session::Session,
    session_fs::{
        DirEntry, DirEntryKind, FileInfo, FsError, FsErrorKind, SessionFsConfig,
        SessionFsConventions, SessionFsProvider,
    },
    tool::JsonSchema,
    types::{MessageOptions, ProviderConfig, SessionConfig, SystemMessageConfig},
};
use serde::Deserialize;
use tokio::sync::Mutex;

mod application;
pub mod tools;
pub use application::CopilotAnalyst;

use tools::{available_tools, copilot_tools, is_analysis_permission};

/// SDK starts describe concrete calls, but terminals describe retrying dispatches;
/// they cannot be paired into truthful concrete request actions.
pub const PROVIDER_REQUEST_OBSERVABILITY_SUPPORTED: bool = false;

pub struct CopilotAgentProvider {
    runtime: Arc<CopilotRuntime>,
    skill_directory: PathBuf,
    system_message: String,
    run_timeout: Duration,
}

#[derive(Clone)]
pub struct CopilotRuntimeConfig {
    pub base_directory: PathBuf,
    pub inference: CopilotInferenceConfig,
}

#[derive(Clone)]
pub enum CopilotInferenceConfig {
    GitHub {
        model: Option<String>,
        token: Option<String>,
    },
    Byok {
        model: String,
        base_url: String,
        wire_api: ByokWireApi,
        api_key: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ByokWireApi {
    Responses,
    Completions,
}

impl ByokWireApi {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Responses => "responses",
            Self::Completions => "completions",
        }
    }
}

impl std::fmt::Debug for CopilotInferenceConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::GitHub { model, token } => formatter
                .debug_struct("GitHub")
                .field("model", model)
                .field("token", &token.as_ref().map(|_| "<redacted>"))
                .finish(),
            Self::Byok {
                model,
                base_url,
                wire_api,
                api_key,
            } => formatter
                .debug_struct("Byok")
                .field("model", model)
                .field("base_url", base_url)
                .field("wire_api", wire_api)
                .field("api_key", &api_key.as_ref().map(|_| "<redacted>"))
                .finish(),
        }
    }
}

impl CopilotInferenceConfig {
    fn error(&self, error: impl std::fmt::Display) -> AnalysisError {
        let mut message = error.to_string();
        let secret = match self {
            Self::GitHub { token, .. } => token,
            Self::Byok { api_key, .. } => api_key,
        };
        if let Some(secret) = secret.as_ref().filter(|secret| !secret.is_empty()) {
            message = message.replace(secret, "<redacted>");
        }
        AnalysisError::Agent(message)
    }
}

impl CopilotAgentProvider {
    pub async fn start(
        runtime_config: CopilotRuntimeConfig,
        skill_directory: PathBuf,
        system_message: String,
        run_timeout: Duration,
    ) -> Result<Self, AnalysisError> {
        let runtime = Arc::new(CopilotRuntime::new(runtime_config));
        runtime.client().await?;
        Ok(Self {
            runtime,
            skill_directory,
            system_message,
            run_timeout,
        })
    }

    pub async fn stop(&self) -> Result<(), AnalysisError> {
        self.runtime.stop().await
    }
}

#[async_trait]
impl AgentProvider for CopilotAgentProvider {
    async fn start_session(
        &self,
        specification: AgentSessionSpec,
    ) -> Result<Arc<dyn AgentSession>, AnalysisError> {
        let tools = specification.tools;
        let filesystem: Arc<dyn SessionFsProvider> =
            Arc::new(CopilotWorkspaceFileSystem::new(specification.filesystem));
        let mut available_tools = available_tools()?;
        if !tools.can_propose() {
            available_tools.retain(|name| name != tools::PROPOSE_EXECUTABLE_TOOL);
        }

        let client = self.runtime.client().await?;
        let (session, client) = match client
            .create_session(session_config(
                &self.runtime.config.inference,
                &self.skill_directory,
                &self.system_message,
                available_tools.clone(),
                Arc::clone(&filesystem),
                Arc::clone(&tools),
            ))
            .await
        {
            Ok(session) => (session, client),
            Err(error) if error.is_transport_failure() => {
                self.runtime.invalidate(&client).await;
                let replacement = self.runtime.client().await?;
                let session = replacement
                    .create_session(session_config(
                        &self.runtime.config.inference,
                        &self.skill_directory,
                        &self.system_message,
                        available_tools,
                        filesystem,
                        tools,
                    ))
                    .await
                    .map_err(|error| self.runtime.config.inference.error(error))?;
                (session, replacement)
            }
            Err(error) => return Err(self.runtime.config.inference.error(error)),
        };

        Ok(Arc::new(CopilotAgentSession {
            session,
            client,
            runtime: Arc::clone(&self.runtime),
            run_timeout: self.run_timeout,
            started: AtomicBool::new(false),
        }))
    }
}

struct CopilotAgentSession {
    session: Session,
    client: Arc<Client>,
    runtime: Arc<CopilotRuntime>,
    run_timeout: Duration,
    started: AtomicBool,
}

struct CopilotRuntime {
    config: CopilotRuntimeConfig,
    client: Mutex<Option<Arc<Client>>>,
}

impl CopilotRuntime {
    fn new(config: CopilotRuntimeConfig) -> Self {
        Self {
            config,
            client: Mutex::new(None),
        }
    }

    async fn client(&self) -> Result<Arc<Client>, AnalysisError> {
        let mut client = self.client.lock().await;
        if let Some(client) = client.as_ref() {
            return Ok(Arc::clone(client));
        }
        let started = Arc::new(
            Client::start(client_options(&self.config))
                .await
                .map_err(|error| self.config.inference.error(error))?,
        );
        *client = Some(Arc::clone(&started));
        Ok(started)
    }

    async fn invalidate(&self, failed: &Arc<Client>) {
        let removed = {
            let mut client = self.client.lock().await;
            if client
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, failed))
            {
                client.take()
            } else {
                None
            }
        };
        if let Some(client) = removed {
            let _ = client.stop().await;
        }
    }

    async fn stop(&self) -> Result<(), AnalysisError> {
        let client = self.client.lock().await.take();
        if let Some(client) = client {
            client
                .stop()
                .await
                .map_err(|error| self.config.inference.error(error))?;
        }
        Ok(())
    }
}

fn client_options(config: &CopilotRuntimeConfig) -> ClientOptions {
    let options = ClientOptions::default()
        .with_mode(ClientMode::Empty)
        .with_base_directory(&config.base_directory)
        .with_session_fs(SessionFsConfig::new(
            "/workspace",
            "/workspace/analysis/.copilot",
            SessionFsConventions::Posix,
        ));
    match &config.inference {
        CopilotInferenceConfig::GitHub {
            token: Some(token), ..
        } => options
            .with_github_token(token.clone())
            .with_use_logged_in_user(false),
        CopilotInferenceConfig::GitHub { token: None, .. } => options.with_use_logged_in_user(true),
        CopilotInferenceConfig::Byok { .. } => {
            options.with_use_logged_in_user(false).with_env_remove([
                "GH_TOKEN",
                "GITHUB_TOKEN",
                "COPILOT_GITHUB_TOKEN",
                "COPILOT_SDK_AUTH_TOKEN",
                "OPENAI_API_KEY",
                "AZURE_OPENAI_API_KEY",
                "AZURE_OPENAI_KEY",
                "ANTHROPIC_API_KEY",
            ])
        }
    }
}

fn session_config(
    inference: &CopilotInferenceConfig,
    skill_directory: &std::path::Path,
    system_message: &str,
    available_tools: Vec<String>,
    filesystem: Arc<dyn SessionFsProvider>,
    tools: Arc<dyn AnalysisTools>,
) -> SessionConfig {
    let config = SessionConfig::default()
        .approve_permissions_if(is_analysis_permission)
        .with_session_fs_provider(filesystem)
        .with_tools(copilot_tools(tools));
    let mut config = configure_session(config, inference, system_message, available_tools);
    config.enable_skills = Some(true);
    config.skill_directories = Some(vec![skill_directory.to_path_buf()]);
    config
}

fn configure_session(
    mut config: SessionConfig,
    inference: &CopilotInferenceConfig,
    system_message: &str,
    available_tools: Vec<String>,
) -> SessionConfig {
    match inference {
        CopilotInferenceConfig::GitHub { model, .. } => {
            apply_model_selection(&mut config, model.as_deref());
        }
        CopilotInferenceConfig::Byok {
            model,
            base_url,
            wire_api,
            api_key,
        } => {
            apply_model_selection(&mut config, Some(model));
            let mut provider = ProviderConfig::new(base_url)
                .with_provider_type("openai")
                .with_wire_api(wire_api.as_str())
                .with_transport("http");
            provider.api_key = api_key.clone();
            config.provider = Some(provider);
        }
    }
    config.client_name = Some("flaggo-async-analysis".to_owned());
    config.available_tools = Some(available_tools);
    config.enable_skills = Some(false);
    config.enable_config_discovery = Some(false);
    config.enable_on_demand_instruction_discovery = Some(false);
    config.enable_file_hooks = Some(false);
    config.enable_host_git_operations = Some(false);
    config.enable_session_store = Some(false);
    config.streaming = Some(false);
    config.system_message = Some(
        SystemMessageConfig::new()
            .with_mode("append")
            .with_content(system_message),
    );
    config
}

fn apply_model_selection(config: &mut SessionConfig, model: Option<&str>) {
    if let Some(model) = model {
        config.model = Some(model.to_owned());
        config.allowed_models = Some(vec![model.to_owned()]);
    }
}

#[async_trait]
impl AgentSession for CopilotAgentSession {
    async fn run(&self, task: AnalysisTask) -> Result<AgentRunOutcome, AnalysisError> {
        if self.started.swap(true, Ordering::AcqRel) {
            return Err(AnalysisError::Agent(
                "Copilot session may run only one analysis task".to_owned(),
            ));
        }
        let outcome = self
            .session
            .send_and_wait_typed::<FinalOutcome>(
                MessageOptions::new(task.prompt).with_wait_timeout(self.run_timeout),
            )
            .await;
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                if error.is_transport_failure() {
                    self.runtime.invalidate(&self.client).await;
                }
                return Err(self.runtime.config.inference.error(error));
            }
        };
        outcome.into_domain()
    }

    async fn request_yield(&self, _reason: &str) -> Result<(), AnalysisError> {
        // The coordinator-owned status is visible through the status tool and
        // gates every trusted operation. Sending another SDK message while
        // send_and_wait is active is explicitly unsafe.
        Ok(())
    }

    async fn close(&self) -> Result<(), AnalysisError> {
        let abort_error = self.session.abort().await.err();
        let disconnect_result = self.session.disconnect().await;
        match (disconnect_result, abort_error) {
            (Ok(()), _) => Ok(()),
            (Err(error), _) => Err(self.runtime.config.inference.error(error)),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(extend("required" = ["outcome", "explanation", "metadata", "reviewPath"]))]
struct FinalOutcome {
    outcome: FinalOutcomeKind,
    explanation: String,
    #[serde(default)]
    metadata: Option<FinalOutcomeMetadata>,
    #[serde(default)]
    review_path: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline, extend("required" = [
    "outcome", "proposalPath", "proposalDigest", "evidencePaths",
    "evidenceDigests", "revision", "reviewPath"
]))]
struct FinalOutcomeMetadata {
    outcome: Option<String>,
    proposal_path: String,
    proposal_digest: String,
    evidence_paths: Vec<String>,
    evidence_digests: Vec<FinalEvidenceDigest>,
    revision: u32,
    review_path: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FinalEvidenceDigest {
    path: String,
    digest: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
enum FinalOutcomeKind {
    Candidate,
    NoChange,
    NoCandidate,
    Failure,
    Handoff,
    Superseded,
    DraftReady,
    RequestChange,
    Reject,
}

impl FinalOutcome {
    fn into_domain(self) -> Result<AgentRunOutcome, AnalysisError> {
        if self.explanation.trim().is_empty() {
            return Err(AnalysisError::Agent(
                "agent outcome explanation cannot be empty".to_owned(),
            ));
        }
        match self.outcome {
            FinalOutcomeKind::Candidate => Ok(AgentRunOutcome::Candidate),
            FinalOutcomeKind::NoChange => Ok(AgentRunOutcome::NoChange {
                reason: self.explanation,
            }),
            FinalOutcomeKind::NoCandidate => Ok(AgentRunOutcome::NoCandidate {
                reason: self.explanation,
            }),
            FinalOutcomeKind::Failure => Ok(AgentRunOutcome::Failure {
                reason: self.explanation,
            }),
            FinalOutcomeKind::Handoff => Ok(AgentRunOutcome::Handoff {
                summary: self.explanation,
                metadata: if self.metadata.is_none() {
                    None
                } else {
                    return Err(AnalysisError::InvalidState(
                        "checkpoint handoff must not advance workflow state".to_owned(),
                    ));
                },
            }),
            FinalOutcomeKind::DraftReady | FinalOutcomeKind::RequestChange => {
                let outcome = match self.outcome {
                    FinalOutcomeKind::DraftReady => "draftReady",
                    _ => "requestChange",
                };
                let metadata = self.metadata.ok_or_else(|| {
                    AnalysisError::InvalidState("workflow outcome requires metadata".to_owned())
                })?;
                if metadata
                    .outcome
                    .as_deref()
                    .is_some_and(|value| value != outcome)
                {
                    return Err(AnalysisError::InvalidState(
                        "metadata outcome contradicts final outcome".to_owned(),
                    ));
                }
                let mut evidence_digests = std::collections::BTreeMap::new();
                for evidence in metadata.evidence_digests {
                    if evidence_digests
                        .insert(evidence.path, evidence.digest)
                        .is_some()
                    {
                        return Err(AnalysisError::InvalidState(
                            "duplicate evidence digest path".to_owned(),
                        ));
                    }
                }
                let metadata = crate::workflow::WorkflowMetadata {
                    outcome: match self.outcome {
                        FinalOutcomeKind::DraftReady => crate::workflow::WorkflowState::DraftReady,
                        _ => crate::workflow::WorkflowState::RequestChange,
                    },
                    proposal_path: metadata.proposal_path,
                    proposal_digest: metadata.proposal_digest,
                    evidence_paths: metadata.evidence_paths,
                    evidence_digests,
                    revision: metadata.revision,
                    review_path: metadata.review_path,
                };
                Ok(AgentRunOutcome::Handoff {
                    summary: self.explanation,
                    metadata: Some(serde_json::to_value(metadata).map_err(|error| {
                        AnalysisError::InvalidState(format!("invalid workflow metadata: {error}"))
                    })?),
                })
            }
            FinalOutcomeKind::Reject => {
                if self.review_path.trim().is_empty() {
                    return Err(AnalysisError::InvalidState(
                        "reject requires reviewPath".to_owned(),
                    ));
                }
                Ok(AgentRunOutcome::Reject {
                    reason: self.explanation,
                    review_path: self.review_path,
                })
            }
            FinalOutcomeKind::Superseded => Ok(AgentRunOutcome::Superseded),
        }
    }
}

struct CopilotWorkspaceFileSystem {
    inner: Arc<dyn WorkspaceFileSystem>,
}

impl CopilotWorkspaceFileSystem {
    fn new(inner: Arc<dyn WorkspaceFileSystem>) -> Self {
        Self { inner }
    }

    async fn require_exists(&self, path: &str) -> Result<(), FsError> {
        if self.inner.exists(path).await.map_err(fs_error)? {
            Ok(())
        } else {
            Err(fs_not_found(path))
        }
    }
}

#[async_trait]
impl SessionFsProvider for CopilotWorkspaceFileSystem {
    async fn read_file(&self, path: &str) -> Result<String, FsError> {
        self.require_exists(path).await?;
        self.inner.read_text(path).await.map_err(fs_error)
    }

    async fn write_file(
        &self,
        path: &str,
        content: &str,
        _mode: Option<i64>,
    ) -> Result<(), FsError> {
        self.inner.write_text(path, content).await.map_err(fs_error)
    }

    async fn append_file(
        &self,
        path: &str,
        content: &str,
        _mode: Option<i64>,
    ) -> Result<(), FsError> {
        self.inner
            .append_text(path, content)
            .await
            .map_err(fs_error)
    }

    async fn exists(&self, path: &str) -> Result<bool, FsError> {
        self.inner.exists(path).await.map_err(fs_error)
    }

    async fn stat(&self, path: &str) -> Result<FileInfo, FsError> {
        self.require_exists(path).await?;
        let metadata = self.inner.metadata(path).await.map_err(fs_error)?;
        let size = i64::try_from(metadata.size)
            .map_err(|_| FsError::with_message(FsErrorKind::Other, "file size exceeds i64"))?;
        let timestamp = metadata.modified_at.to_rfc3339();
        Ok(FileInfo::new(
            metadata.is_file,
            metadata.is_directory,
            size,
            timestamp.clone(),
            timestamp,
        ))
    }

    async fn mkdir(&self, path: &str, recursive: bool, _mode: Option<i64>) -> Result<(), FsError> {
        self.inner
            .create_directory(path, recursive)
            .await
            .map_err(fs_error)
    }

    async fn readdir(&self, path: &str) -> Result<Vec<String>, FsError> {
        self.require_exists(path).await?;
        self.inner
            .read_directory(path)
            .await
            .map(|entries| entries.into_iter().map(|entry| entry.name).collect())
            .map_err(fs_error)
    }

    async fn readdir_with_types(&self, path: &str) -> Result<Vec<DirEntry>, FsError> {
        self.require_exists(path).await?;
        self.inner
            .read_directory(path)
            .await
            .map(|entries| {
                entries
                    .into_iter()
                    .map(|entry| {
                        let kind = match entry.kind {
                            WorkspaceEntryKind::File => DirEntryKind::File,
                            WorkspaceEntryKind::Directory => DirEntryKind::Directory,
                        };
                        DirEntry::new(entry.name, kind)
                    })
                    .collect()
            })
            .map_err(fs_error)
    }

    async fn rm(&self, path: &str, recursive: bool, force: bool) -> Result<(), FsError> {
        self.inner
            .remove(path, recursive, force)
            .await
            .map_err(fs_error)
    }

    async fn rename(&self, source: &str, destination: &str) -> Result<(), FsError> {
        self.inner
            .rename(source, destination)
            .await
            .map_err(fs_error)
    }
}

fn fs_error(error: AnalysisError) -> FsError {
    FsError::with_message(FsErrorKind::Other, error.to_string())
}

fn fs_not_found(path: &str) -> FsError {
    FsError::with_message(
        FsErrorKind::NotFound(path.to_owned()),
        "workspace path does not exist",
    )
}

#[cfg(test)]
mod tests {
    use github_copilot_sdk::types::SessionConfig;

    use super::{FinalOutcome, FinalOutcomeKind, apply_model_selection};
    use crate::AgentRunOutcome;

    #[test]
    fn byok_client_disables_github_login_and_removes_inherited_credentials() {
        use super::{ByokWireApi, CopilotInferenceConfig, CopilotRuntimeConfig, client_options};
        let config = CopilotRuntimeConfig {
            base_directory: std::path::PathBuf::from("runtime"),
            inference: CopilotInferenceConfig::Byok {
                model: "selected-deployment".to_owned(),
                base_url: "https://example.openai.azure.com/openai/v1/".to_owned(),
                wire_api: ByokWireApi::Responses,
                api_key: Some("test-provider-secret".to_owned()),
            },
        };
        for _ in 0..2 {
            let options = client_options(&config);
            assert_eq!(options.use_logged_in_user, Some(false));
            assert!(options.github_token.is_none());
            assert!(options.env.is_empty());
            for name in [
                "GH_TOKEN",
                "GITHUB_TOKEN",
                "COPILOT_GITHUB_TOKEN",
                "COPILOT_SDK_AUTH_TOKEN",
                "OPENAI_API_KEY",
                "AZURE_OPENAI_API_KEY",
                "AZURE_OPENAI_KEY",
                "ANTHROPIC_API_KEY",
            ] {
                assert!(options.env_remove.contains(&std::ffi::OsString::from(name)));
            }
        }
    }

    #[test]
    fn github_authentication_selection_is_unchanged() {
        use super::{CopilotInferenceConfig, CopilotRuntimeConfig, client_options};
        for token in [None, Some("test-github-token".to_owned())] {
            let options = client_options(&CopilotRuntimeConfig {
                base_directory: std::path::PathBuf::from("runtime"),
                inference: CopilotInferenceConfig::GitHub {
                    model: None,
                    token: token.clone(),
                },
            });
            assert_eq!(options.use_logged_in_user, Some(token.is_none()));
            assert_eq!(options.github_token, token);
            assert!(options.env_remove.is_empty());
        }
    }

    #[test]
    fn byok_sessions_pin_inference_without_changing_role_tool_permissions() {
        use super::{ByokWireApi, CopilotInferenceConfig, CopilotWorkspaceFileSystem};
        for wire_api in [ByokWireApi::Responses, ByokWireApi::Completions] {
            for can_propose in [false, true] {
                let spec = crate::provider::tests::test_spec_with_proposal_permission(can_propose);
                let inference = CopilotInferenceConfig::Byok {
                    model: "selected-deployment".to_owned(),
                    base_url: "https://example.openai.azure.com/openai/v1/".to_owned(),
                    wire_api,
                    api_key: Some("test-provider-secret".to_owned()),
                };
                let mut available = super::available_tools().unwrap();
                if !can_propose {
                    available.retain(|name| name != super::tools::PROPOSE_EXECUTABLE_TOOL);
                }
                for _ in 0..2 {
                    let config = super::session_config(
                        &inference,
                        &crate::context::analysis_skill_directory(),
                        crate::context::ANALYSIS_SYSTEM_PROMPT,
                        available.clone(),
                        std::sync::Arc::new(CopilotWorkspaceFileSystem::new(
                            spec.filesystem.clone(),
                        )),
                        spec.tools.clone(),
                    );
                    assert_eq!(config.model.as_deref(), Some("selected-deployment"));
                    assert_eq!(
                        config.allowed_models,
                        Some(vec!["selected-deployment".to_owned()])
                    );
                    assert!(config.github_token.is_none());
                    assert_eq!(config.available_tools, Some(available.clone()));
                    assert_eq!(
                        config.tools.as_ref().unwrap().len(),
                        if can_propose { 5 } else { 4 }
                    );
                    let provider = config.provider.unwrap();
                    assert_eq!(provider.provider_type.as_deref(), Some("openai"));
                    assert_eq!(
                        provider.base_url,
                        "https://example.openai.azure.com/openai/v1/"
                    );
                    assert_eq!(provider.wire_api.as_deref(), Some(wire_api.as_str()));
                    assert_eq!(provider.transport.as_deref(), Some("http"));
                    assert_eq!(provider.api_key.as_deref(), Some("test-provider-secret"));
                    assert!(provider.bearer_token.is_none());
                }
            }
        }
    }

    #[test]
    fn inference_debug_and_errors_redact_configured_credentials() {
        use super::{ByokWireApi, CopilotInferenceConfig};
        for inference in [
            CopilotInferenceConfig::GitHub {
                model: None,
                token: Some("test-secret-value".to_owned()),
            },
            CopilotInferenceConfig::Byok {
                model: "deployment".to_owned(),
                base_url: "https://example.com/v1".to_owned(),
                wire_api: ByokWireApi::Responses,
                api_key: Some("test-secret-value".to_owned()),
            },
        ] {
            assert!(!format!("{inference:?}").contains("test-secret-value"));
            for message in [
                "401 invalid key test-secret-value",
                "429 rate limit",
                "model tool failed",
                "request cancelled",
            ] {
                let error = inference.error(message).to_string();
                assert!(!error.contains("test-secret-value"));
                assert!(error.contains(message.split_whitespace().next().unwrap()));
            }
        }
    }

    #[tokio::test]
    async fn missing_workspace_files_map_to_sdk_not_found() {
        use github_copilot_sdk::session_fs::{FsErrorKind, SessionFsProvider as _};
        let filesystem =
            super::CopilotWorkspaceFileSystem::new(crate::provider::tests::test_spec().filesystem);
        let error = filesystem
            .read_file("/workspace/missing")
            .await
            .unwrap_err();
        assert!(
            matches!(error.kind(), FsErrorKind::NotFound(path) if path == "/workspace/missing")
        );
    }

    #[tokio::test]
    #[ignore = "requires the installed Copilot runtime; makes no model calls"]
    async fn native_create_edit_and_view_use_the_workspace_filesystem() {
        use super::{CopilotRuntime, CopilotRuntimeConfig, CopilotWorkspaceFileSystem};
        use flaggo_analysis_workspace::{
            LocalWorkspaceProvider, PrepareCycleResult, WorkspaceProvider as _,
        };
        use github_copilot_sdk::rpc::{ToolResult, ToolResultType, ToolsExecuteRequest};
        use serde_json::json;
        use std::sync::Arc;

        let directory = tempfile::tempdir_in(".").unwrap();
        let specification = crate::provider::tests::test_spec();
        let provider = LocalWorkspaceProvider::new(directory.path()).unwrap();
        let lease = provider
            .claim(&specification.contract.resource().unwrap(), "native-files")
            .await
            .unwrap();
        let PrepareCycleResult::Ready(preparation) = lease
            .prepare_cycle(
                &specification.contract,
                &crate::context::analysis_profile(),
                "native-files",
                chrono::Utc::now(),
            )
            .await
            .unwrap()
        else {
            panic!("expected a ready cycle");
        };
        let filesystem = lease
            .filesystem(&preparation.cycle.cycle_id, "native-files")
            .await
            .unwrap();
        let runtime = CopilotRuntime::new(CopilotRuntimeConfig {
            base_directory: directory.path().canonicalize().unwrap(),
            inference: super::CopilotInferenceConfig::Byok {
                model: "test-model".to_owned(),
                base_url: "http://127.0.0.1:1/v1".to_owned(),
                wire_api: super::ByokWireApi::Responses,
                api_key: None,
            },
        });
        let client = runtime.client().await.unwrap();
        let status = client.get_status().await.unwrap();
        println!(
            "SDK native BYOK test: runtime {}, protocol {}; no inference request",
            status.version, status.protocol_version
        );
        let session = client
            .create_session(super::session_config(
                &runtime.config.inference,
                &crate::context::analysis_skill_directory(),
                crate::context::ANALYSIS_SYSTEM_PROMPT,
                super::available_tools().unwrap(),
                Arc::new(CopilotWorkspaceFileSystem::new(filesystem.clone())),
                specification.tools,
            ))
            .await
            .unwrap();
        let path = "/workspace/analysis/model.py";
        let created = session
            .rpc()
            .tools()
            .execute(ToolsExecuteRequest {
                name: "create".to_owned(),
                arguments: json!({"path": path, "file_text": "print(1)\n"}),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(filesystem.exists(path).await.unwrap(), "{created:?}");
        assert_eq!(
            filesystem
                .read_text(path)
                .await
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            ["print(1)"],
            "{created:?}"
        );
        let edited = session
            .rpc()
            .tools()
            .execute(ToolsExecuteRequest {
                name: "edit".to_owned(),
                arguments: json!({"path": path, "old_str": "print(1)", "new_str": "print(2)"}),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            filesystem
                .read_text(path)
                .await
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            ["print(2)"],
            "{edited:?}"
        );
        let viewed = session
            .rpc()
            .tools()
            .execute(ToolsExecuteRequest {
                name: "view".to_owned(),
                arguments: json!({"path": path}),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(format!("{viewed:?}").contains("print(2)"), "{viewed:?}");
        let contract = filesystem
            .read_text("/workspace/contract.json")
            .await
            .unwrap();
        let denied = session
            .rpc()
            .tools()
            .execute(ToolsExecuteRequest {
                name: "edit".to_owned(),
                arguments: json!({"path": "/workspace/contract.json", "old_str": contract, "new_str": "overwrite"}),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            matches!(&denied, ToolResult::ToolResultExpanded(report) if report.result_type == ToolResultType::Failure),
            "native editing must not overwrite cycle control records: {denied:?}",
        );
        assert_eq!(
            filesystem
                .read_text("/workspace/contract.json")
                .await
                .unwrap(),
            contract
        );
        let missing_parent = session.rpc().tools().execute(ToolsExecuteRequest {
            name: "create".to_owned(),
            arguments: json!({"path": "/workspace/analysis/scripts/nested/model.py", "file_text": "print(1)\n"}),
            ..Default::default()
        }).await.unwrap();
        assert!(
            matches!(&missing_parent, ToolResult::ToolResultExpanded(report) if report.result_type == ToolResultType::Failure),
            "{missing_parent:?}"
        );
        filesystem
            .create_directory("/workspace/analysis/scripts/nested", true)
            .await
            .unwrap();
        let nested = session.rpc().tools().execute(ToolsExecuteRequest {
            name: "create".to_owned(),
            arguments: json!({"path": "/workspace/analysis/scripts/nested/model.py", "file_text": "print(3)\n"}),
            ..Default::default()
        }).await.unwrap();
        assert_eq!(
            filesystem
                .read_text("/workspace/analysis/scripts/nested/model.py")
                .await
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            ["print(3)"],
            "{nested:?}"
        );
        session.disconnect().await.unwrap();
        runtime.stop().await.unwrap();
    }

    #[test]
    fn maps_strict_terminal_outcomes() {
        assert_eq!(
            FinalOutcome {
                outcome: FinalOutcomeKind::NoChange,
                explanation: "current executable remains appropriate".to_owned(),
                metadata: Default::default(),
                review_path: String::new(),
            }
            .into_domain()
            .expect("valid outcome"),
            AgentRunOutcome::NoChange {
                reason: "current executable remains appropriate".to_owned()
            }
        );
        assert_eq!(
            FinalOutcome {
                outcome: FinalOutcomeKind::NoCandidate,
                explanation: "not enough data".to_owned(),
                metadata: Default::default(),
                review_path: String::new(),
            }
            .into_domain()
            .expect("valid outcome"),
            AgentRunOutcome::NoCandidate {
                reason: "not enough data".to_owned()
            }
        );
        assert!(
            FinalOutcome {
                outcome: FinalOutcomeKind::Handoff,
                explanation: " ".to_owned(),
                metadata: Default::default(),
                review_path: String::new(),
            }
            .into_domain()
            .is_err()
        );
    }

    #[test]
    fn maps_flat_workflow_results_to_handoffs_and_rejection() {
        let metadata = serde_json::json!({
            "proposalPath": "attempts/a/proposal.json",
            "proposalDigest": "sha256:example",
            "evidencePaths": ["queries/a.json"],
            "evidenceDigests": [{"path": "queries/a.json", "digest": "sha256:evidence"}],
            "revision": 0,
            "reviewPath": "attempts/a/review.json"
        });
        for outcome in ["draftReady", "requestChange"] {
            let final_outcome: FinalOutcome = serde_json::from_value(serde_json::json!({
                "outcome": outcome, "explanation": "work completed",
                "metadata": metadata
            }))
            .unwrap();
            let AgentRunOutcome::Handoff {
                metadata: Some(metadata),
                ..
            } = final_outcome.into_domain().unwrap()
            else {
                panic!("workflow outcome must become a handoff");
            };
            assert_eq!(metadata["outcome"], outcome);
            assert_eq!(
                metadata["evidenceDigests"]["queries/a.json"],
                "sha256:evidence"
            );
            assert_eq!(metadata["reviewPath"], "attempts/a/review.json");
        }
        let reject: FinalOutcome = serde_json::from_value(serde_json::json!({
            "outcome": "reject", "explanation": "unsupported", "reviewPath": "attempts/a/review.json"
        })).unwrap();
        assert!(matches!(
            reject.into_domain(),
            Ok(AgentRunOutcome::Reject { .. })
        ));
        let mut contradicting_metadata = metadata.clone();
        contradicting_metadata["outcome"] = serde_json::json!("requestChange");
        let mut duplicate_metadata = metadata.clone();
        duplicate_metadata["evidenceDigests"] = serde_json::json!([
            {"path": "queries/a.json", "digest": "sha256:first"},
            {"path": "queries/a.json", "digest": "sha256:second"}
        ]);
        for value in [
            serde_json::json!({"outcome": "reject", "explanation": "missing review"}),
            serde_json::json!({"outcome": "handoff", "explanation": "checkpoint", "metadata": metadata}),
            serde_json::json!({"outcome": "draftReady", "explanation": "contradiction", "metadata": contradicting_metadata}),
            serde_json::json!({"outcome": "draftReady", "explanation": "missing metadata", "metadata": null}),
            serde_json::json!({"outcome": "draftReady", "explanation": "duplicate input", "metadata": duplicate_metadata}),
        ] {
            assert!(
                serde_json::from_value::<FinalOutcome>(value)
                    .unwrap()
                    .into_domain()
                    .is_err()
            );
        }
    }

    #[test]
    fn terminal_outcome_schema_avoids_unsupported_unions() {
        let schema = serde_json::to_value(schemars::schema_for!(FinalOutcome))
            .expect("serialize terminal outcome schema");
        fn assert_closed_objects(schema: &serde_json::Value) {
            match schema {
                serde_json::Value::Object(object) => {
                    if let Some(properties) = object.get("properties") {
                        assert_eq!(
                            object.get("additionalProperties"),
                            Some(&serde_json::json!(false))
                        );
                        let required = object["required"].as_array().expect("required fields");
                        let properties = properties.as_object().expect("object properties");
                        assert_eq!(required.len(), properties.len());
                        for name in properties.keys() {
                            assert!(
                                required.contains(&serde_json::json!(name)),
                                "missing required {name}"
                            );
                        }
                    } else {
                        assert_ne!(
                            object.get("type"),
                            Some(&serde_json::json!("object")),
                            "unconstrained object schema"
                        );
                    }
                    for value in object.values() {
                        assert_closed_objects(value);
                    }
                }
                serde_json::Value::Array(values) => {
                    for value in values {
                        assert_closed_objects(value);
                    }
                }
                _ => {}
            }
        }
        assert_closed_objects(&schema);
        let schema = schema.to_string();
        assert!(!schema.contains("\"oneOf\""));
        assert!(!schema.contains("\"anyOf\""));
        assert!(!schema.contains("\"allOf\""));
        assert!(schema.contains("\"additionalProperties\":false"));
        assert!(
            schema
                .contains("\"required\":[\"outcome\",\"explanation\",\"metadata\",\"reviewPath\"]")
        );
    }

    #[test]
    fn leaves_model_selection_to_sdk_when_unconfigured() {
        let mut default = SessionConfig::default();
        apply_model_selection(&mut default, None);
        assert_eq!(default.model, None);
        assert_eq!(default.allowed_models, None);

        let mut pinned = SessionConfig::default();
        apply_model_selection(&mut pinned, Some("gpt-test"));
        assert_eq!(pinned.model.as_deref(), Some("gpt-test"));
        assert_eq!(pinned.allowed_models, Some(vec!["gpt-test".to_owned()]));
    }
}
