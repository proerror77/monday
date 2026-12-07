-- Read-only record. ADR-0005 retired this schema on 2026-12-03. No code and no documented order installs it.
-- Remove this file after a readback shows that no database has an `ontology` schema.
-- Offline additive PostgreSQL schema for Monday V3 Ontology Phase 3 (Kinetic Layer).
-- Requires ontology_projection.sql. Never modifies research.* tables, authority mode, or backends.
CREATE SCHEMA IF NOT EXISTS ontology;

-- Append-only immutable audit log for every Ontology Action invocation.
CREATE TABLE IF NOT EXISTS ontology.action_audits (
  tenant text NOT NULL CHECK (length(tenant) BETWEEN 1 AND 128),
  action_id text NOT NULL CHECK (action_id ~ '^[0-9a-f]{64}$'),
  action_type text NOT NULL,
  principal_id text NOT NULL CHECK (length(principal_id) BETWEEN 1 AND 128),
  principal_role text NOT NULL,
  idempotency_key text NOT NULL CHECK (length(idempotency_key) BETWEEN 1 AND 128),
  params_sha256 text NOT NULL CHECK (params_sha256 ~ '^[0-9a-f]{64}$'),
  status text NOT NULL CHECK (status IN ('reserved', 'applied', 'pending_approval', 'settled')),
  markings text[] NOT NULL CHECK (cardinality(markings) >= 1),
  target_rids text[] NOT NULL DEFAULT ARRAY[]::text[],
  affected_rids text[] NOT NULL DEFAULT ARRAY[]::text[],
  receipt_sha256 text CHECK (receipt_sha256 IS NULL OR receipt_sha256 ~ '^[0-9a-f]{64}$'),
  created_at_ms bigint NOT NULL CHECK (created_at_ms >= 0),
  payload jsonb NOT NULL CHECK (jsonb_typeof(payload) = 'object'),
  PRIMARY KEY (tenant, action_id),
  UNIQUE (tenant, action_type, idempotency_key)
);

CREATE INDEX IF NOT EXISTS ontology_action_audits_tenant_type_idx
  ON ontology.action_audits (tenant, action_type, created_at_ms DESC);

CREATE INDEX IF NOT EXISTS ontology_action_audits_markings_gin_idx
  ON ontology.action_audits USING GIN (markings);

-- Human-gated proposals submitted via Ontology Actions (e.g., ResearchAgent campaign freeze
-- or promotion proposals). Proposals never grant compute budget, holdout access, or signing authority.
CREATE TABLE IF NOT EXISTS ontology.pending_proposals (
  tenant text NOT NULL CHECK (length(tenant) BETWEEN 1 AND 128),
  proposal_id text NOT NULL CHECK (proposal_id ~ '^[0-9a-f]{64}$'),
  action_type text NOT NULL CHECK (action_type IN ('propose_campaign_freeze', 'propose_promotion')),
  proposer_principal_id text NOT NULL CHECK (length(proposer_principal_id) BETWEEN 1 AND 128),
  idempotency_key text NOT NULL CHECK (length(idempotency_key) BETWEEN 1 AND 128),
  target_rids text[] NOT NULL DEFAULT ARRAY[]::text[],
  markings text[] NOT NULL CHECK (cardinality(markings) >= 1),
  status text NOT NULL CHECK (status IN ('pending', 'approved', 'rejected', 'superseded')),
  proposal_sha256 text NOT NULL CHECK (proposal_sha256 ~ '^[0-9a-f]{64}$'),
  created_at_ms bigint NOT NULL CHECK (created_at_ms >= 0),
  payload jsonb NOT NULL CHECK (jsonb_typeof(payload) = 'object'),
  PRIMARY KEY (tenant, proposal_id),
  UNIQUE (tenant, action_type, idempotency_key)
);

CREATE INDEX IF NOT EXISTS ontology_pending_proposals_tenant_status_idx
  ON ontology.pending_proposals (tenant, status, created_at_ms DESC);

CREATE INDEX IF NOT EXISTS ontology_pending_proposals_markings_gin_idx
  ON ontology.pending_proposals USING GIN (markings);
