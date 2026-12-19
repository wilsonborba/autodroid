use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use petgraph::algo::dijkstra;
use petgraph::graph::{DiGraph, EdgeIndex, NodeIndex};
use petgraph::visit::EdgeRef;
use serde_json::json;
use thiserror::Error;

use crate::domain::models::{
    ActionObservation, ActionOutcomeKind, BenchmarkComparisonResult, BenchmarkPlannerMetrics,
    BenchmarkTaskSpec, PlannedStep, ProfileBenchmarkSummary, RecordedTransition, RouteAlternative,
    RoutePlanRequest, RoutePlanResult,
};

pub const WEIGHTED_PLANNER_VERSION: &str = "weighted-dijkstra-v1";
pub const EXPECTED_RETRY_SCORER_VERSION: &str = "expected-retry-v1";
pub const FEWEST_STEPS_PLANNER_VERSION: &str = "fewest-steps-v1";
pub const UNIT_HOP_SCORER_VERSION: &str = "unit-hop-v1";
pub const PYTHON_V1_PLANNER_VERSION: &str = "python-v1-duration-top3";
pub const PYTHON_V1_SCORER_VERSION: &str = "duration-before-history-v1";

const PRIOR_SUCCESS: f64 = 1.0;
const PRIOR_FAILURE: f64 = 1.0;
const RECENCY_HALF_LIFE_DAYS: f64 = 14.0;
const MIN_RECENCY_WEIGHT: f64 = 0.10;
const VERSION_MISMATCH_WEIGHT: f64 = 0.15;
const VERSION_UNKNOWN_WEIGHT: f64 = 0.75;
const DEVICE_MISMATCH_WEIGHT: f64 = 0.40;
const DEVICE_UNKNOWN_WEIGHT: f64 = 0.85;
const ANDROID_MISMATCH_WEIGHT: f64 = 0.65;
const ANDROID_UNKNOWN_WEIGHT: f64 = 0.85;
const MAX_UNCONFIRMED_MISMATCH_SUCCESS: f64 = 2.0;
const DEFAULT_ATTEMPT_MS: f64 = 600.0;
const DEFAULT_RECOVERY_MS: f64 = 1000.0;
const DEFAULT_RELAUNCH_STARTUP_MS: f64 = 1800.0;
const NON_REPEATABLE_MIN_CONFIDENCE: f64 = 0.60;

#[derive(Debug, Error)]
pub enum PlannerError {
    #[error("invalid route plan request: {0}")]
    Validation(String),

    #[error("no route found from '{from}' to '{to}' in package '{package_name}'")]
    NoRouteFound {
        package_name: String,
        from: String,
        to: String,
    },
}

pub trait RoutePlanner: Send + Sync {
    fn planner_version(&self) -> &'static str;
    fn scorer_version(&self) -> &'static str;
    fn plan(
        &self,
        request: &RoutePlanRequest,
        eligible_transitions: &[RecordedTransition],
        observations: &[ActionObservation],
    ) -> Result<RoutePlanResult, PlannerError>;
}

#[derive(Debug, Clone)]
struct ScoredEdge {
    step: PlannedStep,
}

#[derive(Debug, Clone, Default)]
pub struct WeightedDijkstraPlanner;

impl WeightedDijkstraPlanner {
    pub fn new() -> Self {
        Self
    }
}

#[derive(Debug, Clone, Default)]
pub struct FewestStepsPlanner;

impl FewestStepsPlanner {
    pub fn new() -> Self {
        Self
    }
}

#[derive(Debug, Clone, Default)]
pub struct PythonV1DurationTruncatePlanner;

impl PythonV1DurationTruncatePlanner {
    pub fn new() -> Self {
        Self
    }
}

fn recency_weight(now: DateTime<Utc>, observed_at: DateTime<Utc>) -> f64 {
    let age_secs = (now - observed_at).num_seconds().max(0) as f64;
    let age_days = age_secs / 86_400.0;
    0.5_f64
        .powf(age_days / RECENCY_HALF_LIFE_DAYS)
        .max(MIN_RECENCY_WEIGHT)
}

fn version_weight(req_ver: Option<&str>, obs_ver: Option<&str>) -> (f64, bool) {
    match (req_ver, obs_ver) {
        (Some(r), Some(o)) if r == o => (1.0, true),
        (Some(_), Some(_)) => (VERSION_MISMATCH_WEIGHT, false),
        (None, _) => (1.0, true),
        (Some(_), None) => (VERSION_UNKNOWN_WEIGHT, false),
    }
}

fn device_weight(req_dev: Option<&str>, obs_dev: Option<&str>) -> f64 {
    match (req_dev, obs_dev) {
        (Some(r), Some(o)) if r == o => 1.0,
        (Some(_), Some(_)) => DEVICE_MISMATCH_WEIGHT,
        (None, _) => 1.0,
        (Some(_), None) => DEVICE_UNKNOWN_WEIGHT,
    }
}

fn android_version_weight(req_and: Option<&str>, obs_and: Option<&str>) -> f64 {
    match (req_and, obs_and) {
        (Some(r), Some(o)) if r == o => 1.0,
        (Some(_), Some(_)) => ANDROID_MISMATCH_WEIGHT,
        (None, _) => 1.0,
        (Some(_), None) => ANDROID_UNKNOWN_WEIGHT,
    }
}

fn score_transition(
    request: &RoutePlanRequest,
    edge: &RecordedTransition,
    matching_obs: &[&ActionObservation],
    now: DateTime<Utc>,
) -> Option<ScoredEdge> {
    if edge.is_dangerous && !request.allow_dangerous_actions {
        return None;
    }
    if edge.is_relaunch && !request.allow_relaunch {
        return None;
    }

    let mut eff_success = 0.0_f64;
    let mut eff_failure = 0.0_f64;
    let mut weighted_duration_sum = 0.0_f64;
    let mut weighted_duration_w = 0.0_f64;
    let mut weighted_recovery_sum = 0.0_f64;
    let mut weighted_recovery_w = 0.0_f64;
    let version_matched;

    if !matching_obs.is_empty() {
        let mut any_matched_ver = false;
        for obs in matching_obs {
            let rw = recency_weight(now, obs.observed_at);
            let (vw, v_ok) =
                version_weight(request.app_version.as_deref(), obs.app_version.as_deref());
            let dw = device_weight(request.device_id.as_deref(), obs.device_id.as_deref());
            let aw = android_version_weight(
                request.android_version.as_deref(),
                obs.android_version.as_deref(),
            );
            if v_ok {
                any_matched_ver = true;
            }
            let w = rw * vw * dw * aw;
            let dur = obs.duration_ms.max(1) as f64;
            weighted_duration_sum += w * dur;
            weighted_duration_w += w;

            match obs.outcome_kind {
                ActionOutcomeKind::ConfirmedArrival => {
                    eff_success += w;
                }
                ActionOutcomeKind::WrongScreen | ActionOutcomeKind::Unknown => {
                    eff_failure += w;
                    let rec = if obs.recovery_ms > 0 {
                        obs.recovery_ms as f64
                    } else {
                        edge.recovery_ms_avg.max(DEFAULT_RECOVERY_MS)
                    };
                    weighted_recovery_sum += w * rec;
                    weighted_recovery_w += w;
                }
                ActionOutcomeKind::CommandSent => {
                    eff_failure += 0.5 * w;
                }
            }
        }
        version_matched = any_matched_ver || request.app_version.is_none();
    } else {
        let rw = edge
            .last_used_at
            .map(|ts| recency_weight(now, ts))
            .unwrap_or(1.0);
        let (vw, v_ok) = version_weight(
            request.app_version.as_deref(),
            edge.last_app_version.as_deref(),
        );
        let dw = device_weight(request.device_id.as_deref(), edge.last_device_id.as_deref());
        let aw = android_version_weight(
            request.android_version.as_deref(),
            edge.last_android_version.as_deref(),
        );
        version_matched = v_ok;
        let w = rw * vw * dw * aw;
        eff_success = (edge.success_count.max(0) as f64) * w;
        eff_failure = (edge.failure_count.max(0) as f64) * w;

        let base_dur = if edge.ewma_duration_ms > 0.0 {
            edge.ewma_duration_ms
        } else if edge.avg_duration_ms > 0 {
            edge.avg_duration_ms as f64
        } else {
            DEFAULT_ATTEMPT_MS
        };
        weighted_duration_sum = base_dur;
        weighted_duration_w = 1.0;

        let base_rec = if edge.recovery_ms_avg > 0.0 {
            edge.recovery_ms_avg
        } else {
            DEFAULT_RECOVERY_MS
        };
        weighted_recovery_sum = base_rec;
        weighted_recovery_w = 1.0;
    }

    let mut expected_attempt_ms = if weighted_duration_w > 0.0 {
        (weighted_duration_sum / weighted_duration_w).max(1.0)
    } else {
        DEFAULT_ATTEMPT_MS
    };

    if edge.is_relaunch {
        let startup = request
            .relaunch_startup_ms
            .unwrap_or(DEFAULT_RELAUNCH_STARTUP_MS);
        if expected_attempt_ms < startup {
            expected_attempt_ms = startup;
        }
    }

    let recovery_ms = if weighted_recovery_w > 0.0 {
        (weighted_recovery_sum / weighted_recovery_w).max(0.0)
    } else if edge.recovery_ms_avg > 0.0 {
        edge.recovery_ms_avg
    } else {
        DEFAULT_RECOVERY_MS
    };

    if !version_matched {
        eff_success = eff_success.min(MAX_UNCONFIRMED_MISMATCH_SUCCESS);
    }

    let effective_samples = eff_success + eff_failure;
    let success_probability = ((eff_success + PRIOR_SUCCESS)
        / (effective_samples + PRIOR_SUCCESS + PRIOR_FAILURE))
        .clamp(0.05, 0.999);
    let failure_probability = (1.0 - success_probability).clamp(0.0, 0.95);

    if !edge.repeatable && success_probability < NON_REPEATABLE_MIN_CONFIDENCE {
        return None;
    }

    let (estimated_cost_ms, auto_retry_allowed, reason) = if edge.repeatable {
        let cost = (expected_attempt_ms + failure_probability * recovery_ms) / success_probability;
        let kind = if edge.is_relaunch {
            "relaunch_expected_retry"
        } else if !version_matched {
            "expected_retry_version_decayed"
        } else {
            "expected_retry"
        };
        (
            cost,
            !edge.is_dangerous,
            format!(
                "{kind}(attempt={expected_attempt_ms:.1}ms, p_succ={success_probability:.3}, rec={recovery_ms:.1}ms)"
            ),
        )
    } else {
        let cost = expected_attempt_ms + failure_probability * recovery_ms;
        (
            cost,
            false,
            format!(
                "non_repeatable_no_auto_retry(attempt={expected_attempt_ms:.1}ms, p_succ={success_probability:.3}, rec={recovery_ms:.1}ms)"
            ),
        )
    };

    Some(ScoredEdge {
        step: PlannedStep {
            transition_id: edge.id.clone(),
            from_screen_id: edge.from_screen_id.clone(),
            to_screen_id: edge.to_screen_id.clone(),
            action_type: edge.action_type.clone(),
            selector: edge.selector.clone(),
            is_relaunch: edge.is_relaunch,
            repeatable: edge.repeatable,
            is_dangerous: edge.is_dangerous,
            auto_retry_allowed,
            estimated_cost_ms,
            expected_attempt_ms,
            recovery_ms,
            success_probability,
            failure_probability,
            effective_samples,
            version_matched,
            reason,
        },
    })
}

fn synthesize_relaunch_candidates(
    request: &RoutePlanRequest,
    existing_edges: &[RecordedTransition],
) -> Vec<RecordedTransition> {
    if !request.allow_relaunch {
        return Vec::new();
    }
    let Some(entry_id) = request.app_entry_screen_id.as_deref() else {
        return Vec::new();
    };
    if entry_id == request.current_screen_id {
        return Vec::new();
    }
    let already_exists = existing_edges.iter().any(|e| {
        e.is_relaunch && e.from_screen_id == request.current_screen_id && e.to_screen_id == entry_id
    });
    if already_exists {
        return Vec::new();
    }

    let startup = request
        .relaunch_startup_ms
        .unwrap_or(DEFAULT_RELAUNCH_STARTUP_MS)
        .round() as i64;
    let now = request.now.unwrap_or_else(Utc::now);

    vec![RecordedTransition {
        id: format!("relaunch:{}->{}", request.current_screen_id, entry_id),
        user_uuid_id: None,
        package_name: request.package_name.clone(),
        from_screen_id: request.current_screen_id.clone(),
        to_screen_id: entry_id.to_owned(),
        action_type: "launch_app".to_owned(),
        selector: json!({ "package_name": request.package_name }),
        is_dangerous: false,
        repeatable: true,
        is_relaunch: true,
        success_count: 9,
        failure_count: 1,
        unknown_count: 0,
        wrong_screen_count: 0,
        avg_duration_ms: startup,
        ewma_duration_ms: startup as f64,
        recovery_ms_avg: 500.0,
        last_app_version: request.app_version.clone(),
        last_android_version: request.android_version.clone(),
        last_device_id: request.device_id.clone(),
        last_outcome_kind: Some(ActionOutcomeKind::ConfirmedArrival),
        last_used_at: Some(now),
        created_at: now,
        updated_at: now,
    }]
}

fn get_or_insert_node(
    graph: &mut DiGraph<String, ScoredEdge>,
    node_map: &mut BTreeMap<String, NodeIndex>,
    id: &str,
) -> NodeIndex {
    if let Some(&idx) = node_map.get(id) {
        idx
    } else {
        let idx = graph.add_node(id.to_owned());
        node_map.insert(id.to_owned(), idx);
        idx
    }
}

fn find_shortest_path_petgraph(
    edges: &[ScoredEdge],
    start_screen: &str,
    goal_screen: &str,
    blocked_transition_ids: &BTreeSet<String>,
) -> Option<(Vec<PlannedStep>, f64)> {
    let mut graph: DiGraph<String, ScoredEdge> = DiGraph::new();
    let mut node_map: BTreeMap<String, NodeIndex> = BTreeMap::new();

    let start_idx = get_or_insert_node(&mut graph, &mut node_map, start_screen);
    let goal_idx = get_or_insert_node(&mut graph, &mut node_map, goal_screen);

    let mut ordered_edges: Vec<&ScoredEdge> = edges
        .iter()
        .filter(|e| !blocked_transition_ids.contains(&e.step.transition_id))
        .collect();
    ordered_edges.sort_by(|a, b| {
        a.step
            .from_screen_id
            .cmp(&b.step.from_screen_id)
            .then_with(|| a.step.to_screen_id.cmp(&b.step.to_screen_id))
            .then_with(|| {
                a.step
                    .estimated_cost_ms
                    .total_cmp(&b.step.estimated_cost_ms)
            })
            .then_with(|| a.step.transition_id.cmp(&b.step.transition_id))
    });

    for scored in ordered_edges {
        let u = get_or_insert_node(&mut graph, &mut node_map, &scored.step.from_screen_id);
        let v = get_or_insert_node(&mut graph, &mut node_map, &scored.step.to_screen_id);
        graph.add_edge(u, v, scored.clone());
    }

    let dists = dijkstra(&graph, start_idx, Some(goal_idx), |e| {
        e.weight().step.estimated_cost_ms
    });

    let total_cost = *dists.get(&goal_idx)?;
    if !total_cost.is_finite() {
        return None;
    }

    let mut rev_steps: Vec<PlannedStep> = Vec::new();
    let mut current = goal_idx;
    let mut visited_nodes = BTreeSet::new();
    visited_nodes.insert(current);

    while current != start_idx {
        let current_dist = *dists.get(&current)?;
        let mut best_prev: Option<(NodeIndex, EdgeIndex, f64, &str)> = None;

        for edge_ref in graph.edges_directed(current, petgraph::Direction::Incoming) {
            let u = edge_ref.source();
            if visited_nodes.contains(&u) {
                continue;
            }
            let Some(&u_dist) = dists.get(&u) else {
                continue;
            };
            let candidate_total = u_dist + edge_ref.weight().step.estimated_cost_ms;
            let diff = (candidate_total - current_dist).abs();
            let tid = edge_ref.weight().step.transition_id.as_str();
            if diff <= 1e-6 {
                let replace = match best_prev {
                    None => true,
                    Some((_, _, best_diff, best_tid)) => {
                        diff < best_diff - 1e-12
                            || ((diff - best_diff).abs() <= 1e-12 && tid < best_tid)
                    }
                };
                if replace {
                    best_prev = Some((u, edge_ref.id(), diff, tid));
                }
            }
        }

        let (prev_node, edge_idx, _, _) = best_prev?;
        let scored = graph.edge_weight(edge_idx)?;
        rev_steps.push(scored.step.clone());
        visited_nodes.insert(prev_node);
        current = prev_node;
    }

    rev_steps.reverse();
    Some((rev_steps, total_cost))
}

impl RoutePlanner for WeightedDijkstraPlanner {
    fn planner_version(&self) -> &'static str {
        WEIGHTED_PLANNER_VERSION
    }

    fn scorer_version(&self) -> &'static str {
        EXPECTED_RETRY_SCORER_VERSION
    }

    fn plan(
        &self,
        request: &RoutePlanRequest,
        eligible_transitions: &[RecordedTransition],
        observations: &[ActionObservation],
    ) -> Result<RoutePlanResult, PlannerError> {
        if request.package_name.trim().is_empty() {
            return Err(PlannerError::Validation(
                "package_name is required".to_owned(),
            ));
        }
        if request.current_screen_id == request.destination_screen_id {
            return Ok(RoutePlanResult {
                planner_version: self.planner_version().to_owned(),
                scorer_version: self.scorer_version().to_owned(),
                package_name: request.package_name.clone(),
                current_screen_id: request.current_screen_id.clone(),
                destination_screen_id: request.destination_screen_id.clone(),
                selected_steps: Vec::new(),
                estimated_cost_ms: 0.0,
                reason: "already_at_destination".to_owned(),
                alternatives: Vec::new(),
                evaluated_candidates: 0,
                truncated_candidates: 0,
            });
        }

        let now = request.now.unwrap_or_else(Utc::now);
        let mut obs_by_transition: BTreeMap<&str, Vec<&ActionObservation>> = BTreeMap::new();
        for obs in observations {
            if let Some(tid) = obs.transition_id.as_deref() {
                obs_by_transition.entry(tid).or_default().push(obs);
            }
        }

        let mut all_transitions: Vec<RecordedTransition> = eligible_transitions
            .iter()
            .filter(|t| t.package_name == request.package_name)
            .cloned()
            .collect();
        all_transitions.extend(synthesize_relaunch_candidates(request, &all_transitions));

        let mut scored_by_source: BTreeMap<String, Vec<ScoredEdge>> = BTreeMap::new();
        let mut evaluated_candidates = 0_usize;

        for transition in &all_transitions {
            let matching = obs_by_transition
                .get(transition.id.as_str())
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if let Some(scored) = score_transition(request, transition, matching, now) {
                evaluated_candidates += 1;
                scored_by_source
                    .entry(scored.step.from_screen_id.clone())
                    .or_default()
                    .push(scored);
            }
        }

        // Failure cost is applied BEFORE candidate truncation!
        let mut retained_edges: Vec<ScoredEdge> = Vec::new();
        let mut truncated_candidates = 0_usize;
        for (_, mut edges) in scored_by_source {
            edges.sort_by(|a, b| {
                a.step
                    .estimated_cost_ms
                    .total_cmp(&b.step.estimated_cost_ms)
                    .then_with(|| a.step.transition_id.cmp(&b.step.transition_id))
            });
            if let Some(limit) = request.candidate_limit
                && edges.len() > limit
            {
                truncated_candidates += edges.len() - limit;
                edges.truncate(limit);
            }
            retained_edges.extend(edges);
        }

        let empty_blocked = BTreeSet::new();
        let Some((selected_steps, estimated_cost_ms)) = find_shortest_path_petgraph(
            &retained_edges,
            &request.current_screen_id,
            &request.destination_screen_id,
            &empty_blocked,
        ) else {
            return Err(PlannerError::NoRouteFound {
                package_name: request.package_name.clone(),
                from: request.current_screen_id.clone(),
                to: request.destination_screen_id.clone(),
            });
        };

        let max_alts = request.max_alternatives.unwrap_or(3);
        let mut alternatives: Vec<RouteAlternative> = Vec::new();
        let mut seen_paths: BTreeSet<Vec<String>> = BTreeSet::new();
        seen_paths.insert(
            selected_steps
                .iter()
                .map(|s| s.transition_id.clone())
                .collect(),
        );

        if max_alts > 0 {
            for step in &selected_steps {
                let mut blocked = BTreeSet::new();
                blocked.insert(step.transition_id.clone());
                if let Some((alt_steps, alt_cost)) = find_shortest_path_petgraph(
                    &retained_edges,
                    &request.current_screen_id,
                    &request.destination_screen_id,
                    &blocked,
                ) {
                    let key: Vec<String> =
                        alt_steps.iter().map(|s| s.transition_id.clone()).collect();
                    if seen_paths.insert(key) {
                        alternatives.push(RouteAlternative {
                            total_steps: alt_steps.len(),
                            estimated_cost_ms: alt_cost,
                            reason: format!("alternative_excluding({})", step.transition_id),
                            steps: alt_steps,
                        });
                    }
                }
            }
            alternatives.sort_by(|a, b| {
                a.estimated_cost_ms
                    .total_cmp(&b.estimated_cost_ms)
                    .then_with(|| a.total_steps.cmp(&b.total_steps))
            });
            alternatives.truncate(max_alts);
        }

        let used_relaunch = selected_steps.iter().any(|s| s.is_relaunch);
        let reason = if used_relaunch {
            format!(
                "selected_weighted_dijkstra_via_relaunch(steps={}, cost_ms={estimated_cost_ms:.1})",
                selected_steps.len()
            )
        } else {
            format!(
                "selected_weighted_dijkstra(steps={}, cost_ms={estimated_cost_ms:.1})",
                selected_steps.len()
            )
        };

        Ok(RoutePlanResult {
            planner_version: self.planner_version().to_owned(),
            scorer_version: self.scorer_version().to_owned(),
            package_name: request.package_name.clone(),
            current_screen_id: request.current_screen_id.clone(),
            destination_screen_id: request.destination_screen_id.clone(),
            selected_steps,
            estimated_cost_ms,
            reason,
            alternatives,
            evaluated_candidates,
            truncated_candidates,
        })
    }
}

impl RoutePlanner for FewestStepsPlanner {
    fn planner_version(&self) -> &'static str {
        FEWEST_STEPS_PLANNER_VERSION
    }

    fn scorer_version(&self) -> &'static str {
        UNIT_HOP_SCORER_VERSION
    }

    fn plan(
        &self,
        request: &RoutePlanRequest,
        eligible_transitions: &[RecordedTransition],
        _observations: &[ActionObservation],
    ) -> Result<RoutePlanResult, PlannerError> {
        if request.package_name.trim().is_empty() {
            return Err(PlannerError::Validation(
                "package_name is required".to_owned(),
            ));
        }
        if request.current_screen_id == request.destination_screen_id {
            return Ok(RoutePlanResult {
                planner_version: self.planner_version().to_owned(),
                scorer_version: self.scorer_version().to_owned(),
                package_name: request.package_name.clone(),
                current_screen_id: request.current_screen_id.clone(),
                destination_screen_id: request.destination_screen_id.clone(),
                selected_steps: Vec::new(),
                estimated_cost_ms: 0.0,
                reason: "already_at_destination".to_owned(),
                alternatives: Vec::new(),
                evaluated_candidates: 0,
                truncated_candidates: 0,
            });
        }

        let mut retained_edges: Vec<ScoredEdge> = Vec::new();
        for edge in eligible_transitions {
            if edge.package_name != request.package_name {
                continue;
            }
            if edge.is_dangerous && !request.allow_dangerous_actions {
                continue;
            }
            if edge.is_relaunch && !request.allow_relaunch {
                continue;
            }
            let total = (edge.success_count + edge.failure_count).max(0) as f64;
            let p = if total > 0.0 {
                (edge.success_count as f64 / total).clamp(0.05, 0.999)
            } else {
                0.5
            };
            let dur = if edge.ewma_duration_ms > 0.0 {
                edge.ewma_duration_ms
            } else if edge.avg_duration_ms > 0 {
                edge.avg_duration_ms as f64
            } else {
                DEFAULT_ATTEMPT_MS
            };
            retained_edges.push(ScoredEdge {
                step: PlannedStep {
                    transition_id: edge.id.clone(),
                    from_screen_id: edge.from_screen_id.clone(),
                    to_screen_id: edge.to_screen_id.clone(),
                    action_type: edge.action_type.clone(),
                    selector: edge.selector.clone(),
                    is_relaunch: edge.is_relaunch,
                    repeatable: edge.repeatable,
                    is_dangerous: edge.is_dangerous,
                    auto_retry_allowed: edge.repeatable && !edge.is_dangerous,
                    estimated_cost_ms: 1.0,
                    expected_attempt_ms: dur,
                    recovery_ms: edge.recovery_ms_avg,
                    success_probability: p,
                    failure_probability: 1.0 - p,
                    effective_samples: total,
                    version_matched: true,
                    reason: "fewest_steps_unit_hop".to_owned(),
                },
            });
        }

        let empty_blocked = BTreeSet::new();
        let Some((selected_steps, hop_cost)) = find_shortest_path_petgraph(
            &retained_edges,
            &request.current_screen_id,
            &request.destination_screen_id,
            &empty_blocked,
        ) else {
            return Err(PlannerError::NoRouteFound {
                package_name: request.package_name.clone(),
                from: request.current_screen_id.clone(),
                to: request.destination_screen_id.clone(),
            });
        };

        Ok(RoutePlanResult {
            planner_version: self.planner_version().to_owned(),
            scorer_version: self.scorer_version().to_owned(),
            package_name: request.package_name.clone(),
            current_screen_id: request.current_screen_id.clone(),
            destination_screen_id: request.destination_screen_id.clone(),
            selected_steps: selected_steps.clone(),
            estimated_cost_ms: hop_cost,
            reason: format!("selected_fewest_steps(hops={})", selected_steps.len()),
            alternatives: Vec::new(),
            evaluated_candidates: retained_edges.len(),
            truncated_candidates: 0,
        })
    }
}

impl RoutePlanner for PythonV1DurationTruncatePlanner {
    fn planner_version(&self) -> &'static str {
        PYTHON_V1_PLANNER_VERSION
    }

    fn scorer_version(&self) -> &'static str {
        PYTHON_V1_SCORER_VERSION
    }

    fn plan(
        &self,
        request: &RoutePlanRequest,
        eligible_transitions: &[RecordedTransition],
        _observations: &[ActionObservation],
    ) -> Result<RoutePlanResult, PlannerError> {
        if request.package_name.trim().is_empty() {
            return Err(PlannerError::Validation(
                "package_name is required".to_owned(),
            ));
        }
        if request.current_screen_id == request.destination_screen_id {
            return Ok(RoutePlanResult {
                planner_version: self.planner_version().to_owned(),
                scorer_version: self.scorer_version().to_owned(),
                package_name: request.package_name.clone(),
                current_screen_id: request.current_screen_id.clone(),
                destination_screen_id: request.destination_screen_id.clone(),
                selected_steps: Vec::new(),
                estimated_cost_ms: 0.0,
                reason: "already_at_destination".to_owned(),
                alternatives: Vec::new(),
                evaluated_candidates: 0,
                truncated_candidates: 0,
            });
        }

        let mut by_source: BTreeMap<String, Vec<ScoredEdge>> = BTreeMap::new();
        let mut evaluated_candidates = 0_usize;

        for edge in eligible_transitions {
            if edge.package_name != request.package_name {
                continue;
            }
            if edge.is_dangerous && !request.allow_dangerous_actions {
                continue;
            }
            if edge.is_relaunch && !request.allow_relaunch {
                continue;
            }
            evaluated_candidates += 1;
            let total = (edge.success_count + edge.failure_count).max(0) as f64;
            let p = if total > 0.0 {
                (edge.success_count as f64 / total).clamp(0.05, 0.999)
            } else {
                0.5
            };
            let dur = if edge.ewma_duration_ms > 0.0 {
                edge.ewma_duration_ms
            } else if edge.avg_duration_ms > 0 {
                edge.avg_duration_ms as f64
            } else {
                DEFAULT_ATTEMPT_MS
            };
            by_source
                .entry(edge.from_screen_id.clone())
                .or_default()
                .push(ScoredEdge {
                    step: PlannedStep {
                        transition_id: edge.id.clone(),
                        from_screen_id: edge.from_screen_id.clone(),
                        to_screen_id: edge.to_screen_id.clone(),
                        action_type: edge.action_type.clone(),
                        selector: edge.selector.clone(),
                        is_relaunch: edge.is_relaunch,
                        repeatable: edge.repeatable,
                        is_dangerous: edge.is_dangerous,
                        auto_retry_allowed: edge.repeatable && !edge.is_dangerous,
                        estimated_cost_ms: dur.max(1.0),
                        expected_attempt_ms: dur.max(1.0),
                        recovery_ms: edge.recovery_ms_avg,
                        success_probability: p,
                        failure_probability: 1.0 - p,
                        effective_samples: total,
                        version_matched: true,
                        reason: "python_v1_duration_before_history".to_owned(),
                    },
                });
        }

        // Python v1 ranks outgoing edges by raw duration and truncates to top 3 BEFORE reliability scoring.
        let mut retained_edges = Vec::new();
        let mut truncated_candidates = 0_usize;
        let limit = request.candidate_limit.unwrap_or(3);
        for (_, mut edges) in by_source {
            edges.sort_by(|a, b| {
                a.step
                    .expected_attempt_ms
                    .total_cmp(&b.step.expected_attempt_ms)
                    .then_with(|| a.step.transition_id.cmp(&b.step.transition_id))
            });
            if edges.len() > limit {
                truncated_candidates += edges.len() - limit;
                edges.truncate(limit);
            }
            retained_edges.extend(edges);
        }

        let empty_blocked = BTreeSet::new();
        let Some((selected_steps, total_cost)) = find_shortest_path_petgraph(
            &retained_edges,
            &request.current_screen_id,
            &request.destination_screen_id,
            &empty_blocked,
        ) else {
            return Err(PlannerError::NoRouteFound {
                package_name: request.package_name.clone(),
                from: request.current_screen_id.clone(),
                to: request.destination_screen_id.clone(),
            });
        };

        Ok(RoutePlanResult {
            planner_version: self.planner_version().to_owned(),
            scorer_version: self.scorer_version().to_owned(),
            package_name: request.package_name.clone(),
            current_screen_id: request.current_screen_id.clone(),
            destination_screen_id: request.destination_screen_id.clone(),
            selected_steps: selected_steps.clone(),
            estimated_cost_ms: total_cost,
            reason: format!("selected_python_v1_top3(cost_ms={total_cost:.1})"),
            alternatives: Vec::new(),
            evaluated_candidates,
            truncated_candidates,
        })
    }
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / ((1_u64 << 53) as f64)
    }
}

fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn simulate_planner_suite(
    planner: &dyn RoutePlanner,
    tasks: &[BenchmarkTaskSpec],
    seed: u64,
) -> Result<BenchmarkPlannerMetrics, PlannerError> {
    const MAX_ATTEMPTS_PER_STEP: usize = 5;
    let mut rng = SplitMix64(seed);
    let mut total_trials = 0_usize;
    let mut confirmed_arrivals = 0_usize;
    let mut times_ms: Vec<f64> = Vec::new();
    let mut total_actions = 0_usize;

    for task in tasks {
        let plan = planner.plan(&task.request, &task.transitions, &task.observations)?;
        let by_id: BTreeMap<&str, &RecordedTransition> = task
            .transitions
            .iter()
            .map(|t| (t.id.as_str(), t))
            .collect();

        for _ in 0..task.trials {
            total_trials += 1;
            let mut elapsed_ms = 0.0_f64;
            let mut actions_used = 0_usize;
            let mut trial_ok = true;

            for step in &plan.selected_steps {
                let (true_p, attempt_ms, rec_ms) =
                    if let Some(edge) = by_id.get(step.transition_id.as_str()) {
                        let total = (edge.success_count + edge.failure_count).max(0) as f64;
                        let p = if total > 0.0 {
                            (edge.success_count as f64 / total).clamp(0.05, 0.999)
                        } else {
                            0.50
                        };
                        let dur = if edge.ewma_duration_ms > 0.0 {
                            edge.ewma_duration_ms
                        } else if edge.avg_duration_ms > 0 {
                            edge.avg_duration_ms as f64
                        } else {
                            step.expected_attempt_ms
                        };
                        let rec = if edge.recovery_ms_avg > 0.0 {
                            edge.recovery_ms_avg
                        } else {
                            step.recovery_ms
                        };
                        (p, dur, rec)
                    } else {
                        (
                            step.success_probability,
                            step.expected_attempt_ms,
                            step.recovery_ms,
                        )
                    };

                let max_attempts = if step.auto_retry_allowed {
                    MAX_ATTEMPTS_PER_STEP
                } else {
                    1
                };
                let mut step_confirmed = false;

                for _ in 0..max_attempts {
                    actions_used += 1;
                    elapsed_ms += attempt_ms;
                    if rng.next_f64() < true_p {
                        step_confirmed = true;
                        break;
                    }
                    elapsed_ms += rec_ms;
                }

                if !step_confirmed {
                    trial_ok = false;
                    break;
                }
            }

            if trial_ok {
                confirmed_arrivals += 1;
            }
            times_ms.push(elapsed_ms);
            total_actions += actions_used;
        }
    }

    times_ms.sort_by(f64::total_cmp);
    let confirmed_arrival_rate = if total_trials > 0 {
        confirmed_arrivals as f64 / total_trials as f64
    } else {
        0.0
    };
    let mean_action_count = if total_trials > 0 {
        total_actions as f64 / total_trials as f64
    } else {
        0.0
    };

    Ok(BenchmarkPlannerMetrics {
        planner_version: planner.planner_version().to_owned(),
        scorer_version: planner.scorer_version().to_owned(),
        total_trials,
        confirmed_arrivals,
        confirmed_arrival_rate,
        median_time_ms: percentile_sorted(&times_ms, 0.50),
        p95_time_ms: percentile_sorted(&times_ms, 0.95),
        mean_action_count,
    })
}

fn infer_device_profile(task: &BenchmarkTaskSpec) -> String {
    if let Some(profile) = task
        .device_profile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return profile.to_ascii_lowercase();
    }
    if let Some(dev_id) = task.request.device_id.as_deref() {
        let lower = dev_id.to_ascii_lowercase();
        if lower.contains("redmi") {
            return "redmi".to_owned();
        }
        if lower.contains("emu") || lower.contains("avd") {
            return "emulator".to_owned();
        }
        if !lower.is_empty() {
            return lower;
        }
    }
    "default".to_owned()
}

pub fn run_planner_benchmark(
    tasks: &[BenchmarkTaskSpec],
    seed: u64,
) -> Result<BenchmarkComparisonResult, PlannerError> {
    if tasks.is_empty() {
        return Err(PlannerError::Validation(
            "at least one benchmark task is required".to_owned(),
        ));
    }
    let fewest = FewestStepsPlanner::new();
    let python_v1 = PythonV1DurationTruncatePlanner::new();
    let weighted = WeightedDijkstraPlanner::new();

    let fewest_metrics = simulate_planner_suite(&fewest, tasks, seed)?;
    let python_v1_metrics = simulate_planner_suite(&python_v1, tasks, seed)?;
    let weighted_metrics = simulate_planner_suite(&weighted, tasks, seed)?;

    let mut grouped: BTreeMap<String, Vec<BenchmarkTaskSpec>> = BTreeMap::new();
    for task in tasks {
        grouped
            .entry(infer_device_profile(task))
            .or_default()
            .push(task.clone());
    }

    let mut by_device_profile = BTreeMap::new();
    for (profile, profile_tasks) in grouped {
        let pf = simulate_planner_suite(&fewest, &profile_tasks, seed)?;
        let pv1 = simulate_planner_suite(&python_v1, &profile_tasks, seed)?;
        let pw = simulate_planner_suite(&weighted, &profile_tasks, seed)?;
        by_device_profile.insert(
            profile,
            ProfileBenchmarkSummary {
                weighted_wins_on_confirmed_arrival_rate: pw.confirmed_arrival_rate
                    >= pf.confirmed_arrival_rate
                    && pw.confirmed_arrival_rate >= pv1.confirmed_arrival_rate,
                weighted_wins_on_median_ms: pw.median_time_ms <= pf.median_time_ms
                    && pw.median_time_ms <= pv1.median_time_ms,
                weighted_wins_on_p95_ms: pw.p95_time_ms <= pf.p95_time_ms
                    && pw.p95_time_ms <= pv1.p95_time_ms,
                fewest_steps: pf,
                python_v1: pv1,
                weighted_dijkstra: pw,
            },
        );
    }

    Ok(BenchmarkComparisonResult {
        seed,
        weighted_wins_on_confirmed_arrival_rate: weighted_metrics.confirmed_arrival_rate
            >= fewest_metrics.confirmed_arrival_rate
            && weighted_metrics.confirmed_arrival_rate >= python_v1_metrics.confirmed_arrival_rate,
        weighted_wins_on_median_ms: weighted_metrics.median_time_ms
            <= fewest_metrics.median_time_ms
            && weighted_metrics.median_time_ms <= python_v1_metrics.median_time_ms,
        weighted_wins_on_p95_ms: weighted_metrics.p95_time_ms <= fewest_metrics.p95_time_ms
            && weighted_metrics.p95_time_ms <= python_v1_metrics.p95_time_ms,
        fewest_steps: fewest_metrics,
        python_v1: python_v1_metrics,
        weighted_dijkstra: weighted_metrics,
        by_device_profile,
    })
}
