//! Scoped Management v5 client. The host grant, not observed traffic, selects applications.
use crate::runs::{AdmissionFailure, ApplicationCatalog, ApplicationDiscovery, CandidateAdmission};
use async_trait::async_trait;
use flaggo_analysis_domain::{
    AnalysisAuthority, AnalysisContractIdentity, AnalysisError,
    runs::{AdmissionReceipt, PolicySnapshot, ServingVersion},
};
use flaggo_analysis_workspace::runs::SealedProposal;
use flaggo_contract::{ApplicationObjective, DecisionExecutable, digests::is_sha256_digest};
use reqwest::{Client, Response, StatusCode, Url};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    collections::HashSet,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

pub struct ContractServiceClient {
    client: Client,
    base: Url,
    scope: AnalysisAuthority,
    submission_denied: AtomicBool,
}

fn error(e: impl std::fmt::Display) -> AnalysisError {
    AnalysisError::Contract(e.to_string())
}

async fn read<T: DeserializeOwned>(mut response: Response) -> Result<T, AnalysisError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(error)? {
        if bytes.len() + chunk.len() > 4 * 1024 * 1024 {
            return Err(error("oversized management response"));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(error)
}

impl ContractServiceClient {
    pub fn new(
        url: &str,
        timeout: Duration,
        scope: AnalysisAuthority,
    ) -> Result<Self, AnalysisError> {
        scope.validate().map_err(error)?;
        let mut base = Url::parse(url).map_err(error)?;
        if !matches!(base.scheme(), "http" | "https")
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(error("expected an HTTP(S) Contract Service base URL"));
        }
        base.path_segments_mut()
            .map_err(|_| error("invalid base URL"))?
            .pop_if_empty()
            .extend([
                "v5",
                "tenants",
                &scope.tenant,
                "applications",
                &scope.application,
                "environments",
                &scope.environment,
            ]);
        let client = Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(error)?;
        Ok(Self {
            client,
            base,
            scope,
            submission_denied: AtomicBool::new(false),
        })
    }

    fn endpoint(&self, scope: &AnalysisAuthority, segments: &[&str]) -> Result<Url, AnalysisError> {
        if scope != &self.scope {
            return Err(error("outside configured application"));
        }
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| error("invalid base URL"))?
            .extend(segments);
        Ok(url)
    }

    fn version(&self, target: &AnalysisContractIdentity) -> Result<Url, AnalysisError> {
        target.resource()?;
        if !is_sha256_digest(&target.digest) {
            return Err(error("invalid contract digest"));
        }
        self.endpoint(
            &target.scope,
            &[
                "decision-contracts",
                &target.name,
                "versions",
                &target.digest,
            ],
        )
    }

    async fn get<T: DeserializeOwned>(&self, url: Url) -> Result<T, AnalysisError> {
        let response = self.client.get(url).send().await.map_err(error)?;
        if response.status() != StatusCode::OK {
            return Err(error(response.status()));
        }
        read(response).await
    }
}

#[async_trait]
impl ApplicationDiscovery for ContractServiceClient {
    async fn applications(&self) -> Result<Vec<AnalysisAuthority>, AnalysisError> {
        Ok(vec![self.scope.clone()])
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Catalog {
    versions: Vec<Entry>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    name: String,
    contract_digest: String,
    active_executable_digest: String,
}

#[derive(Deserialize)]
struct Version {
    #[serde(flatten)]
    entry: Entry,
    status: String,
    contract: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Listing {
    contract_name: String,
    contract_digest: String,
    active_executable: Active,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Active {
    executable_digest: String,
    contract_digest: String,
    lifecycle_state: String,
    executable: DecisionExecutable,
}

#[async_trait]
impl ApplicationCatalog for ContractServiceClient {
    async fn declaration(
        &self,
        scope: &AnalysisAuthority,
    ) -> Result<Option<String>, AnalysisError> {
        let objective: ApplicationObjective =
            self.get(self.endpoint(scope, &["objective"])?).await?;
        Ok(objective.declaration)
    }

    async fn versions(
        &self,
        scope: &AnalysisAuthority,
    ) -> Result<Vec<ServingVersion>, AnalysisError> {
        let base = self.endpoint(scope, &["decision-contract-catalog"])?;
        let mut url = base.clone();
        let mut cursors = HashSet::new();
        let mut versions = vec![];
        loop {
            let page: Catalog = self.get(url).await?;
            for entry in page.versions {
                let target = AnalysisContractIdentity {
                    scope: scope.clone(),
                    name: entry.name,
                    digest: entry.contract_digest,
                };
                target.resource()?;
                if !is_sha256_digest(&target.digest)
                    || !is_sha256_digest(&entry.active_executable_digest)
                {
                    return Err(error("invalid catalog binding"));
                }
                versions.push(ServingVersion {
                    target,
                    active_executable_digest: entry.active_executable_digest,
                });
            }
            let Some(cursor) = page.next_cursor else {
                return Ok(versions);
            };
            if cursor.is_empty() || !cursors.insert(cursor.clone()) {
                return Err(error("invalid catalog continuation"));
            }
            url = base.clone();
            url.query_pairs_mut().append_pair("cursor", &cursor);
        }
    }

    async fn policy(
        &self,
        target: &AnalysisContractIdentity,
    ) -> Result<PolicySnapshot, AnalysisError> {
        let mut url = self.version(target)?;
        let version: Version = self.get(url.clone()).await?;
        url.path_segments_mut()
            .map_err(|_| error("invalid version URL"))?
            .push("executables");
        let listing: Listing = self.get(url).await?;
        let active = listing.active_executable;
        if version.status != "ready"
            || version.entry.name != target.name
            || version.entry.contract_digest != target.digest
            || version.contract["name"] != target.name
            || serde_json::from_value::<AnalysisAuthority>(version.contract["authority"].clone())
                .map_err(error)?
                != target.scope
            || listing.contract_name != target.name
            || listing.contract_digest != target.digest
            || active.contract_digest != target.digest
            || active.executable.contract_digest != target.digest
            || active.lifecycle_state != "active"
            || !is_sha256_digest(&active.executable_digest)
            || version.entry.active_executable_digest != active.executable_digest
        {
            return Err(error("inconsistent exact policy binding; refresh required"));
        }
        let rules = active
            .executable
            .rules
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| error("invalid active executable rule"))?;
        Ok(PolicySnapshot {
            serving: ServingVersion {
                target: target.clone(),
                active_executable_digest: active.executable_digest,
            },
            definition: version.contract,
            rules,
        })
    }
}

#[async_trait]
impl CandidateAdmission for ContractServiceClient {
    async fn submit(&self, sealed: &SealedProposal) -> Result<AdmissionReceipt, AdmissionFailure> {
        // This host reloads its operation grants only at startup.
        if self.submission_denied.load(Ordering::Relaxed) {
            return Err(AdmissionFailure::Denied);
        }
        let mut url = self
            .version(sealed.target())
            .map_err(AdmissionFailure::Conflict)?;
        url.path_segments_mut()
            .map_err(|_| AdmissionFailure::Conflict(error("invalid version URL")))?
            .push("candidates");
        let response = self
            .client
            .post(url)
            .json(&sealed.request())
            .send()
            .await
            .map_err(|e| AdmissionFailure::Uncertain(e.to_string()))?;
        let status = response.status();
        match status {
            StatusCode::OK | StatusCode::CREATED => {
                let receipt: AdmissionReceipt =
                    read(response).await.map_err(AdmissionFailure::Conflict)?;
                if receipt.created != (status == StatusCode::CREATED) {
                    return Err(AdmissionFailure::Conflict(error(
                        "inconsistent admission status",
                    )));
                }
                Ok(receipt)
            }
            StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED => {
                self.submission_denied.store(true, Ordering::Relaxed);
                Err(AdmissionFailure::Denied)
            }
            StatusCode::NOT_FOUND => {
                let problem = read::<Value>(response)
                    .await
                    .map_err(|_| AdmissionFailure::Uncertain(status.to_string()))?;
                match problem["type"].as_str() {
                    Some("https://flaggo.dev/problems/contract-version-not-found") => {
                        Err(AdmissionFailure::Rejected(status.to_string()))
                    }
                    Some("https://flaggo.dev/problems/resource-not-found") => {
                        self.submission_denied.store(true, Ordering::Relaxed);
                        Err(AdmissionFailure::Denied)
                    }
                    _ => Err(AdmissionFailure::Uncertain(status.to_string())),
                }
            }
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
                Err(AdmissionFailure::Rejected(status.to_string()))
            }
            StatusCode::CONFLICT => Err(AdmissionFailure::Conflict(
                AnalysisError::ProposalConflict(status.to_string()),
            )),
            _ => Err(AdmissionFailure::Uncertain(status.to_string())),
        }
    }
}
