//! CG / CF-SD-002: cancel the real EC construction stages, not a synthetic loop.
use rena_owl::ec::EventCalculus;
use rena_owl::error::ReasonerError;
use rena_rdf::parser::{turtle::TurtleParser, RdfParser};
use rena_rdf::Quad;

fn events() -> Vec<Quad> {
    let text = br#"@prefix ec: <https://rena.dev/ec#> .
        <urn:on> ec:happensAt 1 ; ec:initiates <urn:f> .
        <urn:off> ec:happensAt 3 ; ec:terminates <urn:f> .
        <urn:f> ec:fluentOf <urn:s> ; ec:prop <urn:p> ; ec:value <urn:o> .
    "#;
    TurtleParser
        .parse(text)
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

fn cancel_at(limit: usize) -> impl FnMut() -> Result<(), ReasonerError> {
    let mut calls = 0;
    move || {
        calls += 1;
        if calls >= limit {
            Err(ReasonerError::EcBuild("test stage cancellation".into()))
        } else {
            Ok(())
        }
    }
}

#[test]
fn cg_ec_callback_cancels_scan_and_post_scan_work() {
    let input = events();
    for stop in [1, input.len() + 3] {
        let error = EventCalculus::from_quads_checked(&input, &mut cancel_at(stop)).unwrap_err();
        assert!(error.to_string().contains("test stage cancellation"));
    }
}

#[test]
fn cg_ec_checked_preserves_events_and_interval_roundtrip() {
    let input = events();
    let original = EventCalculus::from_quads(&input).unwrap();
    let checked = EventCalculus::from_quads_checked(&input, &mut || Ok(())).unwrap();
    assert_eq!(original.to_quads(None), checked.to_quads(None));
    let intervals = original.to_quads(None);
    let replay = EventCalculus::from_quads_checked(&intervals, &mut || Ok(())).unwrap();
    assert_eq!(original.to_quads(None), replay.to_quads(None));
    let mut total = 0;
    EventCalculus::from_quads_checked(&intervals, &mut || {
        total += 1;
        Ok(())
    })
    .unwrap();
    assert!(total > intervals.len() + 3);
    let error =
        EventCalculus::from_quads_checked(&intervals, &mut cancel_at(total - 1)).unwrap_err();
    assert!(error.to_string().contains("test stage cancellation"));
}
