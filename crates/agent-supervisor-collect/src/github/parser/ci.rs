use super::{
    EntityFailure, GRAPHQL_PARTIAL_CODE, RawCheckContext, RawCommitNode, RawCommitsConnection,
    unwrap_connection,
};
use agent_supervisor_domain::{
    CiConclusion, CiRun, CiStatus, CommitSha, ExternalId, NonEmptyText, Timestamp,
};

pub(super) fn parse_ci_runs(
    commits: Option<RawCommitsConnection>,
    expected_head_sha: &CommitSha,
) -> Result<Vec<CiRun>, EntityFailure> {
    let commits = commits.ok_or_else(|| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: "missing `commits` on pull request".to_owned(),
    })?;
    let commit_nodes = commits.nodes.ok_or_else(|| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: "missing `commits.nodes` on pull request".to_owned(),
    })?;

    let Some(first_node_val) = commit_nodes.into_iter().next() else {
        return Ok(Vec::new());
    };
    if first_node_val.is_null() {
        return Err(EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: "null commit node on pull request".to_owned(),
        });
    }
    let commit_node: RawCommitNode =
        serde_json::from_value(first_node_val).map_err(|err| EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: format!("malformed commit node: {err}"),
        })?;
    let commit = commit_node.commit.ok_or_else(|| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: "missing `commit` inside `commits.nodes[0]`".to_owned(),
    })?;
    if commit.oid != expected_head_sha.as_str() {
        return Err(EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: format!(
                "latest commit oid `{}` does not match headRefOid `{expected_head_sha}`",
                commit.oid
            ),
        });
    }

    let Some(rollup) = commit.status_check_rollup else {
        return Ok(Vec::new());
    };
    let contexts = rollup.contexts.ok_or_else(|| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: "missing `statusCheckRollup.contexts`".to_owned(),
    })?;
    let context_nodes = unwrap_connection(contexts, "statusCheckRollup.contexts")?;

    let mut runs = Vec::with_capacity(context_nodes.len());
    for node_val in context_nodes {
        if node_val.is_null() {
            return Err(EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: "null check context node in `statusCheckRollup.contexts`".to_owned(),
            });
        }
        let ctx: RawCheckContext =
            serde_json::from_value(node_val).map_err(|err| EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: format!("malformed check context node: {err}"),
            })?;
        runs.push(map_check_context(ctx)?);
    }
    Ok(runs)
}

fn map_check_context(ctx: RawCheckContext) -> Result<CiRun, EntityFailure> {
    match ctx {
        RawCheckContext::CheckRun {
            id,
            database_id,
            name,
            status,
            conclusion,
            completed_at,
            started_at,
            check_suite,
        } => {
            let run_id_raw = database_id.map_or(id, |db_id| db_id.to_string());
            let run_id = ExternalId::parse(run_id_raw).map_err(|err| EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: format!("invalid CheckRun id: {err}"),
            })?;
            let run_name = NonEmptyText::parse(name).map_err(|err| EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: format!("invalid CheckRun name: {err}"),
            })?;
            let attempt = check_suite
                .and_then(|suite| suite.workflow_run)
                .map_or(1, |workflow_run| workflow_run.run_attempt);
            let mapped_status = parse_check_status(&status)?;
            let mapped_conclusion = conclusion
                .as_deref()
                .map(parse_check_conclusion)
                .transpose()?;
            let updated_at = completed_at
                .or(started_at)
                .map(Timestamp::parse)
                .transpose()
                .map_err(|err| EntityFailure {
                    code: GRAPHQL_PARTIAL_CODE,
                    message: format!("invalid CheckRun timestamp: {err}"),
                })?;

            CiRun::new(
                run_id,
                run_name,
                attempt,
                mapped_status,
                mapped_conclusion,
                updated_at,
            )
            .map_err(|err| EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: format!("inconsistent CheckRun state: {err}"),
            })
        }
        RawCheckContext::StatusContext {
            id,
            context,
            state,
            created_at,
            updated_at,
        } => {
            let run_id = ExternalId::parse(id).map_err(|err| EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: format!("invalid StatusContext id: {err}"),
            })?;
            let run_name = NonEmptyText::parse(context).map_err(|err| EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: format!("invalid StatusContext name: {err}"),
            })?;
            let (mapped_status, mapped_conclusion) = parse_status_context_state(&state)?;
            let ts = updated_at
                .or(created_at)
                .map(Timestamp::parse)
                .transpose()
                .map_err(|err| EntityFailure {
                    code: GRAPHQL_PARTIAL_CODE,
                    message: format!("invalid StatusContext timestamp: {err}"),
                })?;

            CiRun::new(run_id, run_name, 1, mapped_status, mapped_conclusion, ts).map_err(|err| {
                EntityFailure {
                    code: GRAPHQL_PARTIAL_CODE,
                    message: format!("inconsistent StatusContext state: {err}"),
                }
            })
        }
    }
}

fn parse_check_status(raw: &str) -> Result<CiStatus, EntityFailure> {
    match raw {
        "QUEUED" | "REQUESTED" | "WAITING" | "PENDING" => Ok(CiStatus::Queued),
        "IN_PROGRESS" => Ok(CiStatus::InProgress),
        "COMPLETED" => Ok(CiStatus::Completed),
        other => Err(EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: format!("unknown GitHub CheckStatusState `{other}`"),
        }),
    }
}

fn parse_check_conclusion(raw: &str) -> Result<CiConclusion, EntityFailure> {
    match raw {
        "SUCCESS" => Ok(CiConclusion::Success),
        "FAILURE" | "STARTUP_FAILURE" => Ok(CiConclusion::Failure),
        "CANCELLED" => Ok(CiConclusion::Cancelled),
        "TIMED_OUT" => Ok(CiConclusion::TimedOut),
        "NEUTRAL" => Ok(CiConclusion::Neutral),
        "SKIPPED" => Ok(CiConclusion::Skipped),
        "ACTION_REQUIRED" => Ok(CiConclusion::ActionRequired),
        "STALE" => Ok(CiConclusion::Stale),
        other => Err(EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: format!("unknown GitHub CheckConclusionState `{other}`"),
        }),
    }
}

fn parse_status_context_state(
    raw: &str,
) -> Result<(CiStatus, Option<CiConclusion>), EntityFailure> {
    match raw {
        "EXPECTED" => Ok((CiStatus::Queued, None)),
        "PENDING" => Ok((CiStatus::InProgress, None)),
        "SUCCESS" => Ok((CiStatus::Completed, Some(CiConclusion::Success))),
        "FAILURE" | "ERROR" => Ok((CiStatus::Completed, Some(CiConclusion::Failure))),
        other => Err(EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: format!("unknown GitHub StatusState `{other}`"),
        }),
    }
}
