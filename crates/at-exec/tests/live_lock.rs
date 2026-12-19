mod common;

use std::sync::Arc;

use at_core::BrokerAdapter;
use at_exec::{ExecConfig, ExecMode, LIVE_ACK_ENV, LIVE_ACK_VALUE};
use common::*;

fn live() -> Vec<Arc<dyn BrokerAdapter>> {
    vec![Arc::new(StubAdapter::new("real_broker", true, 300.0))]
}

#[test]
fn paper_mode_refuses_live_adapter_even_with_ack() {
    let r = stub_engine(ExecConfig::default(), live(), |_| {
        Some(LIVE_ACK_VALUE.to_string())
    });
    let err = r.err().expect("must refuse").to_string();
    assert!(err.contains("real_broker"), "{err}");
}

#[test]
fn live_mode_without_ack_refuses() {
    let cfg = ExecConfig {
        mode: ExecMode::Live,
        ..Default::default()
    };
    assert!(stub_engine(cfg.clone(), live(), |_| None).is_err());
    assert!(stub_engine(cfg, live(), |k| (k == LIVE_ACK_ENV)
        .then(|| "yes".to_string()))
    .is_err());
}

#[test]
fn live_mode_with_both_keys_is_accepted() {
    let cfg = ExecConfig {
        mode: ExecMode::Live,
        ..Default::default()
    };
    assert!(stub_engine(cfg, live(), |k| (k == LIVE_ACK_ENV)
        .then(|| LIVE_ACK_VALUE.to_string()))
    .is_ok());
}

#[test]
fn non_live_adapters_never_need_the_lock() {
    let a: Vec<Arc<dyn BrokerAdapter>> = vec![Arc::new(StubAdapter::new("sim", false, 300.0))];
    assert!(stub_engine(ExecConfig::default(), a, |_| None).is_ok());
}

#[test]
fn mixed_adapters_are_refused_when_any_is_live() {
    let a: Vec<Arc<dyn BrokerAdapter>> = vec![
        Arc::new(StubAdapter::new("sim", false, 300.0)),
        Arc::new(StubAdapter::new("real", true, 300.0)),
    ];
    assert!(stub_engine(ExecConfig::default(), a, |_| None).is_err());
}

#[test]
fn construction_validates_adapters_and_config() {
    assert!(stub_engine(ExecConfig::default(), vec![], |_| None).is_err());
    let dup: Vec<Arc<dyn BrokerAdapter>> = vec![
        Arc::new(StubAdapter::new("x", false, 1.0)),
        Arc::new(StubAdapter::new("x", false, 1.0)),
    ];
    assert!(stub_engine(ExecConfig::default(), dup, |_| None).is_err());
    let bad = ExecConfig {
        starting_cash: f64::NAN,
        ..Default::default()
    };
    let one: Vec<Arc<dyn BrokerAdapter>> = vec![Arc::new(StubAdapter::new("x", false, 1.0))];
    assert!(stub_engine(bad, one, |_| None).is_err());
}
