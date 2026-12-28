-- axl:contract Remove findings.embeddings_* compatibility rows after the new settings names have shipped.
DELETE FROM settings
WHERE key IN (
    'findings.embeddings_provider',
    'findings.embeddings_endpoint',
    'findings.embeddings_model',
    'findings.embeddings_region'
);
