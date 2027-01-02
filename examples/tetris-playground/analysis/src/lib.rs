mod evidence;
use std::sync::Arc;

use async_trait::async_trait;
use flaggo_analysis_agent::adaptive::{Analyst, AnalystSession, AnalystTools, Turn};
use flaggo_analysis_domain::{
    AnalysisError,
    runs::{
        Assessment, Interpretation, Judgment, Measure, NextStep, RoundReport, RunId,
        TargetedProposal,
    },
};
use flaggo_analysis_workspace::WorkspaceFileSystem;
use serde_json::{Value, json};

use evidence::analyze_evidence;

const CONTRACT_NAME: &str = "tetris.dropInterval";
const EVIDENCE_PAGE_SIZE: u32 = 100;
const EVIDENCE_QUERY: &str = "\
SELECT observation_sequence, signal_name, payload_json \
FROM observations \
WHERE ((protocol_kind = 'decision.received' AND contract_name = 'tetris.dropInterval') \
OR signal_name IN (\
    'tetris.experience.challenge_balance', \
    'tetris.experience.lines_cleared', \
    'tetris.experience.game_over_count', \
    'tetris.experience.active_play_ms'\
))";

#[derive(Default)]
pub struct TetrisPlaygroundAgentProvider {
    pub exit_scenario: bool,
}

#[async_trait]
impl Analyst for TetrisPlaygroundAgentProvider {
    async fn start_session(&self, _: &RunId) -> Result<Box<dyn AnalystSession>, AnalysisError> {
        Ok(Box::new(Self {
            exit_scenario: self.exit_scenario,
        }))
    }
}

async fn read_evidence(
    tools: &dyn flaggo_analysis_agent::adaptive::ScopedSql,
    page_size: u32,
) -> Result<(evidence::EvidenceAnalysis, Vec<String>), AnalysisError> {
    let mut rows = Vec::new();
    let mut observation_refs = Vec::new();
    let mut cursor = 0;
    loop {
        let page = tools.query(&format!(
                "{EVIDENCE_QUERY} AND observation_sequence > {cursor} ORDER BY observation_sequence LIMIT {page_size}"
            )).await?;
        if page["truncated"] == true {
            return Err(AnalysisError::Evidence(
                "truncated demo evidence page".into(),
            ));
        }
        observation_refs.push(
            page["queryId"]
                .as_str()
                .ok_or_else(|| AnalysisError::Evidence("missing query ID".into()))?
                .to_owned(),
        );
        let page = decode_query_page(page)?;
        match append_evidence_page(&mut rows, &page, cursor, page_size)? {
            Some(next) => cursor = next,
            None => break,
        }
    }
    let analysis = analyze_evidence(&json!({"rows": rows}))?;
    Ok((analysis, observation_refs))
}

#[async_trait]
impl AnalystSession for TetrisPlaygroundAgentProvider {
    async fn analyze(
        &mut self,
        turn: Turn,
        files: Arc<dyn WorkspaceFileSystem>,
        tools: Arc<dyn AnalystTools>,
    ) -> Result<RoundReport, AnalysisError> {
        let page_size = evidence_page_size(&tools.describe().await?)?;
        let (analysis, observation_refs) = read_evidence(tools.as_ref(), page_size).await?;
        files
            .write_text("/workspace/analysis/findings.md", &analysis.findings)
            .await?;
        let targets: Vec<_> = turn
            .versions
            .iter()
            .filter(|v| v.serving.target.name == CONTRACT_NAME)
            .collect();
        // The demo estimator pools a single definition. Never redirect mixed-version evidence.
        let eligible = match (targets.as_slice(), analysis.proposal) {
            ([version], Ok(rules)) if version.active_at(turn.now) => Some((version, rules)),
            _ => None,
        };
        if (turn.declaration.is_some() || eligible.is_some()) && tools.objective().await?.is_none()
        {
            tools
                .revise_objective(Interpretation {
                    beneficiary: "players".into(),
                    desired_outcome: "balanced challenge".into(),
                    direction: "increase".into(),
                    horizon: "play session".into(),
                    measures: vec![Measure {
                        population: "complete episodes".into(),
                        quantity: "balanced play time".into(),
                        unit: "fraction".into(),
                        denominator: Some("active play time".into()),
                        window: "episode".into(),
                    }],
                    guardrails: vec![],
                    assumptions: vec!["single demo binding".into()],
                    unknowns: vec![],
                    observation_refs: observation_refs.clone(),
                    rationale: analysis.findings.clone(),
                })
                .await?;
        }
        let mut judgment = Judgment::InsufficientEvidence;
        if let Some((version, rules)) = eligible {
            let target = &version.serving.target;
            let policy = tools.get_policy(target).await?;
            let proposal = TargetedProposal {
                target: target.clone(),
                rules: serde_json::from_value(rules)
                    .map_err(|e| AnalysisError::Agent(e.to_string()))?,
            };
            judgment = Judgment::Retain;
            if policy.rules != proposal.rules {
                if self.exit_scenario {
                    let result = tools.run_python(&format!("coverage-{}", turn.attempt.attempt_id),
                        "print(sql(\"SELECT COUNT(*) AS n FROM observations WHERE protocol_kind = 'decision.received'\")['rows'][0]['n'])").await?;
                    if result["status"] != "succeeded"
                        || !result["output"]
                            .as_str()
                            .and_then(|s| s.trim().parse::<u64>().ok())
                            .is_some_and(|n| n > 0)
                    {
                        return Err(AnalysisError::Evidence(
                            "missing demo decision receipts".into(),
                        ));
                    }
                }
                tools.propose_executable(proposal).await?;
                judgment = Judgment::ChangeWarranted;
            }
        }
        Ok(RoundReport {
            assessment: Assessment {
                judgment,
                versions: turn.versions,
                observation_refs,
                measurements: vec![],
                rationale: analysis.findings,
                uncertainty: "Demo episodes only".into(),
                expected_effect: "More balanced play time".into(),
            },
            next: NextStep::Conclude,
        })
    }
}

fn evidence_page_size(description: &Value) -> Result<u32, AnalysisError> {
    let capabilities = &description["queryCapabilities"];
    if capabilities["dialect"].as_str() != Some("sqlite")
        || !capabilities["relations"]
            .as_array()
            .is_some_and(|relations| {
                relations
                    .iter()
                    .any(|relation| relation["name"].as_str() == Some("observations"))
            })
    {
        return Err(AnalysisError::Evidence(
            "Tetris playground analysis requires the observations relation and sqlite dialect"
                .to_owned(),
        ));
    }
    let max_rows = description["rules"]["resultRowsLimited"]
        .as_u64()
        .and_then(|limit| u32::try_from(limit).ok())
        .filter(|limit| *limit > 0)
        .ok_or_else(|| {
            AnalysisError::Evidence(
                "Tetris playground analysis requires a positive u32 resultRowsLimited ceiling"
                    .to_owned(),
            )
        })?;
    Ok(EVIDENCE_PAGE_SIZE.min(max_rows))
}

fn decode_query_page(mut result: Value) -> Result<Value, AnalysisError> {
    use flaggo_evidence_store::{EVIDENCE_VALUE_FORMAT, EvidenceValue, telemetry::RESULT_FORMAT};
    if !matches!(result["resultFormat"].as_str(), Some(RESULT_FORMAT))
        || result["valueFormat"] != EVIDENCE_VALUE_FORMAT
    {
        return Err(AnalysisError::Evidence(
            "unsupported saved evidence result/value format".to_owned(),
        ));
    }
    let rows = result["rows"]
        .as_array_mut()
        .ok_or_else(|| AnalysisError::Evidence("query result has no rows".to_owned()))?;
    for row in rows {
        let fields = row
            .as_object_mut()
            .ok_or_else(|| AnalysisError::Evidence("query row is not an object".to_owned()))?;
        for cell in fields.values_mut() {
            let value: EvidenceValue = serde_json::from_value(cell.take()).map_err(|error| {
                AnalysisError::Evidence(format!("invalid evidence cell: {error}"))
            })?;
            *cell = match value {
                EvidenceValue::Int64 { value } => Value::from(value),
                EvidenceValue::Text { value } => Value::from(value),
                _ => {
                    return Err(AnalysisError::Evidence(
                        "Tetris projection requires int64/text cells".to_owned(),
                    ));
                }
            };
        }
    }
    Ok(result)
}

fn append_evidence_page(
    rows: &mut Vec<Value>,
    result: &Value,
    mut cursor: u64,
    page_size: u32,
) -> Result<Option<u64>, AnalysisError> {
    let page = result
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| AnalysisError::Evidence("query page has no rows".to_owned()))?;
    if page.len() > page_size as usize {
        return Err(AnalysisError::Evidence(
            "query page exceeds the requested row bound".to_owned(),
        ));
    }
    for row in page {
        let next = row
            .get("observation_sequence")
            .and_then(Value::as_u64)
            .filter(|sequence| *sequence > cursor)
            .ok_or_else(|| {
                AnalysisError::Evidence(
                    "query page has no strictly increasing observation sequence".to_owned(),
                )
            })?;
        cursor = next;
    }
    rows.extend(page.iter().cloned());
    Ok((page.len() == page_size as usize).then_some(cursor))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{EVIDENCE_PAGE_SIZE, append_evidence_page, evidence_page_size};

    #[test]
    fn discovers_observations_from_store_owned_sql_capabilities() {
        assert!(
            evidence_page_size(&json!({
                "queryCapabilities": {
                    "dialect": "sqlite",
                    "relations": [
                        {"name": "another_relation", "columns": []},
                        {"name": "observations", "columns": []}
                    ]
                },
                "rules": {"resultRowsLimited": 100}
            }))
            .is_ok()
        );
    }

    #[test]
    fn rejects_incompatible_or_missing_evidence_capabilities_with_a_bounded_error() {
        for description in [
            json!({}),
            json!({"relation": "observations"}),
            json!({"relation": "observations", "queryCapabilities": {"dialect": "postgres"}}),
            json!({"relation": "private_relation", "queryCapabilities": {"dialect": "sqlite"}}),
            json!({"relation": "observations", "queryCapabilities": {"dialect": true}}),
            json!({"queryCapabilities": {"dialect": "sqlite", "relations": []}}),
            json!({"queryCapabilities": {"dialect": "sqlite", "relations": [{"name": "private_relation"}]}}),
            json!({"queryCapabilities": {"dialect": "postgres", "relations": [{"name": "observations"}]}}),
        ] {
            match evidence_page_size(&description) {
                Err(flaggo_analysis_domain::AnalysisError::Evidence(message)) => assert_eq!(
                    message,
                    "Tetris playground analysis requires the observations relation and sqlite dialect"
                ),
                result => panic!("expected a bounded evidence error, got {result:?}"),
            }
        }
    }

    #[test]
    fn chooses_page_size_within_the_advertised_ceiling() {
        for (ceiling, expected) in [(1, 1), (37, 37), (100, 100), (500, 100)] {
            let description = json!({
                "queryCapabilities": {
                    "dialect": "sqlite",
                    "relations": [{"name": "observations"}]
                },
                "rules": {"resultRowsLimited": ceiling}
            });
            assert_eq!(evidence_page_size(&description).unwrap(), expected);
        }
    }

    #[test]
    fn rejects_missing_or_invalid_row_ceilings() {
        for ceiling in [
            json!(null),
            json!(0),
            json!(-1),
            json!("37"),
            json!(1.5),
            json!(u64::from(u32::MAX) + 1),
        ] {
            let description = json!({
                "queryCapabilities": {
                    "dialect": "sqlite",
                    "relations": [{"name": "observations"}]
                },
                "rules": {"resultRowsLimited": ceiling}
            });
            assert!(matches!(
                evidence_page_size(&description),
                Err(flaggo_analysis_domain::AnalysisError::Evidence(_))
            ));
        }
    }

    #[test]
    fn small_pages_continue_until_all_rows_are_read() {
        for page_size in [1, 2, 37] {
            let expected: Vec<_> = (1..=page_size * 2 + 1)
                .map(|sequence| json!({"observation_sequence": sequence * 3}))
                .collect();
            let mut rows = Vec::new();
            let mut cursor = 0;
            for chunk in expected.chunks(page_size as usize) {
                let next =
                    append_evidence_page(&mut rows, &json!({"rows": chunk}), cursor, page_size)
                        .unwrap();
                if chunk.len() == page_size as usize {
                    cursor = next.expect("a full page must continue");
                } else {
                    assert_eq!(next, None);
                }
            }
            assert_eq!(rows, expected);
            assert_eq!(
                append_evidence_page(&mut rows, &json!({"rows": []}), cursor, page_size).unwrap(),
                None
            );
            let mut rejected_rows = Vec::new();
            assert!(
                append_evidence_page(
                    &mut rejected_rows,
                    &json!({"rows": &expected[..page_size as usize + 1]}),
                    0,
                    page_size,
                )
                .is_err()
            );
            assert!(rejected_rows.is_empty());
        }
    }

    #[test]
    fn reads_complete_bounded_pages_with_sequence_gaps() {
        let mut rows = Vec::new();
        let full = json!({
            "rows": (1..=EVIDENCE_PAGE_SIZE).map(|sequence| {
                json!({"observation_sequence": sequence})
            }).collect::<Vec<_>>()
        });
        let next = append_evidence_page(&mut rows, &full, 0, EVIDENCE_PAGE_SIZE)
            .expect("page")
            .expect("more rows");
        let last = json!({"rows": [
            {"observation_sequence": next + 2},
            {"observation_sequence": next + 7}
        ]});
        assert_eq!(
            append_evidence_page(&mut rows, &last, next, EVIDENCE_PAGE_SIZE).expect("last page"),
            None
        );
        assert_eq!(rows.len(), EVIDENCE_PAGE_SIZE as usize + 2);
        assert_eq!(
            append_evidence_page(
                &mut rows,
                &json!({"rows": []}),
                next + 7,
                EVIDENCE_PAGE_SIZE
            )
            .expect("empty page"),
            None
        );
    }

    #[test]
    fn invalid_query_pages_fail_without_appending_partial_data() {
        for result in [
            json!({}),
            json!({"rows": [{"observation_sequence": "1"}]}),
            json!({"rows": [{"observation_sequence": 1}, {"observation_sequence": 1}]}),
            json!({"rows": vec![json!({"observation_sequence": 1}); EVIDENCE_PAGE_SIZE as usize + 1]}),
        ] {
            let mut rows = Vec::new();
            assert!(append_evidence_page(&mut rows, &result, 0, EVIDENCE_PAGE_SIZE).is_err());
            assert!(rows.is_empty());
        }
    }
}
