-- When a session's context was last read below its project's handoff threshold (a
-- compaction or a clear shrank it). A context handoff asked before this time no longer
-- holds the episode, so the next reading over the threshold asks again.
ALTER TABLE session_runtime ADD COLUMN context_low_at timestamptz;
