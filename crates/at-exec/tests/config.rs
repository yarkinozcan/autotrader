use at_exec::{ExecConfig, ExecMode, StandardCalendar};
use serde::Deserialize;

#[derive(Deserialize)]
struct File {
    execution: ExecConfig,
}

#[test]
fn shipped_example_config_parses_and_validates() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/examples/execution.toml"
    );
    let text = std::fs::read_to_string(path).expect("example config exists");
    let cfg = toml::from_str::<File>(&text)
        .expect("example config parses")
        .execution;
    cfg.validate().unwrap();
    assert_eq!(cfg.mode, ExecMode::Paper);
    assert_eq!(
        cfg.calendar.bist_holidays.len(),
        14,
        "only fixed-date holidays are listed"
    );
    assert_eq!(
        cfg.starting_cash, cfg.paper.starting_cash,
        "ledger and paper broker cash must match"
    );
    assert_eq!(cfg.paper.fee_bps.len(), 6);
    StandardCalendar::new(cfg.calendar).unwrap();
}

#[test]
fn example_equals_defaults_where_documented() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/examples/execution.toml"
    );
    let cfg = toml::from_str::<File>(&std::fs::read_to_string(path).unwrap())
        .unwrap()
        .execution;
    let d = ExecConfig::default();
    assert_eq!(cfg.twap_slices, d.twap_slices);
    assert_eq!(cfg.max_retries, d.max_retries);
    assert_eq!(cfg.paper.fee_bps, d.paper.fee_bps);
    assert_eq!(cfg.calendar.bist_holidays, d.calendar.bist_holidays);
}

#[test]
fn empty_section_gives_safe_defaults() {
    let cfg: ExecConfig = toml::from_str("").unwrap();
    assert_eq!(cfg.mode, ExecMode::Paper);
}
