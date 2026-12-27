# Device-scoped direct chats

Paired mobile devices need to list the history of human–agent conversations.
`GET /v1/operator/chats` is available to device, teammate, and owner operator
credentials and returns only the authenticated operator's direct messages
across sessions. The inbox continues to serve its existing purpose.

The response contains message ID, agent identity (ID, project ID, host, and
harness), direction, subject, body, and creation time. The endpoint is read-only.
System mail, project mail, agent-to-agent mail, task and thread messages, and
plans are outside its scope.

The store applies the same participant and message eligibility predicates to
both the cursor and the page. Results are newest first. An optional agent ID
narrows the conversation to one agent. The exclusive `before` message ID must
identify an eligible message within the authenticated operator and the agent
filter, or the page is empty. The page size defaults to 50 and is bounded at
1–100. Results include a continuation cursor only when more messages exist.
