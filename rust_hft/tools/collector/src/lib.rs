#![allow(unexpected_cfgs)]
#![forbid(unsafe_code)]

pub mod archive_continuity;
pub mod binance_fee_artifact;
pub mod binance_fee_upload;
pub mod binance_spot_reference_artifact;
pub mod binance_spot_reference_collector;
pub mod binance_usdm_reference_artifact;
pub mod binance_usdm_reference_collector;
pub mod binance_usdm_reference_upload;
pub mod binance_vision_oi_study;
pub mod lob_archiver;
pub mod oi_vol_sequence_study;
pub mod polymarket_evidence_artifact;
pub mod polymarket_live_recorder;
pub mod polymarket_parity;
pub mod polymarket_poly_data;
pub mod polymarket_raw;
pub mod polymarket_research_import;
pub mod polymarket_research_normalize;
pub mod polymarket_research_select;
pub mod polymarket_upload;
pub mod research_inventory;
pub mod source_catalog;

pub use source_catalog::{
    acquire_dataset, source_catalog, DataAcquisitionMission, QualityRequirements, SourceCapability,
    SourceDescriptor,
};
