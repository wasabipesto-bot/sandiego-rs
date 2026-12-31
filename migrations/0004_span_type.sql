-- A visit has a name (label) and may count as something broader (type): a dormitory that was home, an office that
-- was work. Metrics match either.
CREATE OR REPLACE VIEW api.spans AS
SELECT x.start_ts, x.end_ts, x.kind, x.label, s.key AS source, x.attrs->>'type' AS type
FROM span x JOIN source s ON s.id = x.source_id;
