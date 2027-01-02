//! Read-only MondayV3 source records. Each JSON file is one atomic input.

use super::{mark_domains_incomplete, MAX_INPUT_FILE_BYTES};
use crate::seam_schema::{
    normalize_pipeline_record, reject_raw_holdout_fields, source_type_spec, DomainManifest,
    DomainName,
};
use crate::SeamError;
use hft_fs_safety::{open_bound_dir, read_regular_at};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

pub(crate) fn ingest_source_dir(
    dir: &Path,
    only: Option<DomainName>,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) {
    let affected = if only.is_some() {
        only.as_slice()
    } else {
        &DomainName::ALL
    };
    if let Err(error) = read_sources(dir, only, domains) {
        mark_domains_incomplete(
            domains,
            affected,
            &format!("V3 source input rejected: {error}"),
        );
    }
}

fn read_sources(
    dir: &Path,
    only: Option<DomainName>,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) -> Result<(), SeamError> {
    let (bound, files) = json_files(dir)?;
    for file in files {
        let (bytes, _) = read_regular_at(&bound, &file, MAX_INPUT_FILE_BYTES)?;
        ingest_file(&bytes, only, domains)?;
    }
    Ok(())
}

pub(crate) fn json_files(
    dir: &Path,
) -> Result<(std::fs::File, Vec<std::ffi::OsString>), SeamError> {
    let io_error = |e: std::io::Error| SeamError::Io(e.to_string());
    if !dir.is_dir() {
        return Err(SeamError::Io("missing source directory".into()));
    }
    hft_fs_safety::ensure_real_directory(dir)?;
    let canonical = std::fs::canonicalize(dir).map_err(io_error)?;
    let bound = open_bound_dir(&canonical)?;
    let mut files = std::fs::read_dir(&canonical)
        .map_err(io_error)?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(io_error)?;
    files.retain(|name| {
        !name.to_string_lossy().starts_with('.') && name.to_string_lossy().ends_with(".json")
    });
    files.sort();
    Ok((bound, files))
}

fn ingest_file(
    bytes: &[u8],
    only: Option<DomainName>,
    domains: &mut BTreeMap<DomainName, DomainManifest>,
) -> Result<(), SeamError> {
    let raw: Value = serde_json::from_slice(bytes)?;
    reject_raw_holdout_fields(&raw, "source input")?;
    if raw.get("complete").is_some_and(|c| c != true)
        || raw
            .get("errors")
            .is_some_and(|e| !e.as_array().is_some_and(Vec::is_empty))
    {
        return Err(SeamError::Schema("incomplete input manifest".into()));
    }
    let records = raw["records"]
        .as_object()
        .ok_or_else(|| SeamError::Schema("expected a records object".into()))?;
    let mut staged = Vec::new();
    for (name, rows) in records {
        let spec = source_type_spec(name)
            .filter(|s| only.is_none_or(|d| d == s.domain))
            .ok_or_else(|| SeamError::Schema("unsupported V3 source for this directory".into()))?;
        let rows = rows
            .as_array()
            .ok_or_else(|| SeamError::Schema(format!("expected an array of {name}")))?;
        for row in rows {
            staged.push((spec, normalize_pipeline_record(spec.domain, name, row)?));
        }
    }
    for (spec, row) in staged {
        domains
            .get_mut(&spec.domain)
            .expect("all seven domains")
            .records
            .entry(spec.object_type.into())
            .or_default()
            .push(row);
    }
    Ok(())
}
