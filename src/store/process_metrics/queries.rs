//! Share the query definitions. The backends differ in bind casts, date arithmetic
//! and JSON array expansion. Reading the parameters before the observed tables
//! lets SQLite seek its scope and time indexes.

macro_rules! process_metrics_queries {
    ($params:literal, $duration:literal, $check_names:literal) => {{
        $crate::store::process_metrics::ProcessMetricsQueries {
            stages: concat!(
                $params,
                ", selected AS (
                    SELECT t.id, t.scope_id, t.project_id, t.created_at, t.done_at, t.status,
                           t.delivery_stage
                      FROM params p CROSS JOIN tasks t
                     WHERE t.scope_id = p.scope_id AND (p.project IS NULL OR t.project_id = p.project)
                       AND t.created_at <= p.snapshot
                ), claims AS (
                    SELECT t.id, MIN(e.created_at) AS claimed_at
                      FROM selected t CROSS JOIN params p
                      JOIN task_events e ON e.scope_id = t.scope_id AND e.task_id = t.id
                       AND e.kind = 'claimed' AND e.created_at <= p.snapshot
                     GROUP BY t.id
                ), delivery AS (
                    SELECT t.id,
                           MAX(CASE WHEN s.stage = 'in_pr' THEN s.reached_at END) AS in_pr_at,
                           MAX(CASE WHEN s.stage = 'merged' THEN s.reached_at END) AS merged_at,
                           MAX(CASE WHEN s.stage = 'released' THEN s.reached_at END) AS released_at,
                           MAX(CASE WHEN s.stage = 'deployed' THEN s.reached_at END) AS deployed_at
                      FROM selected t CROSS JOIN params p
                      JOIN task_stages s ON s.scope_id = t.scope_id AND s.task_id = t.id
                       AND NOT s.implied AND s.reached_at <= p.snapshot
                     GROUP BY t.id
                ), pushes AS (
                    SELECT t.id,
                           MIN(CASE WHEN r.opened_at < r.linked_at THEN r.opened_at
                                    ELSE r.linked_at END) AS first_push_at
                      FROM selected t CROSS JOIN params p
                      JOIN task_prs r ON r.scope_id = t.scope_id AND r.task_id = t.id
                       AND r.linked_at <= p.snapshot
                     GROUP BY t.id
                ), marks AS (
                    SELECT t.*, c.claimed_at, d.in_pr_at, d.merged_at, d.released_at,
                           u.first_push_at,
                           COALESCE(d.deployed_at,
                                    CASE WHEN CAST(pd.stages AS TEXT) LIKE '%\"released\"%'
                                          AND CAST(pd.stages AS TEXT) NOT LIKE '%\"deployed\"%'
                                         THEN d.released_at END) AS deployed_at,
                           (CAST(pd.stages AS TEXT) LIKE '%\"released\"%'
                            OR CAST(pd.stages AS TEXT) LIKE '%\"deployed\"%') AS deploys
                      FROM selected t
                      LEFT JOIN claims c ON c.id = t.id
                      LEFT JOIN delivery d ON d.id = t.id
                      LEFT JOIN pushes u ON u.id = t.id
                      LEFT JOIN project_delivery pd ON pd.scope_id = t.scope_id
                       AND pd.project_id = t.project_id
                ), spans(stage, start_at, end_at, ongoing) AS (
                    SELECT 'cycle_time', created_at, done_at, status NOT IN ('done', 'cancelled')
                      FROM marks
                    UNION ALL
                    SELECT 'open_to_claimed', created_at, claimed_at, status IN ('open', 'requested')
                      FROM marks
                    UNION ALL
                    SELECT 'claimed_to_in_pr', claimed_at, in_pr_at,
                           delivery_stage IS NULL AND status IN ('planning', 'claimed', 'review', 'blocked', 'delivering')
                      FROM marks
                    UNION ALL
                    SELECT 'in_pr_to_merged', in_pr_at, merged_at,
                           status NOT IN ('done', 'cancelled') AND delivery_stage = 'in_pr'
                      FROM marks
                    UNION ALL
                    SELECT 'merged_to_released', merged_at, released_at,
                           status NOT IN ('done', 'cancelled') AND delivery_stage = 'merged'
                      FROM marks
                    UNION ALL
                    SELECT 'push_to_deployed', first_push_at, deployed_at,
                           status NOT IN ('done', 'cancelled') AND COALESCE(deploys, FALSE)
                      FROM marks
                ), samples AS (
                    SELECT stage, start_at, end_at, 0 AS current_sample
                      FROM spans CROSS JOIN params p
                     WHERE end_at BETWEEN p.since AND p.snapshot AND end_at >= start_at
                    UNION ALL
                    SELECT stage, start_at, p.snapshot, 1 AS current_sample
                      FROM spans CROSS JOIN params p
                     WHERE end_at IS NULL AND ongoing AND start_at <= p.snapshot
                ), durations AS (
                    SELECT stage, current_sample, ", $duration, " AS micros FROM samples
                )
                SELECT stage,
                       COUNT(*) FILTER (WHERE current_sample = 0) AS completed_samples,
                       CAST(SUM(micros) FILTER (WHERE current_sample = 0) AS BIGINT) AS completed_microseconds,
                       COUNT(*) FILTER (WHERE current_sample = 1) AS in_progress_samples,
                       CAST(SUM(micros) FILTER (WHERE current_sample = 1) AS BIGINT) AS in_progress_microseconds
                  FROM durations GROUP BY stage"
            ),
            review_rounds: concat!(
                $params,
                " SELECT o.repo, o.pr_number AS number, CAST(SUM(o.item_count) AS BIGINT) AS rounds
                    FROM params p CROSS JOIN process_observations o
                    JOIN tasks t ON t.scope_id = o.scope_id AND t.id = o.task_id
                   WHERE o.scope_id = p.scope_id AND (p.project IS NULL OR t.project_id = p.project)
                     AND o.kind = 'review' AND o.observed_at BETWEEN p.since AND p.snapshot
                   GROUP BY o.repo, o.pr_number ORDER BY rounds DESC, o.repo, o.pr_number"
            ),
            ci_causes: concat!(
                $params,
                " SELECT checks.value AS name, COUNT(*) AS observations
                    FROM params p CROSS JOIN process_observations o
                    JOIN tasks t ON t.scope_id = o.scope_id AND t.id = o.task_id ",
                    $check_names,
                " WHERE o.scope_id = p.scope_id AND (p.project IS NULL OR t.project_id = p.project)
                    AND o.kind = 'ci' AND o.ci_state = 'failing'
                    AND o.observed_at BETWEEN p.since AND p.snapshot
                  GROUP BY checks.value ORDER BY observations DESC, checks.value"
            ),
            flakes: concat!(
                $params,
                ", heads AS (
                    SELECT DISTINCT o.repo, o.pr_number, o.head_sha
                      FROM params p CROSS JOIN process_observations o
                      JOIN tasks t ON t.scope_id = o.scope_id AND t.id = o.task_id
                     WHERE o.scope_id = p.scope_id AND (p.project IS NULL OR t.project_id = p.project)
                       AND o.kind = 'ci' AND o.ci_state IN ('failing', 'passing')
                       AND o.observed_at BETWEEN p.since AND p.snapshot
                ), timeline AS (
                    SELECT o.id, o.repo, o.pr_number, o.head_sha, o.observed_at, o.ci_state,
                           LAG(o.ci_state) OVER (
                               PARTITION BY o.repo, o.pr_number, o.head_sha
                               ORDER BY o.observed_at, o.id
                           ) AS previous
                      FROM params p CROSS JOIN heads h
                      JOIN process_observations o ON o.repo = h.repo
                       AND o.pr_number = h.pr_number AND o.head_sha = h.head_sha
                      JOIN tasks t ON t.scope_id = o.scope_id AND t.id = o.task_id
                     WHERE o.scope_id = p.scope_id AND (p.project IS NULL OR t.project_id = p.project)
                       AND o.kind = 'ci'
                       AND o.ci_state IN ('failing', 'passing') AND o.observed_at <= p.snapshot
                ), transitions AS (
                    SELECT observed_at, ci_state,
                           LEAD(observed_at) OVER (
                               PARTITION BY repo, pr_number, head_sha ORDER BY observed_at, id
                           ) AS next_at
                      FROM timeline
                     WHERE ci_state IS DISTINCT FROM previous
                )
                SELECT COUNT(*) FILTER (WHERE observed_at >= p.since OR next_at >= p.since) AS failure_episodes,
                       COUNT(*) FILTER (WHERE next_at >= p.since) AS recovered
                  FROM transitions CROSS JOIN params p
                 WHERE ci_state = 'failing'"
            ),
            claim_activity: concat!(
                $params,
                ", claimed AS (
                    SELECT t.scope_id, t.id, t.project_id, t.title, t.updated_at, t.owner_session_id
                      FROM params p CROSS JOIN tasks t
                     WHERE t.scope_id = p.scope_id AND (p.project IS NULL OR t.project_id = p.project)
                       AND t.status = 'claimed' AND t.created_at <= p.snapshot
                ), activity AS (
                    SELECT id, updated_at AS touched FROM claimed
                    UNION ALL
                    SELECT c.id, s.last_tool_call_at FROM claimed c
                      JOIN sessions s ON s.scope_id = c.scope_id AND s.id = c.owner_session_id
                    UNION ALL
                    SELECT c.id, MAX(e.created_at) FROM claimed c
                      JOIN task_events e ON e.scope_id = c.scope_id AND e.task_id = c.id
                     WHERE e.kind NOT IN ('needs_you_hidden', 'needs_you_restored') GROUP BY c.id
                    UNION ALL
                    SELECT c.id, MAX(m.created_at) FROM claimed c
                      JOIN messages m ON m.scope_id = c.scope_id AND m.task_id = c.id
                     GROUP BY c.id
                )
                SELECT c.id, c.project_id, c.title, MAX(a.touched) AS last_activity_at
                  FROM claimed c JOIN activity a ON a.id = c.id
                 GROUP BY c.id, c.project_id, c.title
                 ORDER BY last_activity_at, c.id"
            ),
            refused_wakes: concat!(
                $params,
                " SELECT COUNT(*) FROM params p CROSS JOIN wake_attempts w
                    LEFT JOIN tasks t ON t.scope_id = w.scope_id AND t.id = w.task_id
                   WHERE w.scope_id = p.scope_id AND (p.project IS NULL OR t.project_id = p.project)
                     AND w.kind = 'wake' AND w.outcome = 'refused'
                     AND w.created_at BETWEEN p.since AND p.snapshot"
            ),
        }
    }};
}
pub(in crate::store) use process_metrics_queries;

/// The stage samples still in progress, from the open tasks only (the completed ones come
/// from the task-flow rollup). The same spans and rules as `stages`; `$project` is the
/// project condition, empty for every project, so the statement carries no catch-all.
macro_rules! in_progress_query {
    ($params:literal, $duration:literal, $project:literal) => {
        concat!(
            $params,
            ", selected AS (
                SELECT t.id, t.scope_id, t.project_id, t.created_at, t.done_at, t.status,
                       t.delivery_stage
                  FROM params p CROSS JOIN tasks t
                 WHERE t.scope_id = p.scope_id ",
            $project,
            " AND t.status IN ('requested', 'open', 'planning', 'claimed', 'blocked', 'review',
                                'delivering')
                   AND t.created_at <= p.snapshot
            ), claims AS (
                SELECT t.id, MIN(e.created_at) AS claimed_at
                  FROM selected t CROSS JOIN params p
                  JOIN task_events e ON e.scope_id = t.scope_id AND e.task_id = t.id
                   AND e.kind = 'claimed' AND e.created_at <= p.snapshot
                 GROUP BY t.id
            ), delivery AS (
                SELECT t.id,
                       MAX(CASE WHEN s.stage = 'in_pr' THEN s.reached_at END) AS in_pr_at,
                       MAX(CASE WHEN s.stage = 'merged' THEN s.reached_at END) AS merged_at,
                       MAX(CASE WHEN s.stage = 'released' THEN s.reached_at END) AS released_at,
                       MAX(CASE WHEN s.stage = 'deployed' THEN s.reached_at END) AS deployed_at
                  FROM selected t CROSS JOIN params p
                  JOIN task_stages s ON s.scope_id = t.scope_id AND s.task_id = t.id
                   AND NOT s.implied AND s.reached_at <= p.snapshot
                 GROUP BY t.id
            ), pushes AS (
                SELECT t.id,
                       MIN(CASE WHEN r.opened_at < r.linked_at THEN r.opened_at
                                ELSE r.linked_at END) AS first_push_at
                  FROM selected t CROSS JOIN params p
                  JOIN task_prs r ON r.scope_id = t.scope_id AND r.task_id = t.id
                   AND r.linked_at <= p.snapshot
                 GROUP BY t.id
            ), marks AS (
                SELECT t.*, c.claimed_at, d.in_pr_at, d.merged_at, d.released_at,
                       u.first_push_at,
                       COALESCE(d.deployed_at,
                                CASE WHEN CAST(pd.stages AS TEXT) LIKE '%\"released\"%'
                                      AND CAST(pd.stages AS TEXT) NOT LIKE '%\"deployed\"%'
                                     THEN d.released_at END) AS deployed_at,
                       (CAST(pd.stages AS TEXT) LIKE '%\"released\"%'
                        OR CAST(pd.stages AS TEXT) LIKE '%\"deployed\"%') AS deploys
                  FROM selected t
                  LEFT JOIN claims c ON c.id = t.id
                  LEFT JOIN delivery d ON d.id = t.id
                  LEFT JOIN pushes u ON u.id = t.id
                  LEFT JOIN project_delivery pd ON pd.scope_id = t.scope_id
                   AND pd.project_id = t.project_id
            ), spans(stage, start_at, end_at, ongoing) AS (
                SELECT 'cycle_time', created_at, done_at, status NOT IN ('done', 'cancelled')
                  FROM marks
                UNION ALL
                SELECT 'open_to_claimed', created_at, claimed_at, status IN ('open', 'requested')
                  FROM marks
                UNION ALL
                SELECT 'claimed_to_in_pr', claimed_at, in_pr_at,
                       delivery_stage IS NULL AND status IN ('planning', 'claimed', 'review', 'blocked', 'delivering')
                  FROM marks
                UNION ALL
                SELECT 'in_pr_to_merged', in_pr_at, merged_at,
                       status NOT IN ('done', 'cancelled') AND delivery_stage = 'in_pr'
                  FROM marks
                UNION ALL
                SELECT 'merged_to_released', merged_at, released_at,
                       status NOT IN ('done', 'cancelled') AND delivery_stage = 'merged'
                  FROM marks
                UNION ALL
                SELECT 'push_to_deployed', first_push_at, deployed_at,
                       status NOT IN ('done', 'cancelled') AND COALESCE(deploys, FALSE)
                  FROM marks
            ), samples AS (
                SELECT stage, start_at, p.snapshot AS end_at
                  FROM spans CROSS JOIN params p
                 WHERE end_at IS NULL AND ongoing AND start_at <= p.snapshot
            ), durations AS (
                SELECT stage, ",
            $duration,
            " AS micros FROM samples
            )
            SELECT stage, COUNT(*) AS samples, CAST(SUM(micros) AS BIGINT) AS micros
              FROM durations GROUP BY stage"
        )
    };
}
pub(in crate::store) use in_progress_query;
