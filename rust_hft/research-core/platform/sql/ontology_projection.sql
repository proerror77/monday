-- Offline additive PostgreSQL schema for Monday V3 Ontology Phase 2 (read-only projection).
-- Installing this migration never modifies research.* tables, authority mode, or backends.
CREATE SCHEMA IF NOT EXISTS ontology;

CREATE TABLE IF NOT EXISTS ontology.objects (
  rid text PRIMARY KEY CHECK (rid ~ '^ri\.monday\.[a-z]+\.[a-z0-9_]+\.[a-z0-9:_-]+$'),
  object_type text NOT NULL,
  plane text NOT NULL CHECK (plane IN ('data', 'research', 'governance', 'runtime', 'operations')),
  tenant text NOT NULL CHECK (length(tenant) BETWEEN 1 AND 128),
  interfaces text[] NOT NULL DEFAULT ARRAY[]::text[],
  markings text[] NOT NULL CHECK (cardinality(markings) >= 1),
  content_sha256 text CHECK (content_sha256 IS NULL OR content_sha256 ~ '^[0-9a-f]{64}$'),
  revision bigint NOT NULL DEFAULT 0 CHECK (revision >= 0),
  observed_at_ms bigint NOT NULL CHECK (observed_at_ms >= 0),
  properties jsonb NOT NULL CHECK (jsonb_typeof(properties) = 'object')
);

CREATE INDEX IF NOT EXISTS ontology_objects_tenant_type_idx
  ON ontology.objects (tenant, object_type);

CREATE INDEX IF NOT EXISTS ontology_objects_markings_gin_idx
  ON ontology.objects USING GIN (markings);

CREATE INDEX IF NOT EXISTS ontology_objects_interfaces_gin_idx
  ON ontology.objects USING GIN (interfaces);

CREATE TABLE IF NOT EXISTS ontology.links (
  from_rid text NOT NULL REFERENCES ontology.objects(rid),
  link_type text NOT NULL,
  to_rid text NOT NULL REFERENCES ontology.objects(rid),
  tenant text NOT NULL CHECK (length(tenant) BETWEEN 1 AND 128),
  markings text[] NOT NULL CHECK (cardinality(markings) >= 1),
  created_at_ms bigint NOT NULL CHECK (created_at_ms >= 0),
  PRIMARY KEY (from_rid, link_type, to_rid),
  CHECK (from_rid <> to_rid)
);

CREATE INDEX IF NOT EXISTS ontology_links_tenant_to_idx
  ON ontology.links (tenant, to_rid);

CREATE INDEX IF NOT EXISTS ontology_links_markings_gin_idx
  ON ontology.links USING GIN (markings);

CREATE TABLE IF NOT EXISTS ontology.time_series_bindings (
  rid text PRIMARY KEY REFERENCES ontology.objects(rid),
  table_name text NOT NULL CHECK (table_name ~ '^[a-z0-9_.]{1,128}$'),
  series_key text NOT NULL CHECK (length(series_key) BETWEEN 1 AND 256),
  metric_names text[] NOT NULL CHECK (cardinality(metric_names) BETWEEN 1 AND 64)
);

-- Structured Condition-Action-Outcome (ACO) operational knowledge.
-- Strictly constrained at the database layer to M:DATA_DEV only.
CREATE TABLE IF NOT EXISTS ontology.experience_records (
  experience_rid text PRIMARY KEY REFERENCES ontology.objects(rid),
  tenant text NOT NULL CHECK (length(tenant) BETWEEN 1 AND 128),
  market_family text NOT NULL CHECK (market_family IN ('cex', 'prediction')),
  failure_signature text,
  source_evaluation_rid text NOT NULL,
  dataset_sha256 text NOT NULL CHECK (dataset_sha256 ~ '^[0-9a-f]{64}$'),
  protocol_sha256 text NOT NULL CHECK (protocol_sha256 ~ '^[0-9a-f]{64}$'),
  markings text[] NOT NULL CHECK (markings = ARRAY['M:DATA_DEV']),
  document jsonb NOT NULL CHECK (jsonb_typeof(document) = 'object')
);

CREATE INDEX IF NOT EXISTS ontology_experience_tenant_family_idx
  ON ontology.experience_records (tenant, market_family, failure_signature);
