use runtime::SystemBuilder;
use std::fs;

#[test]
fn retired_venue_config_fails_startup() {
    let manifest_dir =
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by cargo test");
    let source = fs::read_to_string(
        std::path::Path::new(&manifest_dir).join("../../config/dev/system.yaml"),
    )
    .expect("read known-good system config");
    let retired = source.replace("venue_type: BINANCE", "venue_type: HYPERLIQUID");
    assert_ne!(retired, source, "fixture must contain the supported venue");

    let path = std::env::temp_dir().join(format!(
        "hft-runtime-retired-venue-{}.yaml",
        std::process::id()
    ));
    fs::write(&path, retired).expect("write retired venue config");

    let result = SystemBuilder::from_yaml(path.to_str().expect("UTF-8 temp path"));
    let _ = fs::remove_file(path);

    let err = match result {
        Ok(_) => panic!("retired venue must fail startup"),
        Err(err) => err.to_string(),
    };
    assert!(
        err.contains("retired runtime adapter"),
        "unexpected error: {err}"
    );
}
