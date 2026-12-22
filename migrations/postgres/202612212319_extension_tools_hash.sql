-- The tool-list hash a proxied MCP extension was pinned to after approval (NULL: not yet
-- pinned). An approval clears it; a different hash at the next connect stops the extension.
ALTER TABLE extension_approvals ADD COLUMN tools_hash TEXT;
