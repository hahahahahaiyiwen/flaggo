mod support;

use axum::{
    body::{Body, to_bytes},
    http::{HeaderMap, Request, StatusCode},
};
use flaggo_contract::{ContractResourceId, DecisionContract, ResourceScope};
use flaggo_contract_service::{CandidateActor, ContractLifecycle, worker::ActivationWorker};
use flaggo_service_hosting::{
    Access, CORRELATION_HEADER, Operation, Principal, RequestAdmission, RequestAdmissionError,
    RequestSecurity, SecurityError, TrustedLocal,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use support::{Fixture, Server, contract, submission};
use tower::ServiceExt as _;

const NAME: &str = "tetris.dropInterval";
const BASE: &str = "/v5/tenants/local/applications/tetris/environments/integration/decision-contracts/tetris.dropInterval";

fn resource(name: &str) -> ContractResourceId {
    ContractResourceId::new(
        ResourceScope::new("local".into(), "tetris".into(), "integration".into()).unwrap(),
        name.into(),
    )
    .unwrap()
}

fn router(lifecycle: ContractLifecycle) -> axum::Router {
    flaggo_contract_service::router(
        lifecycle,
        std::sync::Arc::new(flaggo_service_hosting::TrustedLocal),
    )
}

struct RequestQuota {
    result: Result<RequestAdmission, RequestAdmissionError>,
    calls: Mutex<Vec<(Option<String>, Operation)>>,
}

#[async_trait::async_trait]
impl RequestSecurity for RequestQuota {
    async fn authenticate(&self, headers: &HeaderMap) -> Result<Principal, SecurityError> {
        TrustedLocal.authenticate(headers).await
    }

    async fn authorize(
        &self,
        principal: &Principal,
        scope: &ResourceScope,
        name: Option<&str>,
        operation: Operation,
    ) -> Result<Access, SecurityError> {
        TrustedLocal
            .authorize(principal, scope, name, operation)
            .await
    }

    async fn admit_authorized(
        &self,
        principal: &Principal,
        scope: &ResourceScope,
        name: Option<&str>,
        operation: Operation,
    ) -> Result<RequestAdmission, RequestAdmissionError> {
        assert_eq!(principal.subject, "trusted-local");
        assert_eq!(scope, &resource(NAME).scope);
        self.calls
            .lock()
            .unwrap()
            .push((name.map(str::to_owned), operation));
        self.result
    }
}

fn request_quota(result: Result<RequestAdmission, RequestAdmissionError>) -> Arc<RequestQuota> {
    Arc::new(RequestQuota {
        result,
        calls: Mutex::new(Vec::new()),
    })
}

fn quota_exceeded() -> Result<RequestAdmission, RequestAdmissionError> {
    Ok(RequestAdmission::Limited {
        retry_after_seconds: std::num::NonZeroU32::new(13).unwrap(),
    })
}

#[tokio::test]
async fn request_quota_precedes_management_missing_resource_invalid_body_and_conflict() {
    let fixture = Fixture::new().await;
    let missing_version = format!("{BASE}/versions/sha256:{}", "0".repeat(64));
    let mut mismatch = contract();
    mismatch["authority"]["tenant"] = "different".into();
    let mismatch = serde_json::to_string(&mismatch).unwrap();
    for (result, admission_status, admission_kind) in [
        (
            quota_exceeded(),
            Some(StatusCode::TOO_MANY_REQUESTS),
            "request-quota-exceeded",
        ),
        (
            Err(RequestAdmissionError::Unavailable),
            Some(StatusCode::SERVICE_UNAVAILABLE),
            "request-admission-unavailable",
        ),
        (Ok(RequestAdmission::Accepted), None, ""),
    ] {
        let security = request_quota(result);
        let router = flaggo_contract_service::router(fixture.lifecycle.clone(), security.clone());
        for path in ["/HEALTH/LIVE/", "/health/ready"] {
            let response = router
                .clone()
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        assert!(security.calls.lock().unwrap().is_empty());
        for (method, path, body, operation, downstream_status, downstream_kind) in [
            (
                "GET",
                BASE.to_owned(),
                "",
                Operation::ReadContract,
                StatusCode::NOT_FOUND,
                "contract-version-not-found",
            ),
            (
                "PUT",
                BASE.to_owned(),
                "{",
                Operation::DeployContract,
                StatusCode::BAD_REQUEST,
                "invalid-request",
            ),
            (
                "POST",
                format!("{BASE}/validate"),
                mismatch.as_str(),
                Operation::ValidateContract,
                StatusCode::CONFLICT,
                "contract-resource-mismatch",
            ),
            (
                "POST",
                format!("{missing_version}/candidates"),
                "{",
                Operation::SubmitCandidate,
                StatusCode::BAD_REQUEST,
                "invalid-request",
            ),
            (
                "POST",
                format!(
                    "{missing_version}/executables/sha256:{}/activate",
                    "1".repeat(64)
                ),
                "{",
                Operation::ActivateCandidate,
                StatusCode::BAD_REQUEST,
                "invalid-request",
            ),
            (
                "GET",
                format!("{BASE}/versions?limit=0"),
                "",
                Operation::ReadContract,
                StatusCode::BAD_REQUEST,
                "invalid-request",
            ),
            (
                "GET",
                format!("{BASE}/versions/invalid-digest"),
                "",
                Operation::ReadContract,
                StatusCode::BAD_REQUEST,
                "invalid-request",
            ),
            (
                "GET",
                format!("{missing_version}/executables"),
                "",
                Operation::ReadContract,
                StatusCode::NOT_FOUND,
                "contract-version-not-found",
            ),
            (
                "GET",
                format!("{missing_version}/executables/history"),
                "",
                Operation::ReadContract,
                StatusCode::NOT_FOUND,
                "contract-version-not-found",
            ),
        ] {
            security.calls.lock().unwrap().clear();
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(&path)
                        .header("content-type", "application/json")
                        .header(CORRELATION_HEADER, "management-admission")
                        .body(Body::from(body.to_owned()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let expected = admission_status.unwrap_or(downstream_status);
            assert_eq!(response.status(), expected, "{method} {path}");
            assert_eq!(
                response.headers()[CORRELATION_HEADER],
                "management-admission"
            );
            assert_eq!(
                response.headers()["content-type"],
                "application/problem+json"
            );
            if expected == StatusCode::TOO_MANY_REQUESTS {
                assert_eq!(response.headers()["retry-after"], "13");
            } else {
                assert!(!response.headers().contains_key("retry-after"));
            }
            assert_eq!(
                *security.calls.lock().unwrap(),
                vec![(Some(NAME.into()), operation)]
            );
            let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
            let problem: Value = serde_json::from_slice(&bytes).unwrap();
            let kind = if admission_status.is_some() {
                admission_kind
            } else {
                downstream_kind
            };
            assert_eq!(
                problem["type"],
                format!("https://flaggo.dev/problems/{kind}")
            );
            assert_eq!(problem["instance"], path.split('?').next().unwrap());
            assert_eq!(problem["status"], expected.as_u16());
        }
    }
    assert!(
        fixture
            .lifecycle
            .get(&resource(NAME), None)
            .await
            .unwrap()
            .is_none()
    );
    fixture.close().await;
}

#[tokio::test]
async fn request_quota_counts_head_and_catalog_attempts() {
    let fixture = Fixture::new().await;
    fixture.deploy(&contract()).await;
    let catalog =
        "/v5/tenants/local/applications/tetris/environments/integration/decision-contract-catalog";
    for result in [quota_exceeded(), Ok(RequestAdmission::Accepted)] {
        let security = request_quota(result);
        let router = flaggo_contract_service::router(fixture.lifecycle.clone(), security.clone());
        for (method, path, name, operation, downstream) in [
            (
                "HEAD",
                BASE,
                Some(NAME),
                Operation::ReadContract,
                StatusCode::OK,
            ),
            ("GET", catalog, None, Operation::ReadCatalog, StatusCode::OK),
            (
                "HEAD",
                catalog,
                None,
                Operation::ReadCatalog,
                StatusCode::OK,
            ),
        ] {
            security.calls.lock().unwrap().clear();
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header("if-none-match", "*")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                if result == Ok(RequestAdmission::Accepted) {
                    downstream
                } else {
                    StatusCode::TOO_MANY_REQUESTS
                }
            );
            assert_eq!(
                *security.calls.lock().unwrap(),
                vec![(name.map(str::to_owned), operation)]
            );
            if result == Ok(RequestAdmission::Accepted) {
                assert_eq!(
                    to_bytes(response.into_body(), 4096)
                        .await
                        .unwrap()
                        .is_empty(),
                    method == "HEAD"
                );
            } else {
                assert_eq!(response.headers()["retry-after"], "13");
                assert!(!response.headers().contains_key("etag"));
                if method == "HEAD" {
                    assert!(
                        to_bytes(response.into_body(), 4096)
                            .await
                            .unwrap()
                            .is_empty()
                    );
                }
            }
        }
    }
    fixture.close().await;
}

#[tokio::test]
async fn request_quota_does_not_preempt_route_and_scope_failures() {
    let fixture = Fixture::new().await;
    let security = request_quota(quota_exceeded());
    let router = flaggo_contract_service::router(fixture.lifecycle.clone(), security.clone());
    for (method, path, expected) in [
        ("GET", "/not-a-product-route".into(), StatusCode::NOT_FOUND),
        (
            "GET",
            BASE.replace("/local/", "/%20/"),
            StatusCode::BAD_REQUEST,
        ),
        ("GET", BASE.replace(NAME, "%FF"), StatusCode::BAD_REQUEST),
        (
            "GET",
            format!("{BASE}/versions/%FF"),
            StatusCode::BAD_REQUEST,
        ),
        ("DELETE", BASE.into(), StatusCode::BAD_REQUEST),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(&path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{method} {path}");
        assert!(!response.headers().contains_key("retry-after"));
        assert!(security.calls.lock().unwrap().is_empty());
    }
    // The existing route middleware infers an operation before method dispatch.
    let catalog =
        "/v5/tenants/local/applications/tetris/environments/integration/decision-contract-catalog";
    for (result, expected) in [
        (quota_exceeded(), StatusCode::TOO_MANY_REQUESTS),
        (
            Ok(RequestAdmission::Accepted),
            StatusCode::METHOD_NOT_ALLOWED,
        ),
    ] {
        let security = request_quota(result);
        let response = flaggo_contract_service::router(fixture.lifecycle.clone(), security.clone())
            .oneshot(Request::put(catalog).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        assert_eq!(
            *security.calls.lock().unwrap(),
            vec![(None, Operation::DeployContract)]
        );
    }
    fixture.close().await;
}

async fn request(
    fixture: &Fixture,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    send(router(fixture.lifecycle.clone()), method, path, body).await
}

async fn send(
    app: axum::Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("x-flaggo-correlation-id", "contract-test");
    let body = if let Some(body) = body {
        request = request.header("content-type", "application/json");
        Body::from(serde_json::to_vec(&body).unwrap())
    } else {
        Body::empty()
    };
    let response = app.oneshot(request.body(body).unwrap()).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    assert_eq!(headers["x-flaggo-correlation-id"], "contract-test");
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    (
        status,
        headers,
        if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        },
    )
}

fn version_path(version: &Value) -> String {
    format!(
        "{BASE}/versions/{}",
        version["contractDigest"].as_str().unwrap()
    )
}

macro_rules! management {
    ($case:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            "../../../contracts/fixtures/management-v5/",
            $case,
            ".json"
        )))
        .unwrap()
    };
}

#[tokio::test]
async fn application_intent_is_independent_of_version_discovery_and_serving() {
    let fixture = Fixture::new().await;
    let absent = management!("objective-absent");
    let objective = absent["request"]["path"].as_str().unwrap();
    let declaration = management!("objective-declare")["request"]["body"].clone();
    let empty = &absent["expected"]["body"];
    assert_eq!(&request(&fixture, "GET", objective, None).await.2, empty);
    for _ in 0..2 {
        let (status, _, body) =
            request(&fixture, "PUT", objective, Some(declaration.clone())).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, declaration);
    }
    let r1 = management!("deploy-r1");
    let r2 = management!("deploy-r2");
    let base = r1["request"]["path"].as_str().unwrap();
    let mut accepted = Vec::new();
    for case in [&r1, &r2] {
        let input = case["request"]["body"].clone();
        let (status, headers, version) = request(&fixture, "PUT", base, Some(input.clone())).await;
        assert_eq!(status, StatusCode::CREATED, "{version}");
        assert_eq!(
            headers["location"],
            case["expected"]["headers"]["Location"].as_str().unwrap()
        );
        let mut expected = case["expected"]["body"].clone();
        expected["acceptedAt"] = version["acceptedAt"].clone();
        let contract: DecisionContract = flaggo_contract::strict_json::deserialize(
            &serde_json::to_vec(&expected["contract"]).unwrap(),
        )
        .unwrap();
        expected["contract"] = flaggo_contract::strict_json::to_value(&contract).unwrap();
        assert_eq!(version, expected);
        let (status, _, retry) = request(&fixture, "PUT", base, Some(input)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(retry, version);
        accepted.push(version);
    }
    let catalog = management!("catalog");
    let path = catalog["request"]["path"].as_str().unwrap();
    let expected = &catalog["expected"]["body"];
    assert_eq!(&request(&fixture, "GET", path, None).await.2, expected);
    let first = request(&fixture, "GET", &format!("{path}?limit=1"), None)
        .await
        .2;
    let cursor = first["nextCursor"].as_str().unwrap();
    let next = format!("{path}?limit=1&cursor={cursor}");
    let second = request(&fixture, "GET", &next, None).await.2;
    assert_eq!(first["versions"], json!([expected["versions"][0]]));
    assert_eq!(
        second,
        json!({"versions":[expected["versions"][1]],"nextCursor":null})
    );
    for query in ["limit=0", "limit=201", "cursor=bad", "cursor="] {
        assert_eq!(
            request(&fixture, "GET", &format!("{path}?{query}"), None)
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    let foreign = |path: &str| path.replace("/test/", "/prod/");
    assert_eq!(
        &request(&fixture, "GET", &foreign(objective), None).await.2,
        empty
    );
    assert_eq!(
        request(&fixture, "GET", &foreign(path), None).await.2,
        json!({"versions":[],"nextCursor":null})
    );
    assert_eq!(
        request(&fixture, "GET", &foreign(&next), None).await.0,
        StatusCode::BAD_REQUEST
    );
    let read = management!("read-r1");
    let exact = read["request"]["path"].as_str().unwrap();
    assert_eq!(
        request(&fixture, "GET", &foreign(exact), None).await.0,
        StatusCode::NOT_FOUND
    );
    for replacement in [
        json!({"declaration":"  Reduce latency.  "}),
        empty.clone(),
        empty.clone(),
    ] {
        assert_eq!(
            request(&fixture, "PUT", objective, Some(replacement.clone()))
                .await
                .2,
            replacement
        );
        assert_eq!(
            request(&fixture, "GET", objective, None).await.2,
            replacement
        );
        assert_eq!(request(&fixture, "GET", exact, None).await.2, accepted[0]);
        assert_eq!(request(&fixture, "GET", base, None).await.2, accepted[1]);
        assert_eq!(&request(&fixture, "GET", path, None).await.2, expected);
    }
    fixture.close().await;
}

#[tokio::test]
async fn invalid_route_identifiers_never_publish_a_version_or_activation() {
    let fixture = Fixture::new().await;
    for (field, value) in [
        ("tenant", "local"),
        ("application", "tetris"),
        ("environment", "integration"),
        ("name", NAME),
    ] {
        let mut body = contract();
        let path = BASE.replacen(&format!("/{value}"), &format!("/{value}%0A"), 1);
        if field == "name" {
            body[field] = format!("{value}\n").into();
        } else {
            body["authority"][field] = format!("{value}\n").into();
        }
        assert_eq!(
            request(&fixture, "PUT", &path, Some(body)).await.0,
            StatusCode::BAD_REQUEST,
            "{field}"
        );
    }
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM decision_contract_versions),
                (SELECT count(*) FROM decision_contract_current),
                (SELECT count(*) FROM decision_executables WHERE lifecycle_state = 'active')",
    )
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0, 0));
    fixture.close().await;
}

#[tokio::test]
async fn decision_and_present_authored_executable_require_json_objects() {
    let fixture = Fixture::new().await;
    let mut body = contract();
    let authored = body
        .as_object_mut()
        .unwrap()
        .remove("authoredExecutable")
        .unwrap();
    let positional = json!([
        body["authority"],
        body["name"],
        body["expression_syntax"],
        body["attributes"],
        body["result"],
        authored
    ]);
    let mut null = body.clone();
    null["authoredExecutable"] = Value::Null;
    let mut array = body.clone();
    array["authoredExecutable"] = json!([authored["rules"]]);
    let validate = format!("{BASE}/validate");
    for invalid in [null, positional, array] {
        for (method, path) in [("POST", validate.as_str()), ("PUT", BASE)] {
            assert_eq!(
                request(&fixture, method, path, Some(invalid.clone()))
                    .await
                    .0,
                StatusCode::BAD_REQUEST,
                "{method} {invalid}"
            );
        }
    }
    let (status, _, validation) = request(&fixture, "POST", &validate, Some(body.clone())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(validation["status"], "valid");
    let (status, _, version) = request(&fixture, "PUT", BASE, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(version["contractDigest"], validation["contractDigest"]);
    assert!(version["contract"].get("authoredExecutable").is_none());
    fixture.close().await;
}

#[tokio::test]
async fn v5_rejects_learning_and_implicit_clears_without_changing_intent() {
    let fixture = Fixture::new().await;
    let valid = management!("validate-authored");
    let validate = valid["request"]["path"].as_str().unwrap();
    let base = validate.strip_suffix("/validate").unwrap();
    assert_eq!(
        request(
            &fixture,
            "POST",
            validate,
            Some(valid["request"]["body"].clone())
        )
        .await
        .2,
        valid["expected"]["body"]
    );
    let declared = management!("objective-declare");
    let objective = declared["request"]["path"].as_str().unwrap();
    request(
        &fixture,
        "PUT",
        objective,
        Some(declared["request"]["body"].clone()),
    )
    .await;
    for sample in management!("invalid")["rejectedSamples"]
        .as_array()
        .unwrap()
    {
        let path = match sample["schemaRef"]
            .as_str()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap()
        {
            "DecisionContract" => base,
            "ApplicationObjective" => objective,
            _ => continue,
        };
        assert_eq!(
            request(&fixture, "PUT", path, Some(sample["body"].clone()))
                .await
                .0,
            StatusCode::BAD_REQUEST,
            "{sample}"
        );
    }
    for body in [json!([null]), Value::Null, json!({"declaration": false})] {
        assert_eq!(
            request(&fixture, "PUT", objective, Some(body)).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    let mismatch = management!("scope-mismatch");
    assert_eq!(
        request(
            &fixture,
            "PUT",
            mismatch["request"]["path"].as_str().unwrap(),
            Some(mismatch["request"]["body"].clone())
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        request(&fixture, "GET", base, None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        request(&fixture, "GET", objective, None).await.2,
        declared["expected"]["body"]
    );
    fixture.close().await;
}

#[tokio::test]
async fn objective_read_and_write_are_separately_authorized_before_body_handling() {
    struct Reader;

    #[async_trait::async_trait]
    impl RequestSecurity for Reader {
        async fn authenticate(&self, _: &HeaderMap) -> Result<Principal, SecurityError> {
            Ok(Principal {
                subject: "analysis".into(),
            })
        }

        async fn authorize(
            &self,
            _: &Principal,
            scope: &ResourceScope,
            name: Option<&str>,
            operation: Operation,
        ) -> Result<Access, SecurityError> {
            assert_eq!(scope, &resource(NAME).scope);
            assert_eq!(name, None);
            Ok(match operation {
                Operation::ReadObjective => Access::Allowed,
                Operation::WriteObjective => Access::Forbidden,
                _ => panic!("unexpected objective operation: {operation:?}"),
            })
        }
    }

    let fixture = Fixture::new().await;
    let path = "/v5/tenants/local/applications/tetris/environments/integration/objective";
    let app = flaggo_contract_service::router(fixture.lifecycle.clone(), Arc::new(Reader));
    for (method, status) in [
        ("GET", StatusCode::OK),
        ("HEAD", StatusCode::OK),
        ("PUT", StatusCode::FORBIDDEN),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status);
    }
    fixture.close().await;
}

#[tokio::test]
async fn validation_deployment_readiness_catalog_and_paging() {
    let fixture = Fixture::new().await;
    let document = contract();
    let (status, _, validation) = request(
        &fixture,
        "POST",
        &format!("{BASE}/validate"),
        Some(document.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(validation["status"], "valid");
    assert_eq!(
        validation["contractDigest"],
        "sha256:d77bb21738f73840a5e45635468a361287b2b1b0abe4d975f311de23192131cf"
    );
    assert_eq!(
        request(&fixture, "GET", BASE, None).await.0,
        StatusCode::NOT_FOUND
    );
    let (status, headers, version) = request(&fixture, "PUT", BASE, Some(document.clone())).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(headers["location"], version_path(&version));
    assert_eq!(version["contractDigest"], validation["contractDigest"]);
    assert_ne!(version["activeExecutableDigest"], Value::Null);
    let (status, headers, repeated) = request(&fixture, "PUT", BASE, Some(document)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!headers.contains_key("location"));
    assert_eq!(repeated, version);
    for path in [
        BASE.to_string(),
        version_path(&version),
        format!(
            "/V5/TENANTS/local/APPLICATIONS/tetris/ENVIRONMENTS/integration/DECISION-CONTRACTS/{NAME}/"
        ),
    ] {
        let (status, _, body) = request(&fixture, "GET", &path, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, version);
    }
    let (_, _, catalog) = request(
        &fixture,
        "GET",
        "/v5/tenants/local/applications/tetris/environments/integration/decision-contract-catalog",
        None,
    )
    .await;
    assert_eq!(
        catalog["versions"][0]["contractDigest"],
        version["contractDigest"]
    );
    let mut changed = contract();
    changed["result"]["default"] = 600.into();
    let newer = fixture.deploy(&changed).await;
    let (_, _, first) = request(&fixture, "GET", &format!("{BASE}/versions?limit=1"), None).await;
    assert_eq!(first["currentContractDigest"], newer["contractDigest"]);
    assert_eq!(first["versions"].as_array().unwrap().len(), 1);
    let cursor = first["nextCursor"].as_str().unwrap();
    let (_, _, second) = request(
        &fixture,
        "GET",
        &format!("{BASE}/versions?limit=1&cursor={cursor}"),
        None,
    )
    .await;
    assert_eq!(
        second["versions"][0]["contractDigest"],
        version["contractDigest"]
    );
    assert_eq!(second["nextCursor"], Value::Null);
    for query in [
        "limit=0",
        "limit=201",
        "limit=invalid",
        "cursor=bad",
        "limit=1&limit=2",
    ] {
        assert_eq!(
            request(&fixture, "GET", &format!("{BASE}/versions?{query}"), None)
                .await
                .0,
            StatusCode::BAD_REQUEST,
            "{query}"
        );
    }
    assert_eq!(
        request(&fixture, "GET", "/health/ready", None).await.2["status"],
        "ready"
    );
    assert_eq!(
        request(&fixture, "GET", "/health/live", None).await.2["service"],
        "flaggo-contract-service"
    );
    fixture.close().await;
}

#[tokio::test]
async fn candidate_admission_manual_activation_conflicts_and_history() {
    let fixture = Fixture::new().await;
    let version = fixture.deploy(&contract()).await;
    let path = version_path(&version);
    let candidate = submission(
        &version["contractDigest"],
        "cycle-1",
        "attributes.board_pressure >= 0.5",
        300,
    );
    let (status, _, admitted) = request(
        &fixture,
        "POST",
        &format!("{path}/candidates"),
        Some(candidate.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(admitted["created"], true);
    assert_eq!(admitted["lifecycleState"], "candidate");
    let retry = request(
        &fixture,
        "POST",
        &format!("{path}/candidates"),
        Some(candidate.clone()),
    )
    .await;
    assert_eq!(retry.0, StatusCode::OK);
    assert_eq!(retry.2["created"], false);
    assert_eq!(retry.2["createdAt"], admitted["createdAt"]);
    assert_eq!(
        request(
            &fixture,
            "POST",
            &format!("{path}/candidates"),
            Some(submission(
                &version["contractDigest"],
                "cycle-1",
                "true",
                400
            ))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let (_, _, catalog) = request(&fixture, "GET", &format!("{path}/executables"), None).await;
    assert_eq!(catalog["candidates"].as_array().unwrap().len(), 1);
    let active = &catalog["activeExecutable"];
    assert!(active.get("checkedExecutable").is_none());
    assert!(active.get("state").is_none());
    let command = json!({"expectedActiveExecutableDigest": active["executableDigest"],
        "expectedActiveStateVersion": active["stateVersion"], "expectedCandidateStateVersion": 0});
    let activation_path = format!(
        "{path}/executables/{}/activate",
        admitted["executableDigest"].as_str().unwrap()
    );
    let (status, _, activated) =
        request(&fixture, "POST", &activation_path, Some(command.clone())).await;
    assert_eq!(status, StatusCode::OK, "{activated}");
    assert_eq!(activated["executable"]["lifecycleState"], "active");
    assert_eq!(activated["executable"]["stateVersion"], 3);
    assert_eq!(
        request(&fixture, "POST", &activation_path, Some(command))
            .await
            .0,
        StatusCode::CONFLICT
    );
    let retry = request(
        &fixture,
        "POST",
        &format!("{path}/candidates"),
        Some(candidate),
    )
    .await;
    assert_eq!(retry.0, StatusCode::OK);
    assert_eq!(retry.2["lifecycleState"], "active");
    let (_, _, history) = request(
        &fixture,
        "GET",
        &format!("{path}/executables/history?limit=1"),
        None,
    )
    .await;
    assert_eq!(history["executables"].as_array().unwrap().len(), 1);
    assert!(history["nextCursor"].is_string());
    let cursor = history["nextCursor"].as_str().unwrap();
    let (_, _, next) = request(
        &fixture,
        "GET",
        &format!("{path}/executables/history?limit=1&cursor={cursor}"),
        None,
    )
    .await;
    assert_eq!(next["executables"].as_array().unwrap().len(), 1);
    let mut newer = contract();
    newer["result"]["default"] = 600.into();
    fixture.deploy(&newer).await;
    let older = request(
        &fixture,
        "POST",
        &format!("{path}/candidates"),
        Some(submission(&version["contractDigest"], "older", "true", 450)),
    )
    .await;
    assert_eq!(older.0, StatusCode::CREATED);
    assert_eq!(older.2["contractDigest"], version["contractDigest"]);
    assert_eq!(older.2["lifecycleState"], "candidate");
    fixture.close().await;
}

#[tokio::test]
async fn v5_exact_candidate_exchanges_preserve_both_serving_versions() {
    let fixture = Fixture::new().await;
    let r1 = fixture
        .deploy(&management!("deploy-r1")["request"]["body"])
        .await;
    let r2 = fixture
        .deploy(&management!("deploy-r2")["request"]["body"])
        .await;
    let case = management!("admit-r1");
    let path = case["request"]["path"].as_str().unwrap();
    let mut body = case["request"]["body"].clone();
    body["rules"][0]["return"]["value"] = json!(5);
    assert_eq!(
        request(&fixture, "POST", path, Some(body.clone())).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    body["rules"] = json!([]);
    assert_eq!(
        request(&fixture, "POST", path, Some(body.clone())).await.0,
        StatusCode::BAD_REQUEST
    );
    let mut unbound = case["request"]["body"].clone();
    unbound.as_object_mut().unwrap().remove("contractDigest");
    assert_eq!(
        request(&fixture, "POST", path, Some(unbound)).await.0,
        StatusCode::BAD_REQUEST
    );
    let mut created_at = Value::Null;
    for case in [
        management!("admit-r1"),
        management!("retarget"),
        management!("rebind-cycle"),
        management!("conflict"),
        management!("admit-r2"),
        management!("activate-r2"),
        management!("activation-conflict"),
        management!("activate-dormant"),
        management!("replay-r1"),
    ] {
        let input = &case["request"];
        let (status, _, actual) = request(
            &fixture,
            "POST",
            input["path"].as_str().unwrap(),
            Some(input["body"].clone()),
        )
        .await;
        let expected = &case["expected"]["body"];
        assert_eq!(
            json!(status.as_u16()),
            case["expected"]["status"],
            "{}: {actual}",
            case["name"]
        );
        if status.is_client_error() {
            assert_eq!(actual["type"], expected["type"]);
        } else if expected.get("executable").is_some() {
            assert_eq!(
                actual["executable"]["executableDigest"],
                expected["executable"]["executableDigest"]
            );
            assert_eq!(
                actual["executable"]["provenance"],
                expected["executable"]["provenance"]
            );
            assert_eq!(actual["supersededCandidateCount"], 0);
        } else {
            for key in [
                "contractDigest",
                "executableDigest",
                "lifecycleState",
                "created",
            ] {
                assert_eq!(actual[key], expected[key], "{key}");
            }
            if actual["contractDigest"] == r1["contractDigest"] {
                if actual["created"] == true {
                    created_at = actual["createdAt"].clone();
                } else {
                    assert_eq!(actual["createdAt"], created_at);
                }
            }
        }
        if case["name"] == "v5-activation-conflict" {
            let catalog = path.replace("/candidates", "/executables");
            let catalog = request(&fixture, "GET", &catalog, None).await.2;
            assert_eq!(
                catalog["activeExecutable"]["executableDigest"],
                r1["activeExecutableDigest"]
            );
            assert_eq!(catalog["candidates"].as_array().unwrap().len(), 1);
        }
    }
    for (version, admission) in [(r1, management!("admit-r1")), (r2, management!("admit-r2"))] {
        let active = fixture
            .executables
            .get_active(version["contractDigest"].as_str().unwrap(), None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            active.executable_digest,
            admission["expected"]["body"]["executableDigest"]
        );
    }
    fixture.close().await;
}

#[tokio::test]
async fn default_authority_is_ready_when_authored_rules_are_absent_or_opaque() {
    let fixture = Fixture::new().await;
    for opaque in [false, true] {
        let mut document = contract();
        document["name"] = if opaque {
            "default.opaque"
        } else {
            "default.absent"
        }
        .into();
        if opaque {
            for rule in document["authoredExecutable"]["rules"]
                .as_array_mut()
                .unwrap()
            {
                rule["when"] = json!({"condition": "the player needs assistance"});
            }
        } else {
            document
                .as_object_mut()
                .unwrap()
                .remove("authoredExecutable");
        }
        let version = fixture.deploy(&document).await;
        let active = fixture
            .executables
            .get_active(version["contractDigest"].as_str().unwrap(), None)
            .await
            .unwrap()
            .unwrap();
        assert!(active.executable.rules.is_empty());
        assert_eq!(version["activeExecutableDigest"], active.executable_digest);
        assert!(
            fixture
                .lifecycle
                .get(&resource(document["name"].as_str().unwrap()), None)
                .await
                .unwrap()
                .is_some()
        );
    }
    fixture.close().await;
}

#[tokio::test]
async fn typed_projections_preserve_raw_numbers_and_leading_source_discriminators() {
    let fixture = Fixture::new().await;
    let mut document = contract();
    document["result"]["schema"]["minimum"] = 0.into();
    let raw = serde_json::to_string(&document)
        .unwrap()
        .replace("\"default\":500", "\"default\":1e-999")
        .replace("\"value\":250", "\"value\":1e-999");
    let response = router(fixture.lifecycle.clone())
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(BASE)
                .header("content-type", "application/json")
                .body(Body::from(raw))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = to_bytes(response.into_body(), 262_144).await.unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(body.contains("\"default\":1e-999"), "{body}");
    assert!(body.contains("\"value\":1e-999"), "{body}");
    let version: Value = serde_json::from_slice(&bytes).unwrap();
    let decoded: DecisionContract = flaggo_contract::strict_json::deserialize(
        &serde_json::to_vec(&version["contract"]).unwrap(),
    )
    .unwrap();
    assert_eq!(decoded.name, NAME);
    for path in [
        BASE.to_string(),
        version_path(&version),
        format!("{}/executables", version_path(&version)),
        format!("{}/executables/history", version_path(&version)),
    ] {
        let response = router(fixture.lifecycle.clone())
            .oneshot(Request::builder().uri(&path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 262_144).await.unwrap();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(body.contains("\"value\":1e-999"), "{path}: {body}");
    }
    fixture.close().await;
}

#[tokio::test]
async fn native_faults_provenance_validation_and_dependency_failures() {
    let fixture = Fixture::new().await;
    let version = fixture.deploy(&contract()).await;
    let path = format!("{}/candidates", version_path(&version));
    let mut invalid = contract();
    invalid["result"]["default"] = 1.into();
    let validation = request(
        &fixture,
        "POST",
        &format!("{BASE}/validate"),
        Some(invalid.clone()),
    )
    .await;
    assert_eq!(validation.0, StatusCode::OK);
    assert_eq!(validation.2["status"], "invalid");
    assert_eq!(
        request(&fixture, "PUT", BASE, Some(invalid)).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let mut mismatch = contract();
    mismatch["name"] = "other".into();
    assert_eq!(
        request(&fixture, "PUT", BASE, Some(mismatch)).await.0,
        StatusCode::CONFLICT
    );
    let mut authority = contract();
    authority["authority"]["tenant"] = "other".into();
    assert_eq!(
        request(&fixture, "PUT", BASE, Some(authority)).await.2["type"],
        "https://flaggo.dev/problems/contract-resource-mismatch"
    );
    for text in [
        " ".into(),
        "\n".into(),
        "x".repeat(257),
        "\u{1f600}".repeat(129),
    ] {
        let mut candidate = submission(&version["contractDigest"], "cycle", "true", 300);
        candidate["provenance"]["cycleId"] = text.into();
        assert_eq!(
            request(&fixture, "POST", &path, Some(candidate)).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        request(
            &fixture,
            "POST",
            &path,
            Some(submission(
                &version["contractDigest"],
                &"\u{1f600}".repeat(128),
                "true",
                300
            ))
        )
        .await
        .0,
        StatusCode::CREATED
    );
    assert_eq!(
        request(
            &fixture,
            "POST",
            &path,
            Some(submission(
                &version["contractDigest"],
                "invalid",
                "attributes.missing",
                300
            ))
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    for (body, content_type, status) in [
        ("{}", "text/plain", StatusCode::UNSUPPORTED_MEDIA_TYPE),
        ("{}", "application/json", StatusCode::BAD_REQUEST),
        ("null", "application/json", StatusCode::BAD_REQUEST),
        (
            "{\"rules\":[],\"provenance\":{}}",
            "application/json",
            StatusCode::BAD_REQUEST,
        ),
        (
            "{\"rules\":[],\"provenance\":null}",
            "application/json",
            StatusCode::BAD_REQUEST,
        ),
        (
            "{\"rules\":[],\"rules\":[],\"provenance\":{}}",
            "application/json",
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let response = router(fixture.lifecycle.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(&path)
                    .header("content-type", content_type)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{body}");
    }
    fixture.contracts.close().await;
    for path in [
        BASE,
        "/v5/tenants/local/applications/tetris/environments/integration/objective",
        "/v5/tenants/local/applications/tetris/environments/integration/decision-contract-catalog",
    ] {
        let response = request(&fixture, "GET", path, None).await;
        assert_eq!(response.0, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.1["retry-after"], "1");
    }
    fixture.close().await;
}

#[tokio::test]
async fn concurrent_deployments_preserve_readiness_and_acceptance_time() {
    let fixture = Fixture::new().await;
    let contract: DecisionContract = serde_json::from_value(contract()).unwrap();
    let resource = resource(NAME);
    let (left, right) = tokio::join!(
        fixture.lifecycle.deploy(&resource, &contract),
        fixture.lifecycle.deploy(&resource, &contract)
    );
    let left = left.unwrap();
    let right = right.unwrap();
    assert_ne!(left.1, right.1);
    assert_eq!(left.0, right.0);
    assert!(
        fixture
            .lifecycle
            .get(&resource, None)
            .await
            .unwrap()
            .is_some()
    );
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM decision_executables WHERE lifecycle_state = 'active'",
    )
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(count, 1);
    fixture.close().await;
}

#[tokio::test]
async fn worker_rejects_corruption_without_rewriting_and_continues_other_contracts() {
    for mutation in [
        "canonical",
        "checksum",
        "references",
        "rules",
        "base64",
        "json",
    ] {
        let fixture = Fixture::new().await;
        let version = fixture.deploy(&contract()).await;
        let path = version_path(&version);
        let admitted = request(
            &fixture,
            "POST",
            &format!("{path}/candidates"),
            Some(submission(
                &version["contractDigest"],
                "corrupt",
                "true",
                300,
            )),
        )
        .await
        .2;
        let digest = admitted["executableDigest"].as_str().unwrap();
        let original: Vec<u8> = sqlx::query_scalar(
            "SELECT checked_executable_json FROM decision_executables WHERE executable_digest = ?",
        )
        .bind(digest)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        let mut corrupt: Value = serde_json::from_slice(&original).unwrap();
        match mutation {
            "canonical" => corrupt["rules"][0]["predicate"]["canonicalExpression"] = "false".into(),
            "checksum" => {
                corrupt["rules"][0]["predicate"]["checkedAstDigest"] =
                    format!("sha256:{}", "0".repeat(64)).into()
            }
            "references" => {
                corrupt["rules"][0]["predicate"]["referencedAttributes"] = json!(["board_pressure"])
            }
            "rules" => corrupt["rules"] = json!([]),
            "base64" => corrupt["rules"][0]["predicate"]["checkedAst"] = "!".into(),
            "json" => {}
            _ => unreachable!(),
        }
        let corrupt = if mutation == "json" {
            b"{".to_vec()
        } else {
            serde_json::to_vec(&corrupt).unwrap()
        };
        sqlx::query(
        "UPDATE decision_executables SET checked_executable_json = ? WHERE executable_digest = ?",
    )
    .bind(&corrupt)
    .bind(digest)
    .execute(&fixture.pool)
    .await
    .unwrap();
        let mut second = contract();
        second["name"] = "tetris.other".into();
        let second = fixture.deploy(&second).await;
        let second_admitted = request(
            &fixture,
            "POST",
            &format!(
                "/v5/tenants/local/applications/tetris/environments/integration/decision-contracts/tetris.other/versions/{}/candidates",
                second["contractDigest"].as_str().unwrap()
            ),
            Some(submission(&second["contractDigest"], "valid", "true", 400)),
        )
        .await
        .2;
        ActivationWorker::new(
            fixture.lifecycle.clone(),
            Arc::new(flaggo_core_conformance::Allow),
        )
        .run_once()
        .await
        .unwrap();
        let state: String = sqlx::query_scalar(
            "SELECT lifecycle_state FROM decision_executables WHERE executable_digest = ?",
        )
        .bind(digest)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert_eq!(state, "inactive", "{mutation}");
        assert_eq!(
            fixture
                .executables
                .get_active(version["contractDigest"].as_str().unwrap(), None)
                .await
                .unwrap()
                .unwrap()
                .executable_digest,
            version["activeExecutableDigest"].as_str().unwrap()
        );
        assert_eq!(
            fixture
                .executables
                .get_active(second["contractDigest"].as_str().unwrap(), None)
                .await
                .unwrap()
                .unwrap()
                .executable_digest,
            second_admitted["executableDigest"].as_str().unwrap()
        );
        let after: Vec<u8> = sqlx::query_scalar(
            "SELECT checked_executable_json FROM decision_executables WHERE executable_digest = ?",
        )
        .bind(digest)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert_eq!(after, corrupt);
        fixture.close().await;
    }
}

#[tokio::test]
async fn candidate_writes_recheck_operation_access_without_recharging_or_cancelling_pending_work() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    #[derive(Default)]
    struct Policy {
        charged: AtomicUsize,
        worker_allowed: AtomicBool,
    }
    #[async_trait::async_trait]
    impl RequestSecurity for Policy {
        async fn authenticate(&self, headers: &HeaderMap) -> Result<Principal, SecurityError> {
            TrustedLocal.authenticate(headers).await
        }
        async fn authorize(
            &self,
            principal: &Principal,
            scope: &ResourceScope,
            name: Option<&str>,
            operation: Operation,
        ) -> Result<Access, SecurityError> {
            assert_eq!(scope, &resource(NAME).scope);
            assert_eq!(name, Some(NAME));
            let allowed = if principal.subject == "worker" {
                assert_eq!(operation, Operation::ActivateCandidate);
                self.worker_allowed.load(Ordering::SeqCst)
            } else {
                assert!(matches!(
                    operation,
                    Operation::SubmitCandidate | Operation::ActivateCandidate
                ));
                self.charged.load(Ordering::SeqCst) == 0
            };
            Ok(if allowed {
                Access::Allowed
            } else {
                Access::Forbidden
            })
        }
        async fn admit_authorized(
            &self,
            _: &Principal,
            _: &ResourceScope,
            _: Option<&str>,
            _: Operation,
        ) -> Result<RequestAdmission, RequestAdmissionError> {
            self.charged.fetch_add(1, Ordering::SeqCst);
            Ok(RequestAdmission::Accepted)
        }
    }
    let fixture = Fixture::new().await;
    let version = fixture.deploy(&contract()).await;
    let path = version_path(&version);
    let post = format!("{path}/candidates");
    let body = submission(&version["contractDigest"], "worker", "true", 400);
    let policy = Arc::new(Policy::default());
    let app = flaggo_contract_service::router(fixture.lifecycle.clone(), policy.clone());
    assert_eq!(
        send(app.clone(), "POST", &post, Some(body.clone())).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(policy.charged.swap(0, Ordering::SeqCst), 1);
    let (status, _, admitted) = request(&fixture, "POST", &post, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED);
    let mut changed = contract();
    changed["result"]["default"] = 650.into();
    let newer = fixture.deploy(&changed).await;
    let candidate = admitted["executableDigest"].as_str().unwrap();
    let command = json!({"expectedActiveExecutableDigest": version["activeExecutableDigest"],
        "expectedActiveStateVersion": 2, "expectedCandidateStateVersion": 0});
    let activate = format!("{path}/executables/{candidate}/activate");
    assert_eq!(
        send(app, "POST", &activate, Some(command)).await.0,
        StatusCode::FORBIDDEN
    );
    let mut worker = ActivationWorker::new(
        fixture.lifecycle.clone(),
        Arc::new(CandidateActor {
            principal: Principal {
                subject: "worker".into(),
            },
            security: policy.clone(),
        }),
    );
    worker.run_once().await.unwrap();
    let catalog = request(&fixture, "GET", &format!("{path}/executables"), None)
        .await
        .2;
    assert_eq!(
        catalog["activeExecutable"]["executableDigest"],
        version["activeExecutableDigest"]
    );
    assert_eq!(catalog["candidates"][0]["executableDigest"], candidate);
    policy.worker_allowed.store(true, Ordering::SeqCst);
    worker.run_once().await.unwrap();
    assert_eq!(policy.charged.load(Ordering::SeqCst), 1);
    assert_eq!(
        fixture
            .executables
            .get_active(version["contractDigest"].as_str().unwrap(), None)
            .await
            .unwrap()
            .unwrap()
            .executable_digest,
        admitted["executableDigest"].as_str().unwrap()
    );
    assert_eq!(
        fixture
            .executables
            .get_active(newer["contractDigest"].as_str().unwrap(), None)
            .await
            .unwrap()
            .unwrap()
            .executable_digest,
        newer["activeExecutableDigest"]
    );
    fixture.close().await;
}

#[test]
fn activation_interval_configuration_is_strict_and_bounded() {
    use flaggo_contract_service::worker::poll_interval;
    assert_eq!(poll_interval(None).unwrap(), Duration::from_secs(5));
    assert_eq!(poll_interval(Some(" \t")).unwrap(), Duration::from_secs(5));
    assert_eq!(
        poll_interval(Some("0001")).unwrap(),
        Duration::from_millis(1)
    );
    for invalid in [
        "0",
        "-1",
        "+1",
        " 1",
        "1 ",
        "1.5",
        "922337203685478",
        "18446744073709551616",
    ] {
        assert!(poll_interval(Some(invalid)).is_err(), "{invalid}");
    }
}

#[test]
fn native_timestamp_and_pool_timeout_keep_reference_http_and_telemetry_categories() {
    use flaggo_contract_service::ServiceError;
    let timestamp =
        ServiceError::ContractStore(flaggo_contract_store::ContractStoreError::Timestamp(
            flaggo_contract_store::timestamp::TimestampError("invalid round-trip timestamp".into()),
        ));
    assert_eq!(timestamp.problem().status, StatusCode::BAD_REQUEST);
    assert_eq!(timestamp.classification(), ("invalid", "validation"));
    let timeout = ServiceError::ExecutableStore(
        flaggo_executable_store::ExecutableStoreError::Database(sqlx::Error::PoolTimedOut),
    );
    assert_eq!(timeout.problem().status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(timeout.problem().retry_after_seconds, Some(1));
    assert_eq!(timeout.classification(), ("unavailable", "timeout"));
}

#[tokio::test]
async fn startup_rejects_invalid_configuration_before_opening_database() {
    let directory = tempfile::tempdir().unwrap();
    for (key, value) in [
        ("FLAGGO_CONTRACT_LISTEN_ADDRESS", "invalid"),
        ("FLAGGO_CONTRACT_ACTIVATION_POLL_INTERVAL_MS", "+1"),
    ] {
        let database = directory.path().join("must-not-exist.db");
        let output = support::rust_command()
            .env("FLAGGO_CONTRACT_DATABASE_PATH", &database)
            .env("FLAGGO_CONTRACT_LISTEN_ADDRESS", "127.0.0.1:0")
            .env("FLAGGO_CONTRACT_ACTIVATION_POLL_INTERVAL_MS", "5000")
            .env(key, value)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(!database.exists());
        let log = String::from_utf8_lossy(&output.stdout);
        assert!(log.contains("flaggo.service.failed"), "{log}");
        assert!(log.contains("configuration"), "{log}");
    }
}

#[test]
fn legacy_configuration_requires_explicit_rust_settings_without_creating_state() {
    let directory = tempfile::tempdir().unwrap();
    support::assert_legacy_configuration_rejected(
        support::rust_command,
        directory.path(),
        "FLAGGO_CONTRACT_DATABASE_PATH",
        "FLAGGO_CONTRACT_LISTEN_ADDRESS",
    );
}

#[tokio::test]
async fn real_process_activates_persisted_pending_candidates_before_readiness() {
    let fixture = Fixture::new().await;
    let version = fixture.deploy(&contract()).await;
    let admitted = request(
        &fixture,
        "POST",
        &format!("{}/candidates", version_path(&version)),
        Some(submission(
            &version["contractDigest"],
            "restart",
            "true",
            300,
        )),
    )
    .await
    .2;
    let database = fixture.directory.path().join("http.db");
    let server = Server::rust(
        &database,
        &fixture.directory.path().join("rust.log"),
        None,
        "300000",
    )
    .await;
    let current: Value = client()
        .get(format!("{}{BASE}", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        current["activeExecutableDigest"],
        admitted["executableDigest"]
    );
    drop(server);
    let restarted = Server::rust(
        &database,
        &fixture.directory.path().join("restarted.log"),
        None,
        "300000",
    )
    .await;
    let current_after: Value = client()
        .get(format!("{}{BASE}", restarted.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(current_after, current);
    drop(restarted);
    fixture.close().await;
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}

async fn wait_active(client: &reqwest::Client, server: &Server, digest: &Value) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let current: Value = client
            .get(format!("{}{BASE}", server.base))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if current["activeExecutableDigest"] == *digest {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "Candidate did not activate: {current}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn real_otlp_contains_bounded_contract_metrics_nested_spans_and_lifecycle_logs() {
    use support::capture::{Collector, string};
    let collector = Collector::start().await;
    let fixture = Fixture::new().await;
    let mut corrupt_contract = contract();
    corrupt_contract["name"] = "tetris.corrupt".into();
    let corrupt_version = fixture.deploy(&corrupt_contract).await;
    let corrupt_candidate = fixture
        .lifecycle
        .submit(
            &flaggo_core_conformance::Allow,
            &resource("tetris.corrupt"),
            corrupt_version["contractDigest"].as_str().unwrap(),
            serde_json::from_value(submission(
                &corrupt_version["contractDigest"],
                "corrupt-export",
                "true",
                300,
            ))
            .unwrap(),
        )
        .await
        .unwrap()
        .0;
    sqlx::query(
        "UPDATE decision_executables SET checked_executable_json = ? WHERE executable_digest = ?",
    )
    .bind(b"{".as_slice())
    .bind(&corrupt_candidate.executable_digest)
    .execute(&fixture.pool)
    .await
    .unwrap();
    let server = Server::rust(
        &fixture.directory.path().join("http.db"),
        &fixture.directory.path().join("rust.log"),
        Some(&collector.endpoint),
        "50",
    )
    .await;
    let client = client();
    let response = client
        .put(format!("{}{BASE}", server.base))
        .header("x-flaggo-correlation-id", "contract-export")
        .header(
            "traceparent",
            "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01",
        )
        .json(&contract())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    let version: Value = response.json().await.unwrap();
    assert_eq!(
        client
            .post(format!("{}{BASE}/validate", server.base))
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    let path = version_path(&version);
    let response = client
        .post(format!("{}{path}/candidates", server.base))
        .json(&submission(
            &version["contractDigest"],
            "export",
            "true",
            300,
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    let admitted: Value = response.json().await.unwrap();
    wait_active(&client, &server, &admitted["executableDigest"]).await;
    let invalid = client
        .post(format!("{}{path}/candidates", server.base))
        .json(&submission(
            &version["contractDigest"],
            "bad",
            "attributes.unknown",
            300,
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 422);
    for path in [
        BASE.to_string(),
        "/v5/tenants/local/applications/tetris/environments/integration/decision-contract-catalog"
            .into(),
        format!("{BASE}/versions"),
        format!("{path}/executables/history"),
    ] {
        assert!(
            client
                .get(format!("{}{path}", server.base))
                .send()
                .await
                .unwrap()
                .status()
                .is_success()
        );
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        {
            let captured = collector.received.lock().unwrap();
            let names: std::collections::BTreeSet<_> = captured
                .metrics
                .iter()
                .flat_map(|request| &request.resource_metrics)
                .flat_map(|resource| &resource.scope_metrics)
                .flat_map(|scope| &scope.metrics)
                .map(|metric| metric.name.as_str())
                .collect();
            let have_logs = captured
                .logs
                .iter()
                .flat_map(|request| &request.resource_logs)
                .flat_map(|resource| &resource.scope_logs)
                .flat_map(|scope| &scope.log_records)
                .any(|record| {
                    string(&record.attributes, "event.name").as_deref()
                        == Some("flaggo.candidate.rejected")
                });
            let have_resolution = captured
                .logs
                .iter()
                .flat_map(|request| &request.resource_logs)
                .flat_map(|resource| &resource.scope_logs)
                .flat_map(|scope| &scope.log_records)
                .any(|record| {
                    string(&record.attributes, "event.name").as_deref()
                        == Some("flaggo.activation.resolved")
                });
            if names.contains("flaggo.contract.operations")
                && names.contains("flaggo.contract.operation.duration")
                && names.contains("flaggo.candidate.submissions")
                && names.contains("flaggo.activation.attempts")
                && have_logs
                && have_resolution
                && !captured.traces.is_empty()
            {
                break;
            }
        }
        assert!(Instant::now() < deadline, "Missing Contract OTLP signals");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    {
        use opentelemetry_proto::tonic::metrics::v1::metric;
        let captured = collector.received.lock().unwrap();
        let mut span_names = std::collections::BTreeSet::new();
        let mut spans = Vec::new();
        for resource in captured
            .traces
            .iter()
            .flat_map(|request| &request.resource_spans)
        {
            assert_eq!(
                string(
                    &resource.resource.as_ref().unwrap().attributes,
                    "service.name"
                )
                .as_deref(),
                Some("flaggo-contract-service")
            );
            for scope in &resource.scope_spans {
                assert_eq!(
                    scope.scope.as_ref().unwrap().name,
                    "flaggo.contract-service"
                );
                assert_eq!(
                    scope.scope.as_ref().unwrap().version,
                    env!("CARGO_PKG_VERSION")
                );
                for span in &scope.spans {
                    span_names.insert(span.name.as_str());
                    spans.push(span);
                }
            }
        }
        for name in [
            "flaggo.contract.deploy",
            "flaggo.contract.validate",
            "flaggo.candidate.submit",
            "flaggo.candidate.activate",
        ] {
            assert!(span_names.contains(name), "Missing {name}");
        }
        let deploy = spans
            .iter()
            .find(|span| span.name == "flaggo.contract.deploy")
            .unwrap();
        let validate = spans
            .iter()
            .find(|span| {
                span.name == "flaggo.contract.validate" && span.parent_span_id == deploy.span_id
            })
            .unwrap();
        assert_eq!(validate.trace_id, deploy.trace_id);
        assert_eq!(
            string(&deploy.attributes, "flaggo.request.correlation_id").as_deref(),
            Some("contract-export")
        );
        assert_eq!(
            string(&deploy.attributes, "flaggo.contract.digest"),
            version["contractDigest"].as_str().map(str::to_string)
        );
        assert_eq!(
            deploy.trace_id,
            [
                1, 35, 69, 103, 137, 171, 205, 239, 1, 35, 69, 103, 137, 171, 205, 239
            ]
        );
        let mut rejected_activation_metric = false;
        for scope in captured
            .metrics
            .iter()
            .flat_map(|request| &request.resource_metrics)
            .flat_map(|resource| &resource.scope_metrics)
        {
            assert_eq!(
                scope.scope.as_ref().unwrap().name,
                "flaggo.contract-service"
            );
            assert_eq!(
                scope.scope.as_ref().unwrap().version,
                env!("CARGO_PKG_VERSION")
            );
            for metric in &scope.metrics {
                let attributes: Vec<_> = match metric.data.as_ref().unwrap() {
                    metric::Data::Sum(sum) => sum
                        .data_points
                        .iter()
                        .map(|point| &point.attributes)
                        .collect(),
                    metric::Data::Histogram(histogram) => histogram
                        .data_points
                        .iter()
                        .map(|point| &point.attributes)
                        .collect(),
                    _ => panic!("Unexpected metric data: {}", metric.name),
                };
                for attributes in attributes {
                    if metric.name == "flaggo.activation.attempts"
                        && string(attributes, "flaggo.operation.outcome").as_deref()
                            == Some("rejected")
                        && string(attributes, "flaggo.failure.category").as_deref()
                            == Some("integrity")
                    {
                        rejected_activation_metric = true;
                    }
                    for attribute in attributes {
                        assert!(
                            matches!(
                                attribute.key.as_str(),
                                "flaggo.operation.name"
                                    | "flaggo.operation.outcome"
                                    | "flaggo.failure.category"
                                    | "http.request.method"
                                    | "http.response.status_code"
                                    | "http.route"
                            ),
                            "Unbounded dimension: {}",
                            attribute.key
                        );
                    }
                    if metric.name == "flaggo.candidate.submissions"
                        || metric.name == "flaggo.activation.attempts"
                    {
                        assert!(
                            attributes
                                .iter()
                                .all(|attribute| attribute.key != "flaggo.operation.name")
                        );
                    }
                }
            }
        }
        assert!(
            rejected_activation_metric,
            "Missing emitted integrity-rejection activation metric"
        );
        assert_eq!(
            spans
                .iter()
                .filter(|span| span.name == "flaggo.contract.validate")
                .count(),
            1,
            "Body decoding must precede lifecycle instrumentation"
        );
        let mut events = std::collections::BTreeSet::new();
        for scope in captured
            .logs
            .iter()
            .flat_map(|request| &request.resource_logs)
            .flat_map(|resource| &resource.scope_logs)
        {
            assert_eq!(
                scope.scope.as_ref().unwrap().name,
                "flaggo.contract-service"
            );
            assert_eq!(
                scope.scope.as_ref().unwrap().version,
                env!("CARGO_PKG_VERSION")
            );
            for record in &scope.log_records {
                if let Some(event) = string(&record.attributes, "event.name") {
                    events.insert(event);
                }
            }
        }
        for event in [
            "flaggo.candidate.admitted",
            "flaggo.activation.completed",
            "flaggo.candidate.rejected",
            "flaggo.activation.resolved",
        ] {
            assert!(events.contains(event), "Missing {event}");
        }
    }
    drop(server);
    collector.close().await;
    fixture.close().await;
}

#[tokio::test]
#[ignore = "Historical v3 parity only; rerun from its recorded legacy revision, not as scoped v4 conformance"]
async fn actual_dotnet_management_and_cross_producer_activation() {
    for producer in ["dotnet", "rust"] {
        let fixture = Fixture::new().await;
        let database = fixture.directory.path().join("http.db");
        let log = fixture.directory.path().join("producer.log");
        let produced = if producer == "dotnet" {
            Server::dotnet("contract", &database, &log).await
        } else {
            Server::rust(&database, &log, None, "300000").await
        };
        let client = client();
        let response = client
            .put(format!("{}{BASE}", produced.base))
            .json(&contract())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 201);
        let version: Value = response.json().await.unwrap();
        assert_eq!(
            version["contractDigest"],
            "sha256:d77bb21738f73840a5e45635468a361287b2b1b0abe4d975f311de23192131cf"
        );
        drop(produced);
        let reference = Server::dotnet(
            "contract",
            &database,
            &fixture.directory.path().join("reference.log"),
        )
        .await;
        let replacement = Server::rust(
            &database,
            &fixture.directory.path().join("replacement.log"),
            None,
            "300000",
        )
        .await;
        let path = version_path(&version);
        let missing = format!("sha256:{}", "0".repeat(64));
        let mut cases = vec![
            ("GET", BASE.to_string(), None, 200),
            ("GET", path.clone(), None, 200),
            ("GET", format!("{BASE}/versions?limit=1"), None, 200),
            (
                "GET",
                "/v3/decision-contract-catalog/current".into(),
                None,
                200,
            ),
            ("GET", format!("{path}/executables"), None, 200),
            ("GET", format!("{path}/executables/history"), None, 200),
            ("POST", format!("{BASE}/validate"), Some(contract()), 200),
            ("PUT", BASE.to_string(), Some(contract()), 200),
            ("GET", format!("{BASE}/versions/{missing}"), None, 404),
            ("GET", format!("{BASE}/versions/invalid"), None, 400),
            ("GET", format!("/V3/DECISION-CONTRACTS/{NAME}/"), None, 200),
            (
                "GET",
                format!("/v3/decision-contracts/{}/", NAME.to_ascii_lowercase()),
                None,
                404,
            ),
            ("GET", "/missing".into(), None, 404),
            ("POST", BASE.to_string(), None, 405),
        ];
        for query in [
            "limit=0",
            "limit=201",
            "limit=bad",
            "cursor=bad",
            "limit=1&limit=2",
            "limit=+1",
            "LIMIT=1",
            "limit=",
        ] {
            cases.push((
                "GET",
                format!("{BASE}/versions?{query}"),
                None,
                if ["limit=+1", "LIMIT=1"].contains(&query) {
                    200
                } else {
                    400
                },
            ));
        }
        let mut invalid = contract();
        invalid["result"]["default"] = 1.into();
        cases.push((
            "POST",
            format!("{BASE}/validate"),
            Some(invalid.clone()),
            200,
        ));
        cases.push(("PUT", BASE.into(), Some(invalid), 422));
        let mut mismatch = contract();
        mismatch["name"] = "other".into();
        cases.push(("PUT", BASE.into(), Some(mismatch), 409));
        let mut authority = contract();
        authority["authority"]["tenant"] = "other".into();
        cases.push(("PUT", BASE.into(), Some(authority), 409));
        cases.push((
            "POST",
            format!("{path}/candidates"),
            Some(submission(
                &version["contractDigest"],
                "bad-expression",
                "attributes.unknown",
                300,
            )),
            422,
        ));
        cases.push((
            "POST",
            format!("{BASE}/versions/{missing}/candidates"),
            Some(submission(&json!(missing), "missing", "true", 300)),
            404,
        ));
        for bad in [" ".into(), "\u{1f600}".repeat(129)] {
            let mut candidate = submission(
                &version["contractDigest"],
                "invalid-provenance",
                "true",
                300,
            );
            candidate["provenance"]["cycleId"] = bad.into();
            cases.push(("POST", format!("{path}/candidates"), Some(candidate), 400));
        }
        for body in [
            json!({"rules": [], "provenance": null}),
            json!({"rules": null, "provenance": {}}),
        ] {
            cases.push(("POST", format!("{path}/candidates"), Some(body), 400));
        }
        let active = fixture
            .executables
            .get_active(version["contractDigest"].as_str().unwrap(), None)
            .await
            .unwrap()
            .unwrap();
        let command = json!({"expectedActiveExecutableDigest": active.executable_digest,
            "expectedActiveStateVersion": active.state_version, "expectedCandidateStateVersion": 0});
        cases.push((
            "POST",
            format!("{path}/executables/{missing}/activate"),
            Some(command.clone()),
            404,
        ));
        cases.push((
            "POST",
            format!("{path}/executables/{}/activate", active.executable_digest),
            Some(command.clone()),
            409,
        ));
        let mut negative = command;
        negative["expectedCandidateStateVersion"] = (-1).into();
        cases.push((
            "POST",
            format!("{path}/executables/{missing}/activate"),
            Some(negative),
            400,
        ));
        let mut comparisons = cases.len();
        for (method, path, body, expected) in cases {
            let mut replies = Vec::new();
            for server in [&reference, &replacement] {
                let mut request = client
                    .request(method.parse().unwrap(), format!("{}{path}", server.base))
                    .header("x-flaggo-correlation-id", "management-parity");
                if let Some(body) = &body {
                    request = request.json(body);
                }
                let response = request.send().await.unwrap();
                assert_eq!(
                    response.status().as_u16(),
                    expected,
                    "{producer} {method} {path}: {:?}",
                    response.text().await
                );
                assert_eq!(
                    response.headers()["x-flaggo-correlation-id"],
                    "management-parity"
                );
                let etag = response.headers().get("etag").cloned();
                let location = response.headers().get("location").cloned();
                let mut body: Value = response.json().await.unwrap();
                normalize_numeric_spelling(&mut body);
                normalize_native_diagnostic(&mut body);
                replies.push((etag, location, body));
            }
            assert_eq!(replies[0], replies[1], "{producer} {method} {path}");
        }
        let producer_server = if producer == "dotnet" {
            &reference
        } else {
            &replacement
        };
        let response = client
            .post(format!("{}{path}/candidates", producer_server.base))
            .json(&submission(
                &version["contractDigest"],
                "cross-producer",
                "attributes.board_pressure >= 0.5",
                300,
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 201);
        let admitted: Value = response.json().await.unwrap();
        let digest = admitted["executableDigest"].as_str().unwrap();
        let before: Vec<u8> = sqlx::query_scalar(
            "SELECT checked_executable_json FROM decision_executables WHERE executable_digest = ?",
        )
        .bind(digest)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        if producer == "dotnet" {
            let stored = fixture
                .executables
                .get(digest, None)
                .await
                .unwrap()
                .unwrap();
            let accepted = fixture
                .contracts
                .get(
                    &resource(NAME),
                    version["contractDigest"].as_str().unwrap(),
                    None,
                )
                .await
                .unwrap()
                .unwrap();
            let rust = flaggo_expression::ExecutableCompiler::default()
                .compile(&accepted.contract, &stored.executable)
                .unwrap();
            assert_ne!(
                serde_json::to_value(&stored.checked_executable).unwrap(),
                serde_json::to_value(&rust.checked_executable).unwrap(),
                "This gate must exercise different valid compiler artifacts, not just replay identical Rust bytes"
            );
        }
        let mut replays = Vec::new();
        for server in [&reference, &replacement] {
            let response = client
                .post(format!("{}{path}/candidates", server.base))
                .json(&submission(
                    &version["contractDigest"],
                    "cross-producer",
                    "attributes.board_pressure >= 0.5",
                    300,
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let replay: Value = response.json().await.unwrap();
            assert_eq!(replay["created"], false);
            assert_eq!(replay["createdAt"], admitted["createdAt"]);
            assert_eq!(replay["executableDigest"], admitted["executableDigest"]);
            replays.push(replay);
        }
        assert_eq!(replays[0], replays[1]);
        comparisons += 1;
        for suffix in ["executables", "executables/history"] {
            let mut replies = Vec::new();
            for server in [&reference, &replacement] {
                let response = client
                    .get(format!("{}{path}/{suffix}?limit=1", server.base))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), 200);
                let mut body: Value = response.json().await.unwrap();
                normalize_numeric_spelling(&mut body);
                replies.push(body);
            }
            assert_eq!(replies[0], replies[1]);
            comparisons += 1;
        }
        drop(reference);
        drop(replacement);
        let activated = Server::rust(
            &database,
            &fixture.directory.path().join("activation.log"),
            None,
            "300000",
        )
        .await;
        wait_active(&client, &activated, &admitted["executableDigest"]).await;
        let after: Vec<u8> = sqlx::query_scalar(
            "SELECT checked_executable_json FROM decision_executables WHERE executable_digest = ?",
        )
        .bind(digest)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert_eq!(after, before, "Worker must not rewrite producer artifact");
        let decision = Server::dotnet(
            "decision",
            &database,
            &fixture.directory.path().join("decision.log"),
        )
        .await;
        let response = client.post(format!("{}{path}/decisions", decision.base))
            .json(&json!({"attributes": {"board_pressure": 0.7, "current_level": 1, "recent_placement_time_ms": 10,
                "recovery_failures": 0, "session_id": "test", "_random": 0.5}})).send().await.unwrap();
        assert_eq!(response.status(), 200);
        let result: Value = response.json().await.unwrap();
        assert_eq!(result["executableDigest"], admitted["executableDigest"]);
        assert_eq!(result["result"], 300);
        let input = flaggo_contract::strict_json::deserialize(
            &serde_json::to_vec(&json!({"attributes": {
                "board_pressure": 0.7, "current_level": 1, "recent_placement_time_ms": 10,
                "recovery_failures": 0, "session_id": "test", "_random": 0.5
            }}))
            .unwrap(),
        )
        .unwrap();
        let runtime = flaggo_decision::DecisionRuntime::new(
            fixture.contracts.clone(),
            fixture.executables.clone(),
        );
        let rust_result = runtime
            .decide(
                &resource(NAME),
                version["contractDigest"].as_str().unwrap(),
                &input,
                None,
            )
            .await
            .unwrap();
        assert_eq!(serde_json::to_value(&rust_result).unwrap(), result);
        sqlx::query(
            "UPDATE decision_contract_versions SET accepted_at = ? WHERE contract_digest = ?",
        )
        .bind("invalid-timestamp")
        .bind(version["contractDigest"].as_str().unwrap())
        .execute(&fixture.pool)
        .await
        .unwrap();
        let timestamp_reference = Server::dotnet(
            "contract",
            &database,
            &fixture.directory.path().join("timestamp-reference.log"),
        )
        .await;
        let mut timestamp_replies = Vec::new();
        for server in [&timestamp_reference, &activated] {
            let response = client
                .get(format!("{}{BASE}", server.base))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 400);
            timestamp_replies.push(response.json::<Value>().await.unwrap());
        }
        assert_eq!(timestamp_replies[0], timestamp_replies[1]);
        comparisons += 1;
        drop(timestamp_reference);
        drop(decision);
        drop(activated);
        fixture.close().await;
        println!(
            "Verified {producer} producer: {comparisons} management comparisons, different compiler artifacts, unchanged persistence, Rust activation and both runtimes"
        );
        println!(
            "FLAGGO_HTTP_PARITY {}",
            json!({"format": "flaggo.http-parity/v1", "service": "contract",
                "producer": producer, "comparisons": comparisons})
        );
    }
}

fn normalize_numeric_spelling(value: &mut Value) {
    match value {
        Value::Array(values) => values.iter_mut().for_each(normalize_numeric_spelling),
        Value::Object(object) => object.values_mut().for_each(normalize_numeric_spelling),
        Value::Number(number) => {
            if number.as_i64().is_none()
                && let Some(number) = number.as_f64()
                && number.fract() == 0.0
                && number.abs() <= 9_007_199_254_740_991.0
            {
                *value = Value::from(number as i64);
            }
        }
        _ => {}
    }
}

fn normalize_native_diagnostic(body: &mut Value) {
    if body["type"] == "https://flaggo.dev/problems/invalid-request"
        && body["detail"]
            .as_str()
            .is_some_and(|detail| detail.starts_with("Request body is invalid: "))
    {
        body["detail"] = "Request body is invalid: <native diagnostic>".into();
    }
}
