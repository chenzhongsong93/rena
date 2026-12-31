use rena_lo_spi::{
    JsonTerm, JsonTripleTerm, MetaBindings, Truth4, DEFAULT_EXPOSURE_MAX_FANOUT, RMETA_BELIEF,
    RMETA_BRIDGEABLE, RMETA_CO_PRESENCE, RMETA_CURSOR, RMETA_FALSE, RMETA_HOLDER, RMETA_MEMBERSHIP,
    RMETA_OPEN, RMETA_PERSPECTIVE, RMETA_TRUE, RMETA_TRUTH_VALUE, RMETA_UNKNOWN, RMETA_VALID_FROM,
    RMETA_VALID_UNTIL, RMETA_WORLD_TRUTH,
};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_world_epistemic::{
    materialize_scoped_effective_quads, project_lo_epistemic_view,
    project_lo_epistemic_view_at_cursor, EpistemicGapKind,
};
use rena_world_spi::{COG_VISIBILITY, COG_VISIBLE_TO, RDF_REIFIES, RDF_TYPE};
use std::sync::Arc;

const X: &str = "https://example.org/ns/xianxia#";

fn iri(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn pred(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn plain_lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.into(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

#[test]
fn op1_meta_bindings_projects_observer_false_belief_and_rejects_unbound_wild_prop() {
    let mut bindings = MetaBindings::default();
    bindings
        .perspective_classes
        .insert(RMETA_PERSPECTIVE.into());
    bindings
        .perspective_classes
        .insert(format!("{X}Cultivator"));
    bindings.perspective_classes.insert(format!("{X}Reader"));
    bindings.copresence_props.insert(RMETA_CO_PRESENCE.into());
    bindings.copresence_props.insert(format!("{X}sameRoom"));

    let secret_tt = Term::Triple(Arc::new(TripleTerm::new(
        iri(&format!("{X}lin")),
        pred(&format!("{X}possesses")),
        iri(&format!("{X}jade")),
    )));

    let quads = vec![
        Quad::triple(
            iri(&format!("{X}reader1")),
            pred(RDF_TYPE),
            iri(&format!("{X}Reader")),
        ),
        Quad::triple(
            iri(&format!("{X}lin")),
            pred(RDF_TYPE),
            iri(&format!("{X}Cultivator")),
        ),
        Quad::triple(
            iri(&format!("{X}su")),
            pred(RDF_TYPE),
            iri(&format!("{X}Cultivator")),
        ),
        // 显式绑定 rmeta:coPresence 子属性同席
        Quad::triple(
            iri(&format!("{X}lin")),
            pred(&format!("{X}sameRoom")),
            iri(&format!("{X}pavilion")),
        ),
        Quad::triple(
            iri(&format!("{X}su")),
            pred(&format!("{X}sameRoom")),
            iri(&format!("{X}pavilion")),
        ),
        // 未绑定 rmeta:exposure 的野生 atLocation 绝不偷跑曝光！
        Quad::triple(
            iri(&format!("{X}lin")),
            pred(&format!("{X}atLocation")),
            iri(&format!("{X}market")),
        ),
        Quad::triple(
            iri(&format!("{X}spy")),
            pred(&format!("{X}atLocation")),
            iri(&format!("{X}market")),
        ),
        // 客观真值为 True，但 reader1 误信为 False -> 保留 Truth4::False 并产出 dramatic_irony
        Quad::triple(secret_tt.clone(), pred(RMETA_WORLD_TRUTH), iri(RMETA_TRUE)),
        Quad::triple(
            iri(&format!("{X}b_reader")),
            pred(RDF_TYPE),
            iri(RMETA_BELIEF),
        ),
        Quad::triple(iri(&format!("{X}b_reader")), pred(RDF_REIFIES), secret_tt),
        Quad::triple(
            iri(&format!("{X}b_reader")),
            pred(RMETA_HOLDER),
            iri(&format!("{X}reader1")),
        ),
        Quad::triple(
            iri(&format!("{X}b_reader")),
            pred(RMETA_TRUTH_VALUE),
            iri(RMETA_FALSE),
        ),
    ];

    let lin_proj =
        project_lo_epistemic_view(&quads, &bindings, &format!("{X}lin"), false, None).unwrap();
    assert!(lin_proj.exposed_peers.contains(&format!("{X}su")));
    assert!(
        !lin_proj.exposed_peers.contains(&format!("{X}spy")),
        "unbound wild atLocation must NOT leak exposure"
    );

    let reader_proj =
        project_lo_epistemic_view(&quads, &bindings, &format!("{X}reader1"), true, None).unwrap();
    let expected_jt = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: format!("{X}lin"),
        },
        p: format!("{X}possesses"),
        o: JsonTerm::Iri {
            value: format!("{X}jade"),
        },
    };
    assert_eq!(
        reader_proj.belief_truths.get(&expected_jt),
        Some(&Truth4::False)
    );
    assert!(reader_proj
        .gaps
        .iter()
        .any(|g| g.kind == EpistemicGapKind::WorldTrueHolderFalse && g.triple == expected_jt));
}

#[test]
fn op1_enforces_max_fanout_cap_and_unbridgeable_hub_guard() {
    let mut bindings = MetaBindings::default();
    bindings.membership_props.insert(RMETA_MEMBERSHIP.into());
    bindings.copresence_props.insert(RMETA_CO_PRESENCE.into());

    let mut quads = Vec::new();
    // 150 成员大组织容器（超默认 32 硬顶，不得 O(N^2) 广播）
    for i in 0..150 {
        quads.push(Quad::triple(
            iri(&format!("{X}member_{i}")),
            pred(RMETA_MEMBERSHIP),
            iri(&format!("{X}mega_sect")),
        ));
    }
    // 标注 rmeta:bridgeable false 的公共大广场
    quads.push(Quad::triple(
        iri(&format!("{X}grand_square")),
        pred(RMETA_BRIDGEABLE),
        Term::Literal(Literal {
            lexical: "false".into(),
            datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#boolean")),
            lang: None,
            dir: None,
        }),
    ));
    quads.push(Quad::triple(
        iri(&format!("{X}member_0")),
        pred(RMETA_CO_PRESENCE),
        iri(&format!("{X}grand_square")),
    ));
    quads.push(Quad::triple(
        iri(&format!("{X}stranger")),
        pred(RMETA_CO_PRESENCE),
        iri(&format!("{X}grand_square")),
    ));

    let proj =
        project_lo_epistemic_view(&quads, &bindings, &format!("{X}member_0"), false, None).unwrap();
    assert!(
        proj.exposed_peers.is_empty(),
        "mega_sect and unbridgeable square must not broadcast peers"
    );
    assert_eq!(proj.stage_output.exposure_fanout_capped.len(), 1);
    let cap = &proj.stage_output.exposure_fanout_capped[0];
    assert_eq!(cap.hub_iri, format!("{X}mega_sect"));
    assert_eq!(cap.observed_fanout, 150);
    assert_eq!(cap.max_fanout, DEFAULT_EXPOSURE_MAX_FANOUT);
}

#[test]
fn op1_noninterference_is_byte_identical_under_private_and_other_belief_flips() {
    let bindings = MetaBindings::default();
    let make_world = |secret_val: &str, other_truth: &str| {
        let tt = Term::Triple(Arc::new(TripleTerm::new(
            iri(&format!("{X}vault")),
            pred(&format!("{X}code")),
            Term::Literal(Literal {
                lexical: secret_val.into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        )));
        vec![
            Quad::triple(
                iri(&format!("{X}pub_node")),
                pred(&format!("{X}label")),
                Term::Literal(Literal {
                    lexical: "open".into(),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            ),
            Quad::triple(
                iri(&format!("{X}vault")),
                pred(COG_VISIBILITY),
                Term::Literal(Literal {
                    lexical: "private".into(),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            ),
            Quad::triple(
                iri(&format!("{X}vault")),
                pred(&format!("{X}code")),
                Term::Literal(Literal {
                    lexical: secret_val.into(),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            ),
            Quad::triple(tt.clone(), pred(RMETA_WORLD_TRUTH), iri(other_truth)),
            Quad::triple(
                iri(&format!("{X}b_other")),
                pred(RDF_TYPE),
                iri(RMETA_BELIEF),
            ),
            Quad::triple(iri(&format!("{X}b_other")), pred(RDF_REIFIES), tt),
            Quad::triple(
                iri(&format!("{X}b_other")),
                pred(RMETA_HOLDER),
                iri(&format!("{X}other")),
            ),
            Quad::triple(
                iri(&format!("{X}b_other")),
                pred(RMETA_TRUTH_VALUE),
                iri(other_truth),
            ),
        ]
    };

    let p1 = project_lo_epistemic_view(
        &make_world("1111", RMETA_TRUE),
        &bindings,
        &format!("{X}alice"),
        false,
        None,
    )
    .unwrap();
    let p2 = project_lo_epistemic_view(
        &make_world("9999", RMETA_FALSE),
        &bindings,
        &format!("{X}alice"),
        false,
        None,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_vec(&p1).unwrap(),
        serde_json::to_vec(&p2).unwrap()
    );
}

#[test]
fn carbon_bug4_rdf12_reifier_world_truth_in_op1() {
    // OP1 supports standard RDF 1.2 Reifier form (?r rdf:reifies <<( s p o )>> ; rmeta:worldTruth rmeta:True)
    // AND hides pure worldTruth reifier from blind perspective
    let bindings = MetaBindings::default();
    let secret_tt = Term::Triple(Arc::new(TripleTerm::new(
        iri(&format!("{X}vault")),
        pred(&format!("{X}contains")),
        iri(&format!("{X}scroll")),
    )));
    let quads = vec![
        Quad::triple(
            iri(&format!("{X}wt_reifier")),
            pred(RDF_REIFIES),
            secret_tt.clone(),
        ),
        Quad::triple(
            iri(&format!("{X}wt_reifier")),
            pred(RMETA_WORLD_TRUTH),
            iri(RMETA_TRUE),
        ),
        Quad::triple(
            iri(&format!("{X}b_alice")),
            pred(RDF_TYPE),
            iri(RMETA_BELIEF),
        ),
        Quad::triple(iri(&format!("{X}b_alice")), pred(RDF_REIFIES), secret_tt),
        Quad::triple(
            iri(&format!("{X}b_alice")),
            pred(RMETA_HOLDER),
            iri(&format!("{X}alice")),
        ),
        Quad::triple(
            iri(&format!("{X}b_alice")),
            pred(RMETA_TRUTH_VALUE),
            iri(RMETA_FALSE),
        ),
    ];
    let proj_alice =
        project_lo_epistemic_view(&quads, &bindings, &format!("{X}alice"), true, None).unwrap();
    assert!(
        proj_alice
            .gaps
            .iter()
            .any(|g| g.kind == EpistemicGapKind::WorldTrueHolderFalse),
        "RDF 1.2 Reifier worldTruth must yield WorldTrueHolderFalse gap"
    );
    let proj_bob =
        project_lo_epistemic_view(&quads, &bindings, &format!("{X}bob"), false, None).unwrap();
    assert!(
        proj_bob.visible_triples.is_empty(),
        "blind bob must see neither alice's belief nor the worldTruth reifier"
    );
}

#[test]
fn t_final_05_dual_ns_fail_closed_exposure_delivery_and_object_leak_matrix() {
    let mut bindings = MetaBindings::default();
    bindings
        .perspective_classes
        .insert(RMETA_PERSPECTIVE.into());
    bindings.perspective_classes.insert(format!("{X}Actor"));
    bindings.copresence_props.insert(RMETA_CO_PRESENCE.into());
    bindings.copresence_props.insert(format!("{X}sameRoom"));

    let https_vis = "https://rena.xingdongweitu.com/ns/cognition#visibility";
    let https_cannot = "https://rena.xingdongweitu.com/ns/cognition#cannotObserve";
    let https_wt = "https://rena.xingdongweitu.com/ns/cognition#worldTruth";

    let mut quads = vec![
        Quad::triple(
            iri(&format!("{X}viewer")),
            pred(&format!("{X}sameRoom")),
            iri(&format!("{X}Here")),
        ),
        // 全局公开背景（无曝光枢纽归属，应当可见）
        Quad::triple(
            iri(&format!("{X}global_lore")),
            pred(&format!("{X}tag")),
            iri(&format!("{X}Rule1")),
        ),
    ];

    // 构造 Here vs Away 两处场景，每处 6 种基础标记主体
    let mut all_marks = Vec::new();
    for (room, hub) in [("Here", format!("{X}Here")), ("Away", format!("{X}Away"))] {
        let bare = format!("{X}{room}_bare");
        let urn_p = format!("{X}{room}_urn_private");
        let https_p = format!("{X}{room}_https_private");
        let unk_p = format!("{X}{room}_unknown_tag");
        let pub_n = format!("{X}{room}_public");
        let loc_n = format!("{X}{room}_local");
        let deny_n = format!("{X}{room}_cannot_observe");
        let wt_only = format!("{X}{room}_wt_only");

        for s in [&bare, &urn_p, &https_p, &unk_p, &pub_n, &loc_n, &deny_n] {
            quads.push(Quad::triple(
                iri(s),
                pred(&format!("{X}sameRoom")),
                iri(&hub),
            ));
            quads.push(Quad::triple(
                iri(s),
                pred(&format!("{X}clue")),
                iri(&format!("{s}_val")),
            ));
        }

        let lit = |v: &str| {
            Term::Literal(Literal {
                lexical: v.into(),
                datatype: None,
                lang: None,
                dir: None,
            })
        };
        quads.push(Quad::triple(
            iri(&urn_p),
            pred(COG_VISIBILITY),
            lit("private"),
        ));
        quads.push(Quad::triple(iri(&https_p), pred(https_vis), lit("private")));
        quads.push(Quad::triple(
            iri(&unk_p),
            pred(https_vis),
            lit("top_secret_custom"),
        ));
        quads.push(Quad::triple(iri(&pub_n), pred(https_vis), lit("public")));
        quads.push(Quad::triple(iri(&loc_n), pred(https_vis), lit("local")));
        quads.push(Quad::triple(iri(&deny_n), pred(https_vis), lit("public")));
        quads.push(Quad::triple(
            iri(&deny_n),
            pred(https_cannot),
            iri(&format!("{X}viewer")),
        ));

        // worldTruth-only Reifier（必须彻底隐藏）
        let wt_tt = Term::Triple(Arc::new(TripleTerm::new(
            iri(&wt_only),
            pred(&format!("{X}clue")),
            iri(&format!("{wt_only}_val")),
        )));
        quads.push(Quad::triple(
            iri(&format!("{X}reif_wt_{room}")),
            pred(RDF_REIFIES),
            wt_tt,
        ));
        quads.push(Quad::triple(
            iri(&format!("{X}reif_wt_{room}")),
            pred(https_wt),
            iri(RMETA_TRUE),
        ));

        all_marks.push((
            room, bare, urn_p, https_p, unk_p, pub_n, loc_n, deny_n, wt_only,
        ));
    }

    // 宾语与嵌套 Term::Triple 指向私密节点，禁止旁路泄露
    let https_secret_vault = format!("{X}Here_https_private");
    quads.push(Quad::triple(
        iri(&format!("{X}global_lore")),
        pred(&format!("{X}pointsTo")),
        iri(&https_secret_vault),
    ));
    let nested_secret = Term::Triple(Arc::new(TripleTerm::new(
        iri(&https_secret_vault),
        pred(&format!("{X}secretCode")),
        iri(&format!("{X}Code999")),
    )));
    quads.push(Quad::triple(
        iri(&format!("{X}global_lore")),
        pred(&format!("{X}mentionsTriple")),
        nested_secret,
    ));

    let proj =
        project_lo_epistemic_view(&quads, &bindings, &format!("{X}viewer"), false, None).unwrap();

    // 1. exposed_peers 仅含 Here 同场非私密非拒成员，绝不含 Here 私密或 cannotObserve 成员
    assert!(proj.exposed_peers.contains(&format!("{X}Here_bare")));
    assert!(proj.exposed_peers.contains(&format!("{X}Here_public")));
    assert!(proj.exposed_peers.contains(&format!("{X}Here_local")));
    assert!(!proj.exposed_peers.contains(&format!("{X}Here_urn_private")));
    assert!(!proj
        .exposed_peers
        .contains(&format!("{X}Here_https_private")));
    assert!(!proj.exposed_peers.contains(&format!("{X}Here_unknown_tag")));
    assert!(!proj
        .exposed_peers
        .contains(&format!("{X}Here_cannot_observe")));

    // 2. visible_triples 正负控断言
    let vis_has_subj = |s: &str| {
        proj.visible_triples
            .iter()
            .any(|t| matches!(&t.s, JsonTerm::Iri { value } if value == s))
    };
    let vis_json = serde_json::to_string(&proj.visible_triples).unwrap();
    assert!(vis_has_subj(&format!("{X}global_lore")));
    for (room, bare, urn_p, https_p, unk_p, pub_n, loc_n, deny_n, wt_only) in all_marks {
        assert_eq!(vis_has_subj(&bare), room == "Here", "room={room} bare");
        assert!(!vis_has_subj(&urn_p), "room={room} urn_private leaked");
        assert!(!vis_has_subj(&https_p), "room={room} https_private leaked");
        assert!(!vis_has_subj(&unk_p), "room={room} unknown_tag leaked");
        assert!(vis_has_subj(&pub_n), "room={room} public missing");
        assert_eq!(vis_has_subj(&loc_n), room == "Here", "room={room} local");
        assert!(!vis_has_subj(&deny_n), "room={room} cannotObserve leaked");
        assert!(!vis_has_subj(&wt_only), "room={room} worldTruth leaked");
    }

    // 3. 宾语/嵌套 Term::Triple 与认知元谓词剥离
    assert!(!vis_json.contains("pointsTo"), "object leak: {vis_json}");
    assert!(
        !vis_json.contains("mentionsTriple"),
        "nested triple leak: {vis_json}"
    );
    assert!(
        !vis_json.contains("Code999"),
        "nested object leak: {vis_json}"
    );
    assert!(!vis_json.contains("cognition#visibility"));
    assert!(!vis_json.contains("cognition#cannotObserve"));
    assert!(!vis_json.contains("cognition#worldTruth"));
    assert!(!vis_json.contains(COG_VISIBILITY));
}

#[test]
fn t_final_05_cursor_delivery_both_cannot_observe_and_reifier_isolation() {
    use rena_lo_spi::{MetaBindings, RMETA_CURSOR};
    use rena_rdf::term::{Literal, NamedNode, Quad, Term};
    use rena_rdf::triple_term::TripleTerm;
    use rena_world_epistemic::project_lo_epistemic_view_at_cursor;
    use rena_world_spi::{COG_CANNOT_OBSERVE, COG_VISIBLE_TO, RDF_REIFIES};
    use std::sync::Arc;

    const NS: &str = "https://example.org/w35b_unit#";
    const HTTPS_VISIBLE_TO: &str = "https://rena.xingdongweitu.com/ns/cognition#visibleTo";

    let iri = |local: &str| format!("{NS}{local}");
    let term = |local: &str| Term::NamedNode(NamedNode::new(iri(local)));
    let lit = |s: &str| {
        Term::Literal(Literal {
            lexical: s.to_string(),
            datatype: None,
            lang: None,
            dir: None,
        })
    };
    let q_t = |s: Term, p: &str, o: Term| Quad::triple(s, NamedNode::new(p), o);

    let mut bindings = MetaBindings::default();
    bindings.copresence_props.insert(iri("inRoom"));

    let t_deliv = TripleTerm::new(
        term("AwayDeliv"),
        NamedNode::new(iri("clue")),
        term("SecretNote"),
    );
    let t_deliv_https = TripleTerm::new(
        term("AwayDelivHttps"),
        NamedNode::new(iri("clue")),
        term("SecretHttpsNote"),
    );
    let t_future = TripleTerm::new(
        term("AwayFuture"),
        NamedNode::new(iri("clue")),
        term("FutureNote"),
    );
    let t_denied = TripleTerm::new(
        term("AwayDenied"),
        NamedNode::new(iri("clue")),
        term("DeniedNote"),
    );
    let t_other = TripleTerm::new(
        term("OnlyOther"),
        NamedNode::new(iri("clue")),
        term("OtherNote"),
    );
    let t_here_reify =
        TripleTerm::new(term("HereAlly"), NamedNode::new(iri("plan")), lit("assist"));
    let t_away_reify = TripleTerm::new(term("AwaySpy"), NamedNode::new(iri("plan")), lit("ambush"));

    let quads = vec![
        q_t(term("Viewer"), &iri("inRoom"), term("RoomA")),
        q_t(term("HereAlly"), &iri("inRoom"), term("RoomA")),
        q_t(term("HereAlly"), &iri("plan"), lit("assist")),
        q_t(
            Term::BlankNode("r_here".into()),
            RDF_REIFIES,
            Term::Triple(Arc::new(t_here_reify)),
        ),
        q_t(Term::BlankNode("r_here".into()), RMETA_CURSOR, lit("4")),
        q_t(term("AwaySpy"), &iri("inRoom"), term("RoomB")),
        q_t(term("AwaySpy"), &iri("plan"), lit("ambush")),
        q_t(
            Term::BlankNode("r_away".into()),
            RDF_REIFIES,
            Term::Triple(Arc::new(t_away_reify.clone())),
        ),
        q_t(Term::BlankNode("r_away".into()), RMETA_CURSOR, lit("4")),
        q_t(
            term("HereAlly"),
            &iri("heard"),
            Term::Triple(Arc::new(t_away_reify)),
        ),
        // 无 explicit visibility "private" 的三元组级可见性与游标门控（须 Fail-Closed）
        q_t(term("AwayDeliv"), &iri("clue"), term("SecretNote")),
        q_t(
            Term::BlankNode("d_ok".into()),
            RDF_REIFIES,
            Term::Triple(Arc::new(t_deliv)),
        ),
        q_t(
            Term::BlankNode("d_ok".into()),
            COG_VISIBLE_TO,
            term("Viewer"),
        ),
        q_t(Term::BlankNode("d_ok".into()), RMETA_CURSOR, lit("6")),
        q_t(
            term("AwayDelivHttps"),
            &iri("clue"),
            term("SecretHttpsNote"),
        ),
        q_t(
            Term::BlankNode("d_https".into()),
            RDF_REIFIES,
            Term::Triple(Arc::new(t_deliv_https)),
        ),
        q_t(
            Term::BlankNode("d_https".into()),
            HTTPS_VISIBLE_TO,
            term("Viewer"),
        ),
        q_t(Term::BlankNode("d_https".into()), RMETA_CURSOR, lit("6")),
        q_t(term("AwayFuture"), &iri("clue"), term("FutureNote")),
        q_t(
            Term::BlankNode("d_fut".into()),
            RDF_REIFIES,
            Term::Triple(Arc::new(t_future)),
        ),
        q_t(
            Term::BlankNode("d_fut".into()),
            COG_VISIBLE_TO,
            term("Viewer"),
        ),
        q_t(Term::BlankNode("d_fut".into()), RMETA_CURSOR, lit("9")),
        q_t(term("AwayDenied"), &iri("clue"), term("DeniedNote")),
        q_t(
            Term::BlankNode("d_den".into()),
            RDF_REIFIES,
            Term::Triple(Arc::new(t_denied)),
        ),
        q_t(
            Term::BlankNode("d_den".into()),
            COG_VISIBLE_TO,
            term("Viewer"),
        ),
        q_t(Term::BlankNode("d_den".into()), RMETA_CURSOR, lit("5")),
        // 反向 cannotObserve：actor cog:cannotObserve target
        q_t(term("Viewer"), COG_CANNOT_OBSERVE, term("AwayDenied")),
        q_t(term("OnlyOther"), &iri("clue"), term("OtherNote")),
        q_t(
            Term::BlankNode("d_oth".into()),
            RDF_REIFIES,
            Term::Triple(Arc::new(t_other)),
        ),
        q_t(
            Term::BlankNode("d_oth".into()),
            COG_VISIBLE_TO,
            term("OtherActor"),
        ),
        // 主体级无 visibility 的 visibleTo 仅给 OtherActor，且通过宾语引用测试防泄
        q_t(term("SubjOther"), &iri("note"), lit("for_other_only")),
        q_t(term("SubjOther"), COG_VISIBLE_TO, term("OtherActor")),
        q_t(term("HereAlly"), &iri("knowsSubj"), term("SubjOther")),
    ];

    let p_cur6 = project_lo_epistemic_view_at_cursor(
        &quads,
        &bindings,
        &iri("Viewer"),
        false,
        Some(6),
        None,
    )
    .unwrap();
    let j6 = serde_json::to_string(&p_cur6.visible_triples).unwrap();
    assert!(
        j6.contains("SecretNote"),
        "cursor 6 must deliver AwayDeliv: {j6}"
    );
    assert!(
        j6.contains("SecretHttpsNote"),
        "cursor 6 must deliver https#visibleTo: {j6}"
    );
    assert!(
        j6.contains("assist") && j6.contains("r_here"),
        "colocated reifier must remain: {j6}"
    );
    assert!(
        !j6.contains("FutureNote"),
        "cursor 9 must not leak at cursor 6: {j6}"
    );
    assert!(
        !j6.contains("DeniedNote"),
        "reverse cannotObserve must block delivered triple: {j6}"
    );
    assert!(
        !j6.contains("OtherNote"),
        "other-only visibleTo triple must not leak: {j6}"
    );
    assert!(
        !j6.contains("for_other_only") && !j6.contains("knowsSubj"),
        "other-only subject/object leaked: {j6}"
    );
    assert!(
        !j6.contains("ambush")
            && !j6.contains("AwaySpy")
            && !j6.contains("r_away")
            && !j6.contains("heard"),
        "away timestamp reifier/nested triple leaked: {j6}"
    );

    let p_none =
        project_lo_epistemic_view_at_cursor(&quads, &bindings, &iri("Viewer"), false, None, None)
            .unwrap();
    let j_none = serde_json::to_string(&p_none.visible_triples).unwrap();
    assert!(
        !j_none.contains("SecretNote"),
        "cursor-gated delivery must require query_cursor: {j_none}"
    );
    assert!(!j_none.contains("SecretHttpsNote"));
    assert!(!j_none.contains("FutureNote"));
    assert!(!j_none.contains("DeniedNote"));
    assert!(!j_none.contains("OtherNote"));

    let p_cur9 = project_lo_epistemic_view_at_cursor(
        &quads,
        &bindings,
        &iri("Viewer"),
        false,
        Some(9),
        None,
    )
    .unwrap();
    let j9 = serde_json::to_string(&p_cur9.visible_triples).unwrap();
    assert!(j9.contains("SecretNote") && j9.contains("SecretHttpsNote"));
    assert!(
        j9.contains("FutureNote"),
        "cursor 9 must unlock cursor-9 delivery: {j9}"
    );
    assert!(!j9.contains("DeniedNote"));
    assert!(!j9.contains("OtherNote"));
}

#[test]
fn test_retracted_belief_valid_until_expires_at_or_after_cursor() {
    use rena_lo_spi::{MetaBindings, RMETA_VALID_FROM, RMETA_VALID_UNTIL};
    use rena_rdf::term::{Literal, NamedNode, Quad, Term};
    use rena_rdf::triple_term::TripleTerm;
    use rena_world_epistemic::project_lo_epistemic_view_at_cursor;
    use rena_world_spi::{RDF_REIFIES, RDF_TYPE};
    use std::sync::Arc;

    let int_lit = |v: u64| {
        Term::Literal(Literal {
            lexical: v.to_string(),
            datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
            lang: None,
            dir: None,
        })
    };
    let old_tt = TripleTerm::new(
        iri(&format!("{X}sword")),
        pred(&format!("{X}owner")),
        iri(&format!("{X}alice")),
    );
    let old_jt = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: format!("{X}sword"),
        },
        p: format!("{X}owner"),
        o: JsonTerm::Iri {
            value: format!("{X}alice"),
        },
    };
    let quads = vec![
        Quad::triple(
            iri(&format!("{X}alice")),
            pred(RDF_TYPE),
            iri(RMETA_PERSPECTIVE),
        ),
        // Historical retracted belief valid over [1, 5)
        Quad::triple(
            iri(&format!("{X}b_hist")),
            pred(RDF_TYPE),
            iri(RMETA_BELIEF),
        ),
        Quad::triple(
            iri(&format!("{X}b_hist")),
            pred(RDF_REIFIES),
            Term::Triple(Arc::new(old_tt.clone())),
        ),
        Quad::triple(
            iri(&format!("{X}b_hist")),
            pred(RMETA_HOLDER),
            iri(&format!("{X}alice")),
        ),
        Quad::triple(
            iri(&format!("{X}b_hist")),
            pred(RMETA_TRUTH_VALUE),
            iri(RMETA_TRUE),
        ),
        Quad::triple(
            iri(&format!("{X}b_hist")),
            pred(RMETA_VALID_FROM),
            int_lit(1),
        ),
        Quad::triple(
            iri(&format!("{X}b_hist")),
            pred(RMETA_VALID_UNTIL),
            int_lit(5),
        ),
        // Replacement belief valid from cursor 5 onwards: Truth4::False
        Quad::triple(iri(&format!("{X}b_new")), pred(RDF_TYPE), iri(RMETA_BELIEF)),
        Quad::triple(
            iri(&format!("{X}b_new")),
            pred(RDF_REIFIES),
            Term::Triple(Arc::new(old_tt)),
        ),
        Quad::triple(
            iri(&format!("{X}b_new")),
            pred(RMETA_HOLDER),
            iri(&format!("{X}alice")),
        ),
        Quad::triple(
            iri(&format!("{X}b_new")),
            pred(RMETA_TRUTH_VALUE),
            iri(RMETA_FALSE),
        ),
        Quad::triple(
            iri(&format!("{X}b_new")),
            pred(RMETA_VALID_FROM),
            int_lit(5),
        ),
    ];

    let bindings = MetaBindings::default();
    let p0 = project_lo_epistemic_view_at_cursor(
        &quads,
        &bindings,
        &format!("{X}alice"),
        false,
        Some(0),
        None,
    )
    .unwrap();
    assert_eq!(
        p0.belief_truths.get(&old_jt),
        None,
        "validFrom=1 belief must not activate at cursor=0"
    );

    let p3 = project_lo_epistemic_view_at_cursor(
        &quads,
        &bindings,
        &format!("{X}alice"),
        false,
        Some(3),
        None,
    )
    .unwrap();
    assert_eq!(
        p3.belief_truths.get(&old_jt),
        Some(&Truth4::True),
        "belief valid in [1, 5) must be True at cursor=3"
    );

    for expired_cur in [5u64, 6u64] {
        let px = project_lo_epistemic_view_at_cursor(
            &quads,
            &bindings,
            &format!("{X}alice"),
            false,
            Some(expired_cur),
            None,
        )
        .unwrap();
        assert_eq!(
            px.belief_truths.get(&old_jt),
            Some(&Truth4::False),
            "at cursor={expired_cur}, expired True belief [1,5) must not produce True or Conflict"
        );
    }
}

#[test]
fn test_exposure_edge_gated_by_reifier_cursor() {
    use rena_lo_spi::{MetaBindings, RMETA_CHANNEL, RMETA_CURSOR};
    use rena_rdf::term::{Literal, NamedNode, Quad, Term};
    use rena_rdf::triple_term::TripleTerm;
    use rena_world_epistemic::project_lo_epistemic_view_at_cursor;
    use rena_world_spi::{RDF_REIFIES, RDF_TYPE};
    use std::sync::Arc;

    let mut bindings = MetaBindings::default();
    bindings
        .perspective_classes
        .insert(RMETA_PERSPECTIVE.into());
    bindings.copresence_props.insert(RMETA_CO_PRESENCE.into());
    bindings.channel_props.insert(RMETA_CHANNEL.into());
    bindings.copresence_props.insert(format!("{X}sameHall"));
    bindings.channel_props.insert(format!("{X}letterTo"));

    let int_lit = |v: u64| {
        Term::Literal(Literal {
            lexical: v.to_string(),
            datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
            lang: None,
            dir: None,
        })
    };

    let t_room = TripleTerm::new(
        iri(&format!("{X}bob")),
        pred(&format!("{X}sameHall")),
        iri(&format!("{X}hall")),
    );
    let t_chan = TripleTerm::new(
        iri(&format!("{X}alice")),
        pred(&format!("{X}letterTo")),
        iri(&format!("{X}carol")),
    );
    let quads = vec![
        Quad::triple(
            iri(&format!("{X}alice")),
            pred(RDF_TYPE),
            iri(RMETA_PERSPECTIVE),
        ),
        Quad::triple(
            iri(&format!("{X}bob")),
            pred(RDF_TYPE),
            iri(RMETA_PERSPECTIVE),
        ),
        Quad::triple(
            iri(&format!("{X}carol")),
            pred(RDF_TYPE),
            iri(RMETA_PERSPECTIVE),
        ),
        Quad::triple(
            iri(&format!("{X}alice")),
            pred(&format!("{X}sameHall")),
            iri(&format!("{X}hall")),
        ),
        Quad::triple(
            iri(&format!("{X}bob")),
            pred(&format!("{X}sameHall")),
            iri(&format!("{X}hall")),
        ),
        Quad::triple(
            Term::BlankNode("re_room".into()),
            pred(RDF_REIFIES),
            Term::Triple(Arc::new(t_room)),
        ),
        Quad::triple(
            Term::BlankNode("re_room".into()),
            pred(RMETA_CURSOR),
            int_lit(10),
        ),
        Quad::triple(
            iri(&format!("{X}alice")),
            pred(&format!("{X}letterTo")),
            iri(&format!("{X}carol")),
        ),
        Quad::triple(
            Term::BlankNode("re_chan".into()),
            pred(RDF_REIFIES),
            Term::Triple(Arc::new(t_chan)),
        ),
        Quad::triple(
            Term::BlankNode("re_chan".into()),
            pred(RMETA_CURSOR),
            int_lit(10),
        ),
    ];

    let early = project_lo_epistemic_view_at_cursor(
        &quads,
        &bindings,
        &format!("{X}alice"),
        false,
        Some(5),
        None,
    )
    .unwrap();
    assert!(
        !early.exposed_peers.contains(&format!("{X}bob"))
            && !early.exposed_peers.contains(&format!("{X}carol")),
        "future exposure edge (cursor=10) leaked at query_cursor=5: {:?}",
        early.exposed_peers
    );

    let on_time = project_lo_epistemic_view_at_cursor(
        &quads,
        &bindings,
        &format!("{X}alice"),
        false,
        Some(10),
        None,
    )
    .unwrap();
    assert!(on_time.exposed_peers.contains(&format!("{X}bob")));
    assert!(on_time.exposed_peers.contains(&format!("{X}carol")));
}

#[test]
fn op1_world_truth_false_excludes_undeleted_asserted_quad_while_preserving_holder_true() {
    let mut bindings = MetaBindings::default();
    bindings
        .perspective_classes
        .insert(RMETA_PERSPECTIVE.into());
    let plain_lit = |v: &str| {
        Term::Literal(Literal {
            lexical: v.to_string(),
            datatype: None,
            lang: None,
            dir: None,
        })
    };

    let false_tt = TripleTerm::new(
        iri(&format!("{X}Vault")),
        pred(&format!("{X}state")),
        plain_lit("open"),
    );
    let direct_false_tt = TripleTerm::new(
        iri(&format!("{X}Door")),
        pred(&format!("{X}locked")),
        plain_lit("true"),
    );
    let quads = vec![
        Quad::triple(
            iri(&format!("{X}alice")),
            pred(RDF_TYPE),
            iri(RMETA_PERSPECTIVE),
        ),
        Quad::triple(
            iri(&format!("{X}Vault")),
            pred(&format!("{X}state")),
            plain_lit("open"),
        ),
        Quad::triple(
            iri(&format!("{X}Vault")),
            pred(&format!("{X}seal")),
            plain_lit("intact"),
        ),
        Quad::triple(
            Term::BlankNode("wt_vault".into()),
            pred(RDF_REIFIES),
            Term::Triple(Arc::new(false_tt.clone())),
        ),
        Quad::triple(
            Term::BlankNode("wt_vault".into()),
            pred(RMETA_WORLD_TRUTH),
            iri(RMETA_FALSE),
        ),
        Quad::triple(
            iri(&format!("{X}Door")),
            pred(&format!("{X}locked")),
            plain_lit("true"),
        ),
        Quad::triple(
            Term::Triple(Arc::new(direct_false_tt.clone())),
            pred(RMETA_WORLD_TRUTH),
            iri(RMETA_FALSE),
        ),
        Quad::triple(
            iri(&format!("{X}b_alice_false")),
            pred(RDF_TYPE),
            iri(RMETA_BELIEF),
        ),
        Quad::triple(
            iri(&format!("{X}b_alice_false")),
            pred(RDF_REIFIES),
            Term::Triple(Arc::new(false_tt)),
        ),
        Quad::triple(
            iri(&format!("{X}b_alice_false")),
            pred(RMETA_HOLDER),
            iri(&format!("{X}alice")),
        ),
        Quad::triple(
            iri(&format!("{X}b_alice_false")),
            pred(RMETA_TRUTH_VALUE),
            iri(RMETA_TRUE),
        ),
    ];

    let vault_jt = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: format!("{X}Vault"),
        },
        p: format!("{X}state"),
        o: JsonTerm::Literal {
            lexical: "open".into(),
            datatype: None,
            lang: None,
            dir: None,
        },
    };
    let seal_jt = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: format!("{X}Vault"),
        },
        p: format!("{X}seal"),
        o: JsonTerm::Literal {
            lexical: "intact".into(),
            datatype: None,
            lang: None,
            dir: None,
        },
    };
    let door_jt = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: format!("{X}Door"),
        },
        p: format!("{X}locked"),
        o: JsonTerm::Literal {
            lexical: "true".into(),
            datatype: None,
            lang: None,
            dir: None,
        },
    };

    let proj_alice =
        project_lo_epistemic_view(&quads, &bindings, &format!("{X}alice"), false, None).unwrap();
    assert!(
        !proj_alice.visible_triples.contains(&vault_jt),
        "worldTruth=False undeleted quad leaked to alice: {:?}",
        proj_alice.visible_triples
    );
    assert!(
        !proj_alice.visible_triples.contains(&door_jt),
        "direct TripleTerm worldTruth=False undeleted quad leaked to alice: {:?}",
        proj_alice.visible_triples
    );
    assert!(proj_alice.visible_triples.contains(&seal_jt));

    let proj_vault =
        project_lo_epistemic_view(&quads, &bindings, &format!("{X}Vault"), false, None).unwrap();
    assert!(
        !proj_vault.visible_triples.contains(&vault_jt),
        "worldTruth=False undeleted quad leaked to self Vault: {:?}",
        proj_vault.visible_triples
    );
    assert!(proj_vault.visible_triples.contains(&seal_jt));

    let proj_alice_gaps =
        project_lo_epistemic_view(&quads, &bindings, &format!("{X}alice"), true, None).unwrap();
    assert!(proj_alice_gaps.gaps.iter().any(|g| {
        g.kind == EpistemicGapKind::WorldFalseHolderTrue
            && g.triple == vault_jt
            && g.world_truth == Truth4::False
            && g.perspective_truth == Truth4::True
    }));
}

fn uint_lit(v: u64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
        lang: None,
        dir: None,
    })
}

#[test]
fn op1_belief_cursor_lower_bound_exposure_window_and_conflict_retraction_hold() {
    let mut bindings = MetaBindings::default();
    bindings
        .perspective_classes
        .insert(RMETA_PERSPECTIVE.into());
    bindings.copresence_props.insert(format!("{X}inRoom"));

    let exposed_tt = Term::Triple(Arc::new(TripleTerm::new(
        iri(&format!("{X}bob")),
        pred(&format!("{X}holdsKey")),
        iri(&format!("{X}VaultKey")),
    )));
    let retracted_tt = Term::Triple(Arc::new(TripleTerm::new(
        iri(&format!("{X}Duke")),
        pred(&format!("{X}alliedWith")),
        iri(&format!("{X}Crown")),
    )));
    let edge_alice_tt = Term::Triple(Arc::new(TripleTerm::new(
        iri(&format!("{X}alice")),
        pred(&format!("{X}inRoom")),
        iri(&format!("{X}Study")),
    )));
    let edge_bob_tt = Term::Triple(Arc::new(TripleTerm::new(
        iri(&format!("{X}bob")),
        pred(&format!("{X}inRoom")),
        iri(&format!("{X}Study")),
    )));

    let quads = vec![
        Quad::triple(
            iri(&format!("{X}alice")),
            pred(RDF_TYPE),
            iri(RMETA_PERSPECTIVE),
        ),
        Quad::triple(
            iri(&format!("{X}bob")),
            pred(RDF_TYPE),
            iri(RMETA_PERSPECTIVE),
        ),
        Quad::triple(
            iri(&format!("{X}alice")),
            pred(&format!("{X}inRoom")),
            iri(&format!("{X}Study")),
        ),
        Quad::triple(
            iri(&format!("{X}bob")),
            pred(&format!("{X}inRoom")),
            iri(&format!("{X}Study")),
        ),
        Quad::triple(
            iri(&format!("{X}exp_a")),
            pred(RDF_REIFIES),
            Term::Triple(match &edge_alice_tt {
                Term::Triple(t) => Arc::clone(t),
                _ => unreachable!(),
            }),
        ),
        Quad::triple(
            iri(&format!("{X}exp_a")),
            pred(RMETA_VALID_FROM),
            uint_lit(2),
        ),
        Quad::triple(
            iri(&format!("{X}exp_a")),
            pred(RMETA_VALID_UNTIL),
            uint_lit(5),
        ),
        Quad::triple(
            iri(&format!("{X}exp_b")),
            pred(RDF_REIFIES),
            Term::Triple(match &edge_bob_tt {
                Term::Triple(t) => Arc::clone(t),
                _ => unreachable!(),
            }),
        ),
        Quad::triple(
            iri(&format!("{X}exp_b")),
            pred(RMETA_VALID_FROM),
            uint_lit(2),
        ),
        Quad::triple(
            iri(&format!("{X}exp_b")),
            pred(RMETA_VALID_UNTIL),
            uint_lit(5),
        ),
        Quad::triple(
            iri(&format!("{X}bob")),
            pred(&format!("{X}holdsKey")),
            iri(&format!("{X}VaultKey")),
        ),
        Quad::triple(
            iri(&format!("{X}exp_fact")),
            pred(RDF_REIFIES),
            exposed_tt.clone(),
        ),
        Quad::triple(
            iri(&format!("{X}exp_fact")),
            pred(COG_VISIBILITY),
            plain_lit("exposed"),
        ),
        Quad::triple(iri(&format!("{X}b_win")), pred(RDF_TYPE), iri(RMETA_BELIEF)),
        Quad::triple(
            iri(&format!("{X}b_win")),
            pred(RDF_REIFIES),
            retracted_tt.clone(),
        ),
        Quad::triple(
            iri(&format!("{X}b_win")),
            pred(RMETA_HOLDER),
            iri(&format!("{X}alice")),
        ),
        Quad::triple(
            iri(&format!("{X}b_win")),
            pred(RMETA_TRUTH_VALUE),
            iri(RMETA_TRUE),
        ),
        Quad::triple(iri(&format!("{X}b_win")), pred(RMETA_CURSOR), uint_lit(5)),
        Quad::triple(
            iri(&format!("{X}b_win")),
            pred(RMETA_VALID_UNTIL),
            uint_lit(10),
        ),
        Quad::triple(
            iri(&format!("{X}Duke")),
            pred(&format!("{X}seal")),
            iri(&format!("{X}Wax")),
        ),
        Quad::triple(iri(&format!("{X}b_c1")), pred(RDF_TYPE), iri(RMETA_BELIEF)),
        Quad::triple(
            iri(&format!("{X}b_c1")),
            pred(RDF_REIFIES),
            Term::Triple(Arc::new(TripleTerm::new(
                iri(&format!("{X}Duke")),
                pred(&format!("{X}seal")),
                iri(&format!("{X}Wax")),
            ))),
        ),
        Quad::triple(
            iri(&format!("{X}b_c1")),
            pred(RMETA_HOLDER),
            iri(&format!("{X}alice")),
        ),
        Quad::triple(
            iri(&format!("{X}b_c1")),
            pred(RMETA_TRUTH_VALUE),
            iri(RMETA_TRUE),
        ),
        Quad::triple(iri(&format!("{X}b_c2")), pred(RDF_TYPE), iri(RMETA_BELIEF)),
        Quad::triple(
            iri(&format!("{X}b_c2")),
            pred(RDF_REIFIES),
            Term::Triple(Arc::new(TripleTerm::new(
                iri(&format!("{X}Duke")),
                pred(&format!("{X}seal")),
                iri(&format!("{X}Wax")),
            ))),
        ),
        Quad::triple(
            iri(&format!("{X}b_c2")),
            pred(RMETA_HOLDER),
            iri(&format!("{X}alice")),
        ),
        Quad::triple(
            iri(&format!("{X}b_c2")),
            pred(RMETA_TRUTH_VALUE),
            iri(RMETA_FALSE),
        ),
        Quad::triple(
            iri(&format!("{X}Duke")),
            pred(&format!("{X}alliedWith")),
            iri(&format!("{X}Crown")),
        ),
        Quad::triple(
            iri(&format!("{X}wt_t")),
            pred(RDF_REIFIES),
            retracted_tt.clone(),
        ),
        Quad::triple(
            iri(&format!("{X}wt_t")),
            pred(RMETA_WORLD_TRUTH),
            iri(RMETA_TRUE),
        ),
        Quad::triple(
            iri(&format!("{X}wt_f")),
            pred(RDF_REIFIES),
            retracted_tt.clone(),
        ),
        Quad::triple(
            iri(&format!("{X}wt_f")),
            pred(RMETA_WORLD_TRUTH),
            iri(RMETA_FALSE),
        ),
        Quad::triple(
            iri(&format!("{X}deliv")),
            pred(RDF_REIFIES),
            retracted_tt.clone(),
        ),
        Quad::triple(
            iri(&format!("{X}deliv")),
            pred(COG_VISIBLE_TO),
            iri(&format!("{X}alice")),
        ),
        Quad::triple(iri(&format!("{X}meta_re")), pred(RDF_REIFIES), retracted_tt),
        Quad::triple(
            iri(&format!("{X}meta_re")),
            pred(&format!("{X}note")),
            plain_lit("memo"),
        ),
    ];

    let alice = format!("{X}alice");
    let hold_jt = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: format!("{X}bob"),
        },
        p: format!("{X}holdsKey"),
        o: JsonTerm::Iri {
            value: format!("{X}VaultKey"),
        },
    };
    let ally_jt = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: format!("{X}Duke"),
        },
        p: format!("{X}alliedWith"),
        o: JsonTerm::Iri {
            value: format!("{X}Crown"),
        },
    };

    let p3 = project_lo_epistemic_view_at_cursor(&quads, &bindings, &alice, false, Some(3), None)
        .unwrap();
    assert!(p3.visible_triples.contains(&hold_jt));
    assert!(
        !p3.belief_truths.contains_key(&ally_jt),
        "b_win with cursor=5 must not fire at cursor=3"
    );

    let p6 = project_lo_epistemic_view_at_cursor(&quads, &bindings, &alice, true, Some(6), None)
        .unwrap();
    assert!(
        !p6.visible_triples.contains(&hold_jt),
        "exposure validUntil=5 must expire by cursor=6"
    );
    assert_eq!(p6.belief_truths.get(&ally_jt), Some(&Truth4::True));
    assert!(
        !p6.visible_triples.contains(&ally_jt),
        "Conflict worldTruth ground & delivered triple must be blocked"
    );
    assert!(
        !p6.visible_triples.iter().any(|t| t.p == format!("{X}note")),
        "metadata reifier on Conflict triple must be hidden"
    );
    assert!(p6
        .gaps
        .iter()
        .any(|g| g.kind == EpistemicGapKind::WorldFalseHolderTrue
            && g.triple == ally_jt
            && g.world_truth == Truth4::Conflict));

    let eff = materialize_scoped_effective_quads(&quads, &p6);
    assert!(!eff.iter().any(|q| q.p.0 == format!("{X}seal")));

    let p10 = project_lo_epistemic_view_at_cursor(&quads, &bindings, &alice, false, Some(10), None)
        .unwrap();
    assert!(!p10.belief_truths.contains_key(&ally_jt));
}

#[test]
fn op1_implicit_canonical_world_truth_honors_owa_explicit_override_windows_and_exclusions() {
    let mut bindings = MetaBindings::default();
    bindings
        .perspective_classes
        .insert(RMETA_PERSPECTIVE.into());
    bindings
        .perspective_classes
        .insert(format!("{X}Cultivator"));

    let hero = format!("{X}hero");
    let rival = format!("{X}rival");
    let vault = format!("{X}vault");
    let open_node = format!("{X}open_slot_1");
    let sys_node = "urn:rena:sys:internal_tag";

    let canonical_tt = TripleTerm::new(
        iri(&hero),
        pred(&format!("{X}holds")),
        iri(&format!("{X}jade")),
    );
    let canonical_jt = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: hero.clone(),
        },
        p: format!("{X}holds"),
        o: JsonTerm::Iri {
            value: format!("{X}jade"),
        },
    };
    let explicit_false_tt =
        TripleTerm::new(iri(&vault), pred(&format!("{X}state")), plain_lit("open"));
    let explicit_false_jt = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: vault.clone(),
        },
        p: format!("{X}state"),
        o: JsonTerm::Literal {
            lexical: "open".into(),
            datatype: None,
            lang: None,
            dir: None,
        },
    };
    let explicit_unknown_tt = TripleTerm::new(
        iri(&hero),
        pred(&format!("{X}hides")),
        iri(&format!("{X}scroll")),
    );
    let explicit_unknown_jt = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: hero.clone(),
        },
        p: format!("{X}hides"),
        o: JsonTerm::Iri {
            value: format!("{X}scroll"),
        },
    };
    let absent_fake_tt = TripleTerm::new(
        iri(&hero),
        pred(&format!("{X}holds")),
        iri(&format!("{X}fake_jade")),
    );
    let absent_fake_jt = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: hero.clone(),
        },
        p: format!("{X}holds"),
        o: JsonTerm::Iri {
            value: format!("{X}fake_jade"),
        },
    };
    let windowed_tt = TripleTerm::new(
        iri(&hero),
        pred(&format!("{X}arrives")),
        iri(&format!("{X}peak")),
    );
    let windowed_jt = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: hero.clone(),
        },
        p: format!("{X}arrives"),
        o: JsonTerm::Iri {
            value: format!("{X}peak"),
        },
    };
    let director_tt = TripleTerm::new(
        iri(&open_node),
        pred(&format!("{X}target")),
        iri(&format!("{X}secret")),
    );
    let director_jt = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: open_node.clone(),
        },
        p: format!("{X}target"),
        o: JsonTerm::Iri {
            value: format!("{X}secret"),
        },
    };
    let sys_tt = TripleTerm::new(iri(sys_node), pred(&format!("{X}flag")), plain_lit("1"));
    let sys_jt = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: sys_node.into(),
        },
        p: format!("{X}flag"),
        o: JsonTerm::Literal {
            lexical: "1".into(),
            datatype: None,
            lang: None,
            dir: None,
        },
    };
    let quoted_only_tt = TripleTerm::new(
        iri(&hero),
        pred(&format!("{X}whispers")),
        iri(&format!("{X}rumor")),
    );
    let quoted_only_jt = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: hero.clone(),
        },
        p: format!("{X}whispers"),
        o: JsonTerm::Iri {
            value: format!("{X}rumor"),
        },
    };
    let triple_subj_tt = TripleTerm::new(
        Term::Triple(Arc::new(canonical_tt.clone())),
        pred(&format!("{X}note")),
        plain_lit("memo"),
    );
    let private_tt = TripleTerm::new(
        iri(&vault),
        pred(&format!("{X}secretCode")),
        plain_lit("xyz"),
    );
    let private_jt = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: vault.clone(),
        },
        p: format!("{X}secretCode"),
        o: JsonTerm::Literal {
            lexical: "xyz".into(),
            datatype: None,
            lang: None,
            dir: None,
        },
    };
    let b_node_tt = TripleTerm::new(iri(&format!("{X}b_canon")), pred(RMETA_HOLDER), iri(&rival));
    let b_node_jt = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: format!("{X}b_canon"),
        },
        p: RMETA_HOLDER.into(),
        o: JsonTerm::Iri {
            value: rival.clone(),
        },
    };
    let triple_subj_jt = JsonTripleTerm {
        s: JsonTerm::Triple {
            triple_term: Box::new(canonical_jt.clone()),
        },
        p: format!("{X}note"),
        o: JsonTerm::Literal {
            lexical: "memo".into(),
            datatype: None,
            lang: None,
            dir: None,
        },
    };

    let mut quads = vec![
        Quad::triple(iri(&hero), pred(RDF_TYPE), iri(&format!("{X}Cultivator"))),
        Quad::triple(iri(&rival), pred(RDF_TYPE), iri(&format!("{X}Cultivator"))),
        // T-OP1-01: 普通正典事实（无显式 rmeta:worldTruth）
        Quad::triple(
            iri(&hero),
            pred(&format!("{X}holds")),
            iri(&format!("{X}jade")),
        ),
        // T-OP1-02: 未删 quad + 显式 worldTruth=False
        Quad::triple(iri(&vault), pred(&format!("{X}state")), plain_lit("open")),
        Quad::triple(
            iri(&format!("{X}wt_vault_false")),
            pred(RDF_REIFIES),
            Term::Triple(Arc::new(explicit_false_tt.clone())),
        ),
        Quad::triple(
            iri(&format!("{X}wt_vault_false")),
            pred(RMETA_WORLD_TRUTH),
            iri(RMETA_FALSE),
        ),
        // T-OP1-03: 显式 worldTruth=Unknown
        Quad::triple(
            iri(&hero),
            pred(&format!("{X}hides")),
            iri(&format!("{X}scroll")),
        ),
        Quad::triple(
            Term::Triple(Arc::new(explicit_unknown_tt.clone())),
            pred(RMETA_WORLD_TRUTH),
            iri(RMETA_UNKNOWN),
        ),
        // T-OP1-04: 带时间窗 [5, 10) 的正典事实
        Quad::triple(
            iri(&hero),
            pred(&format!("{X}arrives")),
            iri(&format!("{X}peak")),
        ),
        Quad::triple(
            iri(&format!("{X}win_arrives")),
            pred(RDF_REIFIES),
            Term::Triple(Arc::new(windowed_tt.clone())),
        ),
        Quad::triple(
            iri(&format!("{X}win_arrives")),
            pred(RMETA_VALID_FROM),
            uint_lit(5),
        ),
        Quad::triple(
            iri(&format!("{X}win_arrives")),
            pred(RMETA_VALID_UNTIL),
            uint_lit(10),
        ),
        // T-OP1-05: 非正典来源（director node / sys quad / Term::Triple subject / 私密正典）
        Quad::triple(iri(&open_node), pred(RDF_TYPE), iri(RMETA_OPEN)),
        Quad::triple(
            iri(&open_node),
            pred(&format!("{X}target")),
            iri(&format!("{X}secret")),
        ),
        Quad::triple(iri(sys_node), pred(&format!("{X}flag")), plain_lit("1")),
        Quad::triple(
            Term::Triple(Arc::new(canonical_tt.clone())),
            pred(&format!("{X}note")),
            plain_lit("memo"),
        ),
        Quad::triple(
            iri(&vault),
            pred(&format!("{X}secretCode")),
            plain_lit("xyz"),
        ),
        Quad::triple(iri(&vault), pred(COG_VISIBILITY), plain_lit("private")),
    ];

    let add_belief = |qs: &mut Vec<Quad>, id: &str, tt: TripleTerm, tv: &str| {
        qs.push(Quad::triple(
            iri(&format!("{X}{id}")),
            pred(RDF_TYPE),
            iri(RMETA_BELIEF),
        ));
        qs.push(Quad::triple(
            iri(&format!("{X}{id}")),
            pred(RDF_REIFIES),
            Term::Triple(Arc::new(tt)),
        ));
        qs.push(Quad::triple(
            iri(&format!("{X}{id}")),
            pred(RMETA_HOLDER),
            iri(&rival),
        ));
        qs.push(Quad::triple(
            iri(&format!("{X}{id}")),
            pred(RMETA_TRUTH_VALUE),
            iri(tv),
        ));
    };

    add_belief(&mut quads, "b_canon", canonical_tt, RMETA_FALSE);
    add_belief(&mut quads, "b_exp_false", explicit_false_tt, RMETA_TRUE);
    add_belief(&mut quads, "b_exp_unk", explicit_unknown_tt, RMETA_FALSE);
    add_belief(&mut quads, "b_fake", absent_fake_tt, RMETA_TRUE);
    add_belief(&mut quads, "b_win", windowed_tt, RMETA_FALSE);
    add_belief(&mut quads, "b_dir", director_tt, RMETA_FALSE);
    add_belief(&mut quads, "b_sys", sys_tt, RMETA_FALSE);
    add_belief(&mut quads, "b_quoted", quoted_only_tt, RMETA_FALSE);
    add_belief(&mut quads, "b_belief_attr", b_node_tt, RMETA_FALSE);
    add_belief(&mut quads, "b_tt_subj", triple_subj_tt, RMETA_FALSE);
    add_belief(&mut quads, "b_priv", private_tt, RMETA_FALSE);

    let p4 = project_lo_epistemic_view_at_cursor(&quads, &bindings, &rival, true, Some(4), None)
        .unwrap();
    // T-OP1-01
    assert!(p4.gaps.iter().any(|g| {
        g.kind == EpistemicGapKind::WorldTrueHolderFalse
            && g.triple == canonical_jt
            && g.world_truth == Truth4::True
            && g.perspective_truth == Truth4::False
    }));
    // T-OP1-02: 显式 False 绝不被默认 True join 成 Conflict，且不进 visible_triples
    assert!(!p4.visible_triples.contains(&explicit_false_jt));
    assert!(p4.gaps.iter().any(|g| {
        g.kind == EpistemicGapKind::WorldFalseHolderTrue
            && g.triple == explicit_false_jt
            && g.world_truth == Truth4::False
            && g.perspective_truth == Truth4::True
    }));
    // T-OP1-03: 显式 Unknown 与 OWA 缺席伪三元组均不误产认知差
    assert!(!p4.gaps.iter().any(|g| g.triple == explicit_unknown_jt));
    assert!(!p4.gaps.iter().any(|g| g.triple == absent_fake_jt));
    // T-OP1-04: cursor=4 < validFrom=5 不触发
    assert!(!p4.gaps.iter().any(|g| g.triple == windowed_jt));
    // T-OP1-05: 非正典来源不触发；私密正典在全知视图下正常产 WorldTrueHolderFalse
    assert!(!p4.gaps.iter().any(|g| g.triple == director_jt));
    assert!(!p4.gaps.iter().any(|g| g.triple == sys_jt));
    assert!(!p4.gaps.iter().any(|g| g.triple == quoted_only_jt));
    assert!(!p4.gaps.iter().any(|g| g.triple == b_node_jt));
    assert!(!p4.gaps.iter().any(|g| g.triple == triple_subj_jt));
    assert!(p4.gaps.iter().any(|g| {
        g.kind == EpistemicGapKind::WorldTrueHolderFalse
            && g.triple == private_jt
            && g.world_truth == Truth4::True
            && g.perspective_truth == Truth4::False
    }));

    // T-OP1-04: 窗内 cursor=5 触发，过期 cursor=10 不触发
    let p5 = project_lo_epistemic_view_at_cursor(&quads, &bindings, &rival, true, Some(5), None)
        .unwrap();
    assert!(p5.gaps.iter().any(|g| {
        g.kind == EpistemicGapKind::WorldTrueHolderFalse
            && g.triple == windowed_jt
            && g.world_truth == Truth4::True
            && g.perspective_truth == Truth4::False
    }));
    let p10 = project_lo_epistemic_view_at_cursor(&quads, &bindings, &rival, true, Some(10), None)
        .unwrap();
    assert!(!p10.gaps.iter().any(|g| g.triple == windowed_jt));

    // T-OP1-05: 受限视角（include_world_gaps=false）零泄露
    let restricted =
        project_lo_epistemic_view_at_cursor(&quads, &bindings, &rival, false, Some(5), None)
            .unwrap();
    assert!(restricted.gaps.is_empty());
    assert!(!restricted.visible_triples.contains(&private_jt));
}

#[test]
fn lo_epistemic_graph_index_equivalence_matrix() {
    use rena_world_epistemic::LoEpistemicGraphIndex;

    let mut bindings = MetaBindings::default();
    bindings.copresence_props.insert(format!("{X}inRoom"));
    bindings.membership_props.insert(RMETA_MEMBERSHIP.into());
    let g_a = NamedNode::new(format!("{X}gA"));
    let g_b = NamedNode::new(format!("{X}gB"));
    let viewer = format!("{X}viewer");
    let peer = format!("{X}peer");
    let away = format!("{X}away");
    let pub_fact_tt = TripleTerm::new(
        iri(&peer),
        pred(&format!("{X}note")),
        plain_lit("shared_colocated"),
    );
    let retracted_tt = TripleTerm::new(
        iri(&peer),
        pred(&format!("{X}secret")),
        plain_lit("revoked_truth"),
    );
    let implicit_tt = TripleTerm::new(
        iri(&away),
        pred(&format!("{X}status")),
        plain_lit("active_canon"),
    );
    let base_quads = vec![
        Quad {
            g: Some(g_a.clone()),
            ..Quad::triple(
                iri(&viewer),
                pred(&format!("{X}inRoom")),
                iri(&format!("{X}Hall")),
            )
        },
        Quad {
            g: Some(g_b.clone()),
            ..Quad::triple(
                iri(&viewer),
                pred(&format!("{X}inRoom")),
                iri(&format!("{X}Hall")),
            )
        },
        Quad {
            g: Some(g_a.clone()),
            ..Quad::triple(
                iri(&peer),
                pred(&format!("{X}inRoom")),
                iri(&format!("{X}Hall")),
            )
        },
        Quad {
            g: Some(g_a.clone()),
            ..Quad::triple(
                iri(&peer),
                pred(&format!("{X}note")),
                plain_lit("shared_colocated"),
            )
        },
        Quad {
            g: Some(g_b.clone()),
            ..Quad::triple(
                iri(&peer),
                pred(&format!("{X}note")),
                plain_lit("shared_colocated"),
            )
        },
        // delivered_triples_for overlaps an already-visible triple to catch double-counting
        Quad::triple(
            Term::BlankNode("deliv_overlap".into()),
            pred(RDF_REIFIES),
            Term::Triple(Arc::new(pub_fact_tt)),
        ),
        Quad::triple(
            Term::BlankNode("deliv_overlap".into()),
            pred(COG_VISIBLE_TO),
            iri(&viewer),
        ),
        Quad::triple(
            Term::BlankNode("deliv_overlap".into()),
            pred(RMETA_CURSOR),
            plain_lit("3"),
        ),
        // Undeleted fact retracted via rmeta:worldTruth rmeta:False
        Quad::triple(
            iri(&peer),
            pred(&format!("{X}secret")),
            plain_lit("revoked_truth"),
        ),
        Quad::triple(
            Term::Triple(Arc::new(retracted_tt.clone())),
            pred(RMETA_WORLD_TRUTH),
            iri(RMETA_FALSE),
        ),
        // Implicit canonical worldTruth vs Belief(False)
        Quad::triple(
            iri(&away),
            pred(&format!("{X}status")),
            plain_lit("active_canon"),
        ),
        Quad::triple(iri(&format!("{X}b_imp")), pred(RDF_TYPE), iri(RMETA_BELIEF)),
        Quad::triple(
            iri(&format!("{X}b_imp")),
            pred(RDF_REIFIES),
            Term::Triple(Arc::new(implicit_tt)),
        ),
        Quad::triple(iri(&format!("{X}b_imp")), pred(RMETA_HOLDER), iri(&viewer)),
        Quad::triple(
            iri(&format!("{X}b_imp")),
            pred(RMETA_TRUTH_VALUE),
            iri(RMETA_FALSE),
        ),
        // Explicit worldTruth=False vs Belief(True) -> ActiveDeception
        Quad::triple(iri(&format!("{X}b_ret")), pred(RDF_TYPE), iri(RMETA_BELIEF)),
        Quad::triple(
            iri(&format!("{X}b_ret")),
            pred(RDF_REIFIES),
            Term::Triple(Arc::new(retracted_tt)),
        ),
        Quad::triple(iri(&format!("{X}b_ret")), pred(RMETA_HOLDER), iri(&viewer)),
        Quad::triple(
            iri(&format!("{X}b_ret")),
            pred(RMETA_TRUTH_VALUE),
            iri(RMETA_TRUE),
        ),
        // Unbridgeable hub
        Quad::triple(
            iri(&format!("{X}pub_sq")),
            pred(RMETA_BRIDGEABLE),
            plain_lit("false"),
        ),
        Quad::triple(
            iri(&viewer),
            pred(&format!("{X}inRoom")),
            iri(&format!("{X}pub_sq")),
        ),
        Quad::triple(
            iri(&away),
            pred(&format!("{X}inRoom")),
            iri(&format!("{X}pub_sq")),
        ),
    ];
    let mut quads = base_quads;
    // Two over-cap hubs inserted in reverse order to assert deterministic sorting
    for hub in [format!("{X}hub_z"), format!("{X}hub_a")] {
        quads.push(Quad::triple(
            iri(&viewer),
            pred(RMETA_MEMBERSHIP),
            iri(&hub),
        ));
        for i in 0..40 {
            quads.push(Quad::triple(
                iri(&format!("{X}m_{hub}_{i}")),
                pred(RMETA_MEMBERSHIP),
                iri(&hub),
            ));
        }
    }

    let idx = LoEpistemicGraphIndex::build(&quads, &bindings, Some(5), None).unwrap();
    let full = idx
        .project_perspective(&quads, &viewer, true, true, None)
        .unwrap();
    let count_only = idx
        .project_perspective(&quads, &viewer, true, false, None)
        .unwrap();
    let scoped = idx
        .project_perspective(&quads, &viewer, false, true, None)
        .unwrap();
    let via_entry =
        project_lo_epistemic_view_at_cursor(&quads, &bindings, &viewer, true, Some(5), None)
            .unwrap();

    assert_eq!(full, via_entry);
    assert_eq!(
        full.stage_output.visible_triple_count,
        count_only.stage_output.visible_triple_count
    );
    assert!(count_only.visible_triples.is_empty());
    assert_eq!(full.exposed_peers, count_only.exposed_peers);
    assert!(full.exposed_peers.contains(&peer) && !full.exposed_peers.contains(&away));
    assert_eq!(full.stage_output.exposure_fanout_capped.len(), 2);
    assert!(
        full.stage_output.exposure_fanout_capped[0].hub_iri
            < full.stage_output.exposure_fanout_capped[1].hub_iri
    );
    assert!(scoped.gaps.is_empty());
    assert!(full
        .gaps
        .iter()
        .any(|g| g.kind == EpistemicGapKind::WorldTrueHolderFalse));
    assert!(full
        .gaps
        .iter()
        .any(|g| g.kind == EpistemicGapKind::WorldFalseHolderTrue));
    assert!(!full
        .visible_triples
        .iter()
        .any(|t| t.p == format!("{X}secret")));

    // No triple-level policy path: count_only must equal collect_visible_triples=true
    let no_triple_quads: Vec<Quad> = quads
        .iter()
        .filter(|q| q.p.0 != COG_VISIBLE_TO && q.s != Term::BlankNode("deliv_overlap".into()))
        .cloned()
        .collect();
    let idx_nt = LoEpistemicGraphIndex::build(&no_triple_quads, &bindings, Some(5), None).unwrap();
    let nt_full = idx_nt
        .project_perspective(&no_triple_quads, &viewer, true, true, None)
        .unwrap();
    let nt_cnt = idx_nt
        .project_perspective(&no_triple_quads, &viewer, true, false, None)
        .unwrap();
    assert_eq!(
        nt_full.stage_output.visible_triple_count,
        nt_cnt.stage_output.visible_triple_count
    );
}
