//! Learned source weights survive a restart.

use std::sync::Arc;

use at_app::{build, credibility_path, load_credibility, save_credibility, AppConfig};
use at_core::http::CannedHttp;
use at_core::{Clock, SimClock, SystemClock};

#[test]
fn learned_weights_are_saved_and_loaded() {
    std::env::set_current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = AppConfig::load(std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/live-paper.toml"
    )))
    .unwrap();
    cfg.platform.data_dir = dir.path().to_path_buf();
    let make = || {
        let clock: Arc<dyn Clock> = Arc::new(SimClock::new(SystemClock.now()));
        build(
            &cfg,
            clock,
            Arc::new(CannedHttp::default()),
            Some(
                dir.path()
                    .join(format!("j-{}.sqlite", uuid::Uuid::new_v4())),
            ),
        )
        .unwrap()
    };
    let path = credibility_path(&cfg);

    // First run: nothing saved yet.
    let a = make();
    assert_eq!(load_credibility(&a, &path).unwrap(), 0);
    let mut learned = std::collections::BTreeMap::new();
    learned.insert("bbc_world".to_string(), [3.0, 17.0]);
    a.verifier.import_credibility(&learned).unwrap();
    save_credibility(&a, &path).unwrap();

    // Second run picks it up.
    let b = make();
    assert!(load_credibility(&b, &path).unwrap() >= 1);
    let report = b.verifier.source_report().unwrap();
    let (_, _, now) = report
        .iter()
        .find(|(id, _, _)| id == "bbc_world")
        .expect("bbc listed");
    assert!((now.unwrap() - 0.15).abs() < 1e-9, "{now:?}");
}
