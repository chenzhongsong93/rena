use rena_lo_spi::{HARD_CEILING_EXPOSURE_MAX_FANOUT, RMETA_PERSPECTIVE, RMETA_TTL_RAW};
use rena_rdf::parser::turtle::TurtleParser;
use rena_rdf::parser::RdfParser;
use rena_world_compiler::compile_meta_bindings;

#[test]
fn compile_meta_bindings_is_deterministic_and_extracts_full_closure() {
    let domain_ttl = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix owl:   <http://www.w3.org/2002/07/owl#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix x:     <https://example.org/ns/xianxia#> .

x:Cultivator rdfs:subClassOf rmeta:Perspective .
x:InnerDisciple rdfs:subClassOf x:Cultivator .
x:Observer rdfs:subClassOf rmeta:Perspective .

x:samePavilion rdfs:subPropertyOf rmeta:coPresence ; rdfs:domain x:Cultivator .
x:voiceTransmit rdfs:subPropertyOf rmeta:channel ; rdfs:domain x:Cultivator .
x:sectMember rdfs:subPropertyOf rmeta:membership ; rdfs:domain x:Cultivator .

x:MegaSect rmeta:maxFanout 500 .
x:PublicSquare rmeta:bridgeable false .

x:PsychTension rdfs:subPropertyOf rmeta:signal .
x:Dilemma rdfs:subPropertyOf x:PsychTension ; rmeta:salience "0.90"^^xsd:decimal ; rmeta:stalenessWindow 12 .

x:aliveState a owl:FunctionalProperty ; rmeta:perspectival true .
x:indirectKnow owl:propertyChainAxiom ( x:samePavilion x:voiceTransmit ) .
x:RuleA a rmeta:Rule ; rmeta:validFrom 5 ; rmeta:validUntil 40 .
"#;

    let mut quads: Vec<_> = TurtleParser
        .parse(RMETA_TTL_RAW.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    quads.extend(
        TurtleParser
            .parse(domain_ttl.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
    );

    let forward = compile_meta_bindings(&quads);
    let mut reversed = quads.clone();
    reversed.reverse();
    let backward = compile_meta_bindings(&reversed);
    assert_eq!(
        forward, backward,
        "MetaBindings compilation must be deterministic under shuffled triples"
    );

    const X: &str = "https://example.org/ns/xianxia#";
    assert!(forward.perspective_classes.contains(RMETA_PERSPECTIVE));
    assert!(forward
        .perspective_classes
        .contains(&format!("{X}InnerDisciple")));
    assert!(forward
        .perspective_classes
        .contains(&format!("{X}Observer")));
    assert!(forward
        .copresence_props
        .contains(&format!("{X}samePavilion")));
    assert!(forward.channel_props.contains(&format!("{X}voiceTransmit")));
    assert!(forward.membership_props.contains(&format!("{X}sectMember")));
    assert_eq!(
        forward.explicit_max_fanout.get(&format!("{X}MegaSect")),
        Some(&HARD_CEILING_EXPOSURE_MAX_FANOUT)
    );
    assert!(forward
        .unbridgeable_iris
        .contains(&format!("{X}PublicSquare")));
    assert_eq!(
        forward.signal_dimensions.get(&format!("{X}Dilemma")),
        Some(&vec![format!("{X}PsychTension")])
    );
    assert_eq!(
        forward.salience_map.get(&format!("{X}Dilemma")),
        Some(&0.90)
    );
    assert_eq!(
        forward.staleness_windows.get(&format!("{X}Dilemma")),
        Some(&12)
    );
    assert!(forward
        .functional_properties
        .contains(&format!("{X}aliveState")));
    assert!(forward
        .perspectival_targets
        .contains(&format!("{X}aliveState")));
    assert_eq!(
        forward.property_chains,
        vec![(
            format!("{X}indirectKnow"),
            vec![format!("{X}samePavilion"), format!("{X}voiceTransmit")]
        )]
    );
    assert_eq!(
        forward.validity_windows.get(&format!("{X}RuleA")),
        Some(&(5, Some(40)))
    );
}
