-- A delegation whose last recorded tool is the subagent's SubagentHandback has handed its
-- report back: it is done, finished when that tool was recorded, whether or not the
-- harness's SubagentStop (or the handback's PostToolUse) reached Axle.
UPDATE delegations
   SET status = 'done',
       finished_at = COALESCE(finished_at, last_activity_at),
       finished_by = 'subagent'
 WHERE last_tool = 'SubagentHandback' AND status IN ('active', 'lost');
