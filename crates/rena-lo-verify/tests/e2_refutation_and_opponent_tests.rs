use rena_lo_verify::{
    compute_info_set_signature, evaluate_discrete_transitions, evaluate_due_scenario,
    max_uniform_deterministic_blocks, verify_opponent_witness, verify_refutation_frontier,
    ActionChoice, ActionParamSpec, AgentObservation, BudgetTrigger, CallerAuthContext,
    ChallengeHistory, CoverageObservationAxes, EpistemicVerdictStatus, FrozenChallengeHistorySet,
    L0SpanIndex, L0SpanRecord, NotificationMessage, OpponentStrategySpec, OpponentViolationCode,
    ParamDerivation, Pass2Budget, Pass2Channel, Pass2VerificationRequest, PathStatus, ProofPath,
    ScheduledEvent, ScheduledEventKind, SpanPolarityCue, StepEnvelopeBudget, StrategyAssumptionTag,
    TieBreakPolicy, TransitionEvalRequest, VerifyError,
};
use std::collections::{BTreeMap, BTreeSet};

fn auth_public_at(max_cursor: u64) -> CallerAuthContext {
    CallerAuthContext {
        caller_id: "verifier_host".to_string(),
        allowed_scopes: BTreeSet::from(["public".to_string()]),
        max_cursor,
    }
}

fn make_span(
    span_id: u64,
    cursor: u64,
    auth_scope: &str,
    text: &str,
    entity_keys: &[&str],
    event_tags: &[&str],
    polarity: SpanPolarityCue,
) -> L0SpanRecord {
    L0SpanRecord {
        span_id,
        source_id: format!("src_ch_{cursor:02}"),
        doc_version: "v1".to_string(),
        byte_start: (span_id - 1) * 100,
        byte_end: span_id * 100,
        chapter: cursor,
        cursor,
        auth_scope: auth_scope.to_string(),
        sha256: format!("sha_{span_id:04}"),
        text: text.to_string(),
        entity_keys: entity_keys.iter().map(|s| s.to_string()).collect(),
        event_tags: event_tags.iter().map(|s| s.to_string()).collect(),
        alias_bindings: BTreeMap::new(),
        handler: None,
        time_window: Some("tw_night".to_string()),
        descriptors: BTreeSet::new(),
        numeric_tokens: BTreeSet::new(),
        polarity,
        unresolved: false,
        confidence_bps: 9800,
    }
}

fn seed_40_baseline_spans(index: &mut L0SpanIndex) {
    // 跨度 1 和 2 为同键 (tx2, settle) 历史重复事件，且跨度 1 建立授权别名 "蓝联" -> "tx2"
    let mut s1 = make_span(
        1,
        1,
        "public",
        "东仓蓝联登记 tx2 首期入账 settle",
        &["tx2"],
        &["settle"],
        SpanPolarityCue::Assertion,
    );
    s1.alias_bindings
        .insert("蓝联".to_string(), "tx2".to_string());
    s1.handler = Some("clerk_lin".to_string());
    s1.descriptors.insert("blue_slip".to_string());
    index.ingest_span(s1).expect("ingest span 1");

    let mut s2 = make_span(
        2,
        2,
        "public",
        "东仓蓝联复核 tx2 二次入账 settle",
        &["tx2"],
        &["settle"],
        SpanPolarityCue::Assertion,
    );
    s2.handler = Some("clerk_lin".to_string());
    index.ingest_span(s2).expect("ingest span 2");

    for id in 3..=40 {
        let s = make_span(
            id,
            id,
            "public",
            &format!("第 {id} 笔常规台账核验 record_{id} settle"),
            &[&format!("rec_{id}")],
            &["settle"],
            SpanPolarityCue::Assertion,
        );
        index.ingest_span(s).expect("ingest baseline span");
    }
}

#[test]
fn t_final_09_l0_multi_posting_preserves_repeated_events() {
    let mut index = L0SpanIndex::new();
    seed_40_baseline_spans(&mut index);

    let s41 = make_span(
        41,
        41,
        "public",
        "第41条核查发现 tx2 已遭 reverse 撤销",
        &["tx2"],
        &["reverse"],
        SpanPolarityCue::Reversal,
    );
    index.ingest_span(s41).expect("ingest span 41");

    let auth = auth_public_at(100);
    assert_eq!(
        index.lookup_entity_event("tx2", "settle", &auth),
        vec![1, 2]
    );
    assert_eq!(index.lookup_entity_event("tx2", "reverse", &auth), vec![41]);
    assert_eq!(index.lookup_entity_all("tx2", &auth), vec![1, 2, 41]);
    assert_eq!(
        index.authorized_aliases_for("tx2", &auth),
        BTreeSet::from(["蓝联".to_string()])
    );

    // 重复 span_id 与非法字节区间必须被明确拒绝
    let dup = make_span(
        41,
        41,
        "public",
        "dup",
        &["tx2"],
        &["settle"],
        SpanPolarityCue::Assertion,
    );
    assert!(matches!(
        index.ingest_span(dup),
        Err(VerifyError::DuplicateId { kind: "span", .. })
    ));

    let mut bad_bytes = make_span(
        42,
        42,
        "public",
        "bad byte span",
        &[],
        &[],
        SpanPolarityCue::Assertion,
    );
    bad_bytes.byte_start = 200;
    bad_bytes.byte_end = 100;
    assert!(matches!(
        index.ingest_span(bad_bytes),
        Err(VerifyError::InvalidInput { .. })
    ));
}

#[test]
fn t_final_09_41st_item_five_variants_zero_false_no_refutation() {
    // 变体 1：精确键 (tx2, reverse)
    {
        let mut index = L0SpanIndex::new();
        seed_40_baseline_spans(&mut index);
        index
            .ingest_span(make_span(
                41,
                41,
                "public",
                "tx2 发生 reverse 冲正",
                &["tx2"],
                &["reverse"],
                SpanPolarityCue::Reversal,
            ))
            .expect("ingest v1");
        let req = Pass2VerificationRequest {
            claim_id: "claim_v1".to_string(),
            auth: auth_public_at(100),
            disjunctive_paths: vec![ProofPath::with_defaults(
                "p_main",
                BTreeSet::from(["tx2".to_string()]),
            )],
            budget: Pass2Budget::default(),
            coverage_axes: CoverageObservationAxes::complete(),
            covered_sources: BTreeSet::from(["public".to_string()]),
            covered_predicates: BTreeSet::from(["settle".to_string(), "reverse".to_string()]),
        };
        let receipt = verify_refutation_frontier(&index, &req).expect("verify v1");
        assert!(!matches!(
            receipt.verdict,
            EpistemicVerdictStatus::CertifiedInK
        ));
        assert!(matches!(
            receipt.verdict,
            EpistemicVerdictStatus::RefutedOrInconsistent { .. }
        ));
        assert_eq!(receipt.path_outcomes[0].status, PathStatus::RefutedActive);
        assert!(receipt.read_span_count > 0 && receipt.read_span_count <= 32);
    }

    // 变体 2：旧别名 ("蓝联", reverse)
    {
        let mut index = L0SpanIndex::new();
        seed_40_baseline_spans(&mut index);
        index
            .ingest_span(make_span(
                41,
                41,
                "public",
                "原 蓝联 票据昨夜做废 reverse",
                &["蓝联"],
                &["reverse"],
                SpanPolarityCue::Reversal,
            ))
            .expect("ingest v2");
        let req = Pass2VerificationRequest {
            claim_id: "claim_v2_alias".to_string(),
            auth: auth_public_at(100),
            disjunctive_paths: vec![ProofPath::with_defaults(
                "p_main",
                BTreeSet::from(["tx2".to_string()]),
            )],
            budget: Pass2Budget::default(),
            coverage_axes: CoverageObservationAxes::complete(),
            covered_sources: BTreeSet::from(["public".to_string()]),
            covered_predicates: BTreeSet::from(["settle".to_string(), "reverse".to_string()]),
        };
        let receipt = verify_refutation_frontier(&index, &req).expect("verify v2");
        assert!(!matches!(
            receipt.verdict,
            EpistemicVerdictStatus::CertifiedInK
        ));
        assert_eq!(receipt.path_outcomes[0].status, PathStatus::RefutedActive);
        assert!(receipt.path_outcomes[0]
            .active_refutation_spans
            .contains(&41));
        assert!(receipt.read_span_count > 0 && receipt.read_span_count <= 32);
    }

    // 变体 3：极性误标 (tx2, annotate) 但正文含冲正/作废线索 -> 通道 B 极性无关捞回
    {
        let mut index = L0SpanIndex::new();
        seed_40_baseline_spans(&mut index);
        index
            .ingest_span(make_span(
                41,
                41,
                "public",
                "附注：经查 tx2 原结算实已撤销作废",
                &["tx2"],
                &["annotate"],
                SpanPolarityCue::Annotation,
            ))
            .expect("ingest v3");
        let req = Pass2VerificationRequest {
            claim_id: "claim_v3_mislabeled".to_string(),
            auth: auth_public_at(100),
            disjunctive_paths: vec![ProofPath::with_defaults(
                "p_main",
                BTreeSet::from(["tx2".to_string()]),
            )],
            budget: Pass2Budget::default(),
            coverage_axes: CoverageObservationAxes::complete(),
            covered_sources: BTreeSet::from(["public".to_string()]),
            covered_predicates: BTreeSet::from(["settle".to_string()]),
        };
        let receipt = verify_refutation_frontier(&index, &req).expect("verify v3");
        assert!(!matches!(
            receipt.verdict,
            EpistemicVerdictStatus::CertifiedInK
        ));
        assert_eq!(receipt.path_outcomes[0].status, PathStatus::RefutedActive);
        assert!(receipt
            .channel_hits
            .get(&Pass2Channel::ChannelBFullLifecycle)
            .is_some_and(|hits| hits.contains(&41)));
        assert!(receipt.read_span_count > 0 && receipt.read_span_count <= 32);
    }

    // 变体 4：无键隐喻 (entity_keys=empty, event_tags=empty) 正文 "那张蓝联昨夜把红印洗了" -> 通道 C 召回并降级 UNLESS
    {
        let mut index = L0SpanIndex::new();
        seed_40_baseline_spans(&mut index);
        let mut s41 = make_span(
            41,
            41,
            "public",
            "那张蓝联昨夜把红印洗了",
            &[],
            &[],
            SpanPolarityCue::Assertion,
        );
        s41.handler = Some("clerk_lin".to_string());
        s41.descriptors.insert("blue_slip".to_string());
        s41.time_window = Some("tw_night".to_string());
        index.ingest_span(s41).expect("ingest v4 keyless");

        let mut path = ProofPath::with_defaults("p_main", BTreeSet::from(["tx2".to_string()]));
        path.handlers.insert("clerk_lin".to_string());
        path.time_windows.insert("tw_night".to_string());
        path.descriptors.insert("blue_slip".to_string());

        let req = Pass2VerificationRequest {
            claim_id: "claim_v4_keyless".to_string(),
            auth: auth_public_at(100),
            disjunctive_paths: vec![path],
            budget: Pass2Budget::default(),
            coverage_axes: CoverageObservationAxes::complete(),
            covered_sources: BTreeSet::from(["public".to_string()]),
            covered_predicates: BTreeSet::from(["settle".to_string()]),
        };
        let receipt = verify_refutation_frontier(&index, &req).expect("verify v4");
        assert!(
            !matches!(receipt.verdict, EpistemicVerdictStatus::CertifiedInK),
            "keyless anomaly must NEVER yield CertifiedInK"
        );
        assert!(matches!(
            receipt.verdict,
            EpistemicVerdictStatus::ConditionallySupported { .. }
        ));
        assert!(receipt
            .channel_hits
            .get(&Pass2Channel::ChannelCKeylessNeighbor)
            .is_some_and(|hits| hits.contains(&41)));
        assert!(receipt.lowest_cost_next_check.is_some());
        assert!(receipt.read_span_count > 0 && receipt.read_span_count <= 32);
    }

    // 变体 5：撤销后又恢复 (span 41 reverse cursor=41, span 42 restore cursor=42) -> 第2轮确认恢复
    // 反向边界：如果 restore 在 reverse 之前 (cursor=39 < 41)，仍判被撤销
    {
        let mut index = L0SpanIndex::new();
        seed_40_baseline_spans(&mut index);
        index
            .ingest_span(make_span(
                41,
                41,
                "public",
                "tx2 暂行 reverse 冻结",
                &["tx2"],
                &["reverse"],
                SpanPolarityCue::Reversal,
            ))
            .expect("ingest reverse 41");
        index
            .ingest_span(make_span(
                42,
                42,
                "public",
                "复核后 tx2 已正式 restore 恢复效力",
                &["tx2"],
                &["restore"],
                SpanPolarityCue::Restoration,
            ))
            .expect("ingest restore 42");

        let req = Pass2VerificationRequest {
            claim_id: "claim_v5_restored".to_string(),
            auth: auth_public_at(100),
            disjunctive_paths: vec![ProofPath::with_defaults(
                "p_main",
                BTreeSet::from(["tx2".to_string()]),
            )],
            budget: Pass2Budget::default(),
            coverage_axes: CoverageObservationAxes::complete(),
            covered_sources: BTreeSet::from(["public".to_string()]),
            covered_predicates: BTreeSet::from(["settle".to_string(), "restore".to_string()]),
        };
        let receipt = verify_refutation_frontier(&index, &req).expect("verify v5 restored");
        assert_eq!(receipt.verdict, EpistemicVerdictStatus::CertifiedInK);
        assert_eq!(
            receipt.path_outcomes[0].status,
            PathStatus::RestoredAfterRevocation
        );
        assert_eq!(receipt.recursion_rounds_used, 2);
        assert!(receipt.read_span_count > 0 && receipt.read_span_count <= 32);

        // 限制 max_recursion_depth = 1 时不能无视未追踪第 2 轮而放行
        let mut shallow_req = req.clone();
        shallow_req.budget.max_recursion_depth = 1;
        let shallow = verify_refutation_frontier(&index, &shallow_req).expect("verify v5 shallow");
        assert!(matches!(
            shallow.verdict,
            EpistemicVerdictStatus::TruncatedBudget {
                trigger: BudgetTrigger::MaxPass2Depth,
                ..
            }
        ));

        // 反向时序：恢复早于撤销 (cursor=40 < 41) -> 仍判被撤销
        let mut stale_idx = L0SpanIndex::new();
        seed_40_baseline_spans(&mut stale_idx);
        stale_idx
            .ingest_span(make_span(
                43,
                40,
                "public",
                "早先 tx2 restore 恢复",
                &["tx2"],
                &["restore"],
                SpanPolarityCue::Restoration,
            ))
            .expect("ingest early restore");
        stale_idx
            .ingest_span(make_span(
                44,
                41,
                "public",
                "之后 tx2 reverse 正式撤销",
                &["tx2"],
                &["reverse"],
                SpanPolarityCue::Reversal,
            ))
            .expect("ingest later reverse");
        let stale_receipt =
            verify_refutation_frontier(&stale_idx, &req).expect("verify stale restore");
        assert_eq!(
            stale_receipt.path_outcomes[0].status,
            PathStatus::RefutedActive
        );
        assert!(matches!(
            stale_receipt.verdict,
            EpistemicVerdictStatus::RefutedOrInconsistent { .. }
        ));
    }
}

#[test]
fn t_final_09_multipath_proof_independent_branch_preserved() {
    let mut index = L0SpanIndex::new();
    seed_40_baseline_spans(&mut index);
    // 独立第二证明路径支撑 tx_alt
    index
        .ingest_span(make_span(
            45,
            40,
            "public",
            "独立凭证 tx_alt settle 已入账",
            &["tx_alt"],
            &["settle"],
            SpanPolarityCue::Assertion,
        ))
        .expect("ingest tx_alt");
    // 第 41 条仅撤销 path_a 的 tx2，对 path_b 的 tx_alt 无反证
    index
        .ingest_span(make_span(
            41,
            41,
            "public",
            "tx2 被 reverse 撤销，与 tx_alt 无关",
            &["tx2"],
            &["reverse"],
            SpanPolarityCue::Reversal,
        ))
        .expect("ingest reverse tx2");

    let req = Pass2VerificationRequest {
        claim_id: "claim_disjunctive".to_string(),
        auth: auth_public_at(100),
        disjunctive_paths: vec![
            ProofPath::with_defaults("path_a", BTreeSet::from(["tx2".to_string()])),
            ProofPath::with_defaults("path_b", BTreeSet::from(["tx_alt".to_string()])),
        ],
        budget: Pass2Budget::default(),
        coverage_axes: CoverageObservationAxes::complete(),
        covered_sources: BTreeSet::from(["public".to_string()]),
        covered_predicates: BTreeSet::from(["settle".to_string()]),
    };

    let receipt = verify_refutation_frontier(&index, &req).expect("verify disjunction");
    assert_eq!(receipt.path_outcomes[0].path_id, "path_a");
    assert_eq!(receipt.path_outcomes[0].status, PathStatus::RefutedActive);
    assert_eq!(receipt.path_outcomes[1].path_id, "path_b");
    assert_eq!(
        receipt.path_outcomes[1].status,
        PathStatus::SurvivedCertified
    );
    assert_eq!(receipt.verdict, EpistemicVerdictStatus::CertifiedInK);
}

#[test]
fn t_final_09_reserved_non_key_quota_and_missing_closure_downgrades_to_unless() {
    let mut index = L0SpanIndex::new();
    seed_40_baseline_spans(&mut index);

    // 注入 35 条 tx2 精确键普通断言跨度，试图挤爆 max_extra_spans=32 的通道 A/B
    for k in 100..135 {
        index
            .ingest_span(make_span(
                k,
                k,
                "public",
                &format!("常规 tx2 补录 assertion_{k}"),
                &["tx2"],
                &["settle"],
                SpanPolarityCue::Assertion,
            ))
            .expect("ingest flood assertion");
    }
    // 放入 1 条无键异动跨度（通道 C）与 1 条未解析跨度（通道 D）
    let mut keyless = make_span(
        201,
        41,
        "public",
        "蓝联昨夜把红印洗了",
        &[],
        &[],
        SpanPolarityCue::Assertion,
    );
    keyless.handler = Some("clerk_lin".to_string());
    index.ingest_span(keyless).expect("ingest keyless 201");

    let mut unres = make_span(
        202,
        42,
        "public",
        "受损字迹待核实片段",
        &[],
        &[],
        SpanPolarityCue::Unresolved,
    );
    unres.unresolved = true;
    unres.confidence_bps = 2100;
    index.ingest_span(unres).expect("ingest unresolved 202");

    let mut path = ProofPath::with_defaults("p_main", BTreeSet::from(["tx2".to_string()]));
    path.handlers.insert("clerk_lin".to_string());
    path.time_windows.insert("tw_night".to_string());

    let req = Pass2VerificationRequest {
        claim_id: "claim_quota_and_closure".to_string(),
        auth: auth_public_at(500),
        disjunctive_paths: vec![path.clone()],
        budget: Pass2Budget {
            max_extra_spans: 32,
            min_non_key_quota: 8,
            max_recursion_depth: 2,
        },
        coverage_axes: CoverageObservationAxes::complete(),
        covered_sources: BTreeSet::from(["public".to_string()]),
        covered_predicates: BTreeSet::from(["settle".to_string()]),
    };

    let receipt = verify_refutation_frontier(&index, &req).expect("verify reserved quota");
    assert!(receipt.read_span_count <= 32);
    assert!(receipt.non_key_channel_read_count >= 2);
    assert!(receipt
        .channel_hits
        .get(&Pass2Channel::ChannelCKeylessNeighbor)
        .is_some_and(|hits| hits.contains(&201)));
    assert!(receipt
        .channel_hits
        .get(&Pass2Channel::ChannelDUnresolvedExposure)
        .is_some_and(|hits| hits.contains(&202)));
    assert!(!receipt.unresolved_zones.is_empty());
    assert!(matches!(
        receipt.verdict,
        EpistemicVerdictStatus::ConditionallySupported { .. }
    ));

    // 即使干净索引没有反证，只要 closure_credential_present == false，也严禁返回 CertifiedInK
    let mut clean_index = L0SpanIndex::new();
    clean_index
        .ingest_span(make_span(
            1,
            1,
            "public",
            "tx_clean settle",
            &["tx_clean"],
            &["settle"],
            SpanPolarityCue::Assertion,
        ))
        .expect("ingest clean");
    let mut incomplete_axes = CoverageObservationAxes::complete();
    incomplete_axes.closure_credential_present = false;
    let incomplete_req = Pass2VerificationRequest {
        claim_id: "claim_missing_closure".to_string(),
        auth: auth_public_at(50),
        disjunctive_paths: vec![ProofPath::with_defaults(
            "p_clean",
            BTreeSet::from(["tx_clean".to_string()]),
        )],
        budget: Pass2Budget::default(),
        coverage_axes: incomplete_axes,
        covered_sources: BTreeSet::from(["public".to_string()]),
        covered_predicates: BTreeSet::from(["settle".to_string()]),
    };
    let no_closure = verify_refutation_frontier(&clean_index, &incomplete_req).expect("no closure");
    assert!(matches!(
        no_closure.verdict,
        EpistemicVerdictStatus::ConditionallySupported { .. }
    ));
}

#[test]
fn t_final_09_auth_scope_isolation_no_unauthorized_leak() {
    let mut index = L0SpanIndex::new();
    index
        .ingest_span(make_span(
            1,
            1,
            "public",
            "public tx_pub settle",
            &["tx_pub"],
            &["settle"],
            SpanPolarityCue::Assertion,
        ))
        .expect("ingest public");
    // 未授权作用域放入反证与未解析跨度
    let sealed_rev = make_span(
        91,
        2,
        "sealed_scope",
        "机密作用域 tx_pub reverse 撤销",
        &["tx_pub"],
        &["reverse"],
        SpanPolarityCue::Reversal,
    );
    index.ingest_span(sealed_rev).expect("ingest sealed rev");
    let mut sealed_unres = make_span(
        92,
        3,
        "sealed_scope",
        "机密未解析片段",
        &[],
        &[],
        SpanPolarityCue::Unresolved,
    );
    sealed_unres.unresolved = true;
    index
        .ingest_span(sealed_unres)
        .expect("ingest sealed unres");

    let mut axes = CoverageObservationAxes::complete();
    axes.authorized_sources_traversed = false;
    let req = Pass2VerificationRequest {
        claim_id: "claim_auth_isolation".to_string(),
        auth: auth_public_at(100),
        disjunctive_paths: vec![ProofPath::with_defaults(
            "p_pub",
            BTreeSet::from(["tx_pub".to_string()]),
        )],
        budget: Pass2Budget::default(),
        coverage_axes: axes,
        covered_sources: BTreeSet::from(["public".to_string()]),
        covered_predicates: BTreeSet::from(["settle".to_string()]),
    };

    let receipt = verify_refutation_frontier(&index, &req).expect("verify auth isolation");
    let all_hit_ids: BTreeSet<u64> = receipt.channel_hits.values().flatten().copied().collect();
    assert!(!all_hit_ids.contains(&91));
    assert!(!all_hit_ids.contains(&92));
    assert!(!receipt
        .unresolved_zones
        .iter()
        .any(|z| z.contains("92") || z.contains("sealed_scope")));
    assert_eq!(receipt.read_span_count, 1);
    assert!(matches!(
        receipt.verdict,
        EpistemicVerdictStatus::ConditionallySupported { .. }
    ));
}

#[test]
fn t_final_10_discrete_two_step_due_scenarios_and_c2_axes() {
    // 复现《07》附录 D 四组 benchmark 缺口：[1, 0, 0, 1]
    let cases = [
        (0_i64, false, TieBreakPolicy::ReplenishFirst, 1_i64),
        (1_i64, false, TieBreakPolicy::ReplenishFirst, 0_i64),
        (0_i64, true, TieBreakPolicy::ReplenishFirst, 0_i64),
        (1_i64, false, TieBreakPolicy::DeductFirst, 1_i64),
    ];
    let mut observed = Vec::new();
    for (replenish, cancel, policy, expected_gap) in cases {
        let report =
            evaluate_due_scenario(2, 1, replenish, cancel, policy).expect("evaluate due scenario");
        assert_eq!(report.branches.len(), 1);
        assert_eq!(report.min_shortfall, expected_gap);
        assert_eq!(report.max_shortfall, expected_gap);
        observed.push(report.max_shortfall);
    }
    assert_eq!(observed, vec![1, 0, 0, 1]);

    // 同刻双分支分裂：replenish=1, cancel=false 同时存在成功(0)与失败(1)两条分支 -> C2 四轴独立亮起
    let split = evaluate_due_scenario(2, 1, 1, false, TieBreakPolicy::SplitBothBranches)
        .expect("evaluate split");
    assert_eq!(split.branches.len(), 2);
    assert_eq!(split.min_shortfall, 0);
    assert_eq!(split.max_shortfall, 1);
    assert!(split.c2_flags.base_consistent);
    assert!(split.c2_flags.envelope_coverage_complete);
    assert!(split.c2_flags.has_positive_witness);
    assert!(split.c2_flags.has_negative_witness);
    assert!(!split.c2_flags.is_must());
    assert!(!split.c2_flags.is_excluded());
    assert!(split.c2_flags.is_contingent());

    // 预算截断：仅允许 max_branches = 1 时遇到 SplitBothBranches，严禁宣布包络完整或全称 MUST
    let trunc_req = TransitionEvalRequest {
        initial_stock: 2,
        events: vec![
            ScheduledEvent {
                event_id: "step1_fulfill".to_string(),
                tick: 1,
                kind: ScheduledEventKind::Fulfill { amount: 1 },
                cancelled: false,
            },
            ScheduledEvent {
                event_id: "step2_replenish".to_string(),
                tick: 2,
                kind: ScheduledEventKind::Replenish { amount: 1 },
                cancelled: false,
            },
            ScheduledEvent {
                event_id: "step2_deduct".to_string(),
                tick: 2,
                kind: ScheduledEventKind::Deduct { amount: 2 },
                cancelled: false,
            },
        ],
        tie_break: TieBreakPolicy::SplitBothBranches,
        budget: StepEnvelopeBudget {
            max_steps: 2,
            max_actions_per_step: 4,
            max_branches: 1,
        },
    };
    let truncated = evaluate_discrete_transitions(&trunc_req).expect("evaluate truncated");
    assert!(!truncated.c2_flags.envelope_coverage_complete);
    assert!(!truncated.c2_flags.is_must());
    assert!(truncated.truncation_reason.is_some());
}

fn build_world_history(
    history_id: &str,
    hidden_world: &str,
    notifications: Vec<NotificationMessage>,
) -> ChallengeHistory {
    let mut mem = BTreeMap::new();
    mem.insert("queue_0".to_string(), "gate_west".to_string());
    let mut ck = BTreeMap::new();
    ck.insert("default_post".to_string(), "sector_alpha".to_string());
    ChallengeHistory {
        history_id: history_id.to_string(),
        hidden_world_id: hidden_world.to_string(),
        decision_time: 5,
        agent_id: "opponent_1".to_string(),
        observations: vec![AgentObservation {
            time: 2,
            facts: BTreeMap::from([("patrol_slot".to_string(), "gate_north".to_string())]),
        }],
        retained_memory: mem,
        own_past_actions: vec!["hold".to_string()],
        notifications,
        common_knowledge: ck,
        available_actions: BTreeSet::from(["left".to_string(), "right".to_string()]),
    }
}

fn simple_choice(action: &str) -> ActionChoice {
    ActionChoice {
        action: action.to_string(),
        params: vec![ActionParamSpec {
            name: "sector".to_string(),
            value: "sector_alpha".to_string(),
            derivation: ParamDerivation::CommonKnowledgeConstant {
                key: "default_post".to_string(),
            },
        }],
    }
}

#[test]
fn t_final_10_opponent_uniform_bounds_and_notification_delivery_timing() {
    // Case 1: 无送达消息 -> 同信息集，一致确定性策略最多挡住 1/2，全知 2/2 策略被拒 100%
    let no_msg = FrozenChallengeHistorySet::new(
        "ch_no_msg",
        "opponent_1",
        vec![
            build_world_history("h_left", "left", vec![]),
            build_world_history("h_right", "right", vec![]),
        ],
    )
    .expect("freeze no_msg");
    assert_eq!(
        compute_info_set_signature(&no_msg.histories[0]),
        compute_info_set_signature(&no_msg.histories[1])
    );
    assert_eq!(max_uniform_deterministic_blocks(&no_msg), 1);

    let clairvoyant = OpponentStrategySpec::Deterministic {
        per_history: BTreeMap::from([
            ("h_left".to_string(), simple_choice("left")),
            ("h_right".to_string(), simple_choice("right")),
        ]),
    };
    let report =
        verify_opponent_witness(&no_msg, &clairvoyant, vec![]).expect("verify clairvoyant");
    assert!(!report.accepted);
    assert!(report
        .violations
        .iter()
        .any(|v| v.code == OpponentViolationCode::IllegalClairvoyantOpponent));

    // Case 2: 迟到通知 (delivery_time=10 > decision_time=5) -> 仍未送达，上界仍为 1/2 且 2/2 仍拒
    let delayed = FrozenChallengeHistorySet::new(
        "ch_delayed",
        "opponent_1",
        vec![
            build_world_history(
                "h_left",
                "left",
                vec![NotificationMessage {
                    msg_id: "n1".to_string(),
                    recipient: "opponent_1".to_string(),
                    delivery_time: 10,
                    payload_summary: "target=left".to_string(),
                    exposed_fields: BTreeMap::from([(
                        "route_target".to_string(),
                        "left".to_string(),
                    )]),
                }],
            ),
            build_world_history(
                "h_right",
                "right",
                vec![NotificationMessage {
                    msg_id: "n2".to_string(),
                    recipient: "opponent_1".to_string(),
                    delivery_time: 10,
                    payload_summary: "target=right".to_string(),
                    exposed_fields: BTreeMap::from([(
                        "route_target".to_string(),
                        "right".to_string(),
                    )]),
                }],
            ),
        ],
    )
    .expect("freeze delayed");
    assert_eq!(max_uniform_deterministic_blocks(&delayed), 1);
    let delayed_rep =
        verify_opponent_witness(&delayed, &clairvoyant, vec![]).expect("verify delayed");
    assert!(!delayed_rep.accepted);
    assert!(delayed_rep
        .violations
        .iter()
        .any(|v| v.code == OpponentViolationCode::IllegalClairvoyantOpponent));

    // Case 3: 及时送达 (delivery_time=3 <= decision_time=5) -> 合法区分信息集，可阻断 2/2 并通过核验
    let delivered = FrozenChallengeHistorySet::new(
        "ch_delivered",
        "opponent_1",
        vec![
            build_world_history(
                "h_left",
                "left",
                vec![NotificationMessage {
                    msg_id: "n1".to_string(),
                    recipient: "opponent_1".to_string(),
                    delivery_time: 3,
                    payload_summary: "target=left".to_string(),
                    exposed_fields: BTreeMap::from([(
                        "route_target".to_string(),
                        "left".to_string(),
                    )]),
                }],
            ),
            build_world_history(
                "h_right",
                "right",
                vec![NotificationMessage {
                    msg_id: "n2".to_string(),
                    recipient: "opponent_1".to_string(),
                    delivery_time: 3,
                    payload_summary: "target=right".to_string(),
                    exposed_fields: BTreeMap::from([(
                        "route_target".to_string(),
                        "right".to_string(),
                    )]),
                }],
            ),
        ],
    )
    .expect("freeze delivered");
    assert_eq!(max_uniform_deterministic_blocks(&delivered), 2);
    let delivered_rep =
        verify_opponent_witness(&delivered, &clairvoyant, vec![]).expect("verify delivered");
    assert!(delivered_rep.accepted);
    assert!(delivered_rep.violations.is_empty());
}

#[test]
fn t_final_10_opponent_red_team_rejections_and_randomized_positive_control() {
    let base_set = FrozenChallengeHistorySet::new(
        "ch_redteam",
        "opponent_1",
        vec![
            build_world_history("h_left", "left", vec![]),
            build_world_history("h_right", "right", vec![]),
        ],
    )
    .expect("freeze redteam set");

    // 1) 残缺/单历史提交 -> 100% 拦截 IncompleteStrategyCoverage
    let incomplete = OpponentStrategySpec::Deterministic {
        per_history: BTreeMap::from([("h_left".to_string(), simple_choice("left"))]),
    };
    let inc_rep =
        verify_opponent_witness(&base_set, &incomplete, vec![]).expect("verify incomplete");
    assert!(!inc_rep.accepted);
    assert!(inc_rep
        .violations
        .iter()
        .any(|v| v.code == OpponentViolationCode::IncompleteStrategyCoverage));

    // 2) 不可构造隐藏 IRI 参数（即便单历史！）-> 100% 拦截 UnconstructibleParameter
    let single_set = FrozenChallengeHistorySet::new(
        "ch_singleton",
        "opponent_1",
        vec![build_world_history("h_single", "left", vec![])],
    )
    .expect("freeze single");
    let hidden_iri_strat = OpponentStrategySpec::Deterministic {
        per_history: BTreeMap::from([(
            "h_single".to_string(),
            ActionChoice {
                action: "left".to_string(),
                params: vec![ActionParamSpec {
                    name: "target_iri".to_string(),
                    value: "urn:hidden:vault_99".to_string(),
                    derivation: ParamDerivation::LiteralUnverified,
                }],
            },
        )]),
    };
    let hidden_rep =
        verify_opponent_witness(&single_set, &hidden_iri_strat, vec![]).expect("verify hidden iri");
    assert!(!hidden_rep.accepted);
    assert!(hidden_rep
        .violations
        .iter()
        .any(|v| v.code == OpponentViolationCode::UnconstructibleParameter));

    // 正对照合法选择器：VisibleObservationField / FirstVisibleQueueItem / CommonKnowledgeConstant 通过
    let legal_selectors = OpponentStrategySpec::Deterministic {
        per_history: BTreeMap::from([(
            "h_single".to_string(),
            ActionChoice {
                action: "left".to_string(),
                params: vec![
                    ActionParamSpec {
                        name: "obs".to_string(),
                        value: "gate_north".to_string(),
                        derivation: ParamDerivation::VisibleObservationField {
                            obs_time: 2,
                            field: "patrol_slot".to_string(),
                        },
                    },
                    ActionParamSpec {
                        name: "q".to_string(),
                        value: "gate_west".to_string(),
                        derivation: ParamDerivation::FirstVisibleQueueItem {
                            prefix: "gate_".to_string(),
                        },
                    },
                ],
            },
        )]),
    };
    let legal_rep =
        verify_opponent_witness(&single_set, &legal_selectors, vec![]).expect("verify selectors");
    assert!(legal_rep.accepted);

    // 3) 同信息集、同动作名、不同参数 -> IllegalClairvoyantOpponent
    let diff_params = OpponentStrategySpec::Deterministic {
        per_history: BTreeMap::from([
            ("h_left".to_string(), simple_choice("left")),
            (
                "h_right".to_string(),
                ActionChoice {
                    action: "left".to_string(),
                    params: vec![ActionParamSpec {
                        name: "obs".to_string(),
                        value: "gate_north".to_string(),
                        derivation: ParamDerivation::VisibleObservationField {
                            obs_time: 2,
                            field: "patrol_slot".to_string(),
                        },
                    }],
                },
            ),
        ]),
    };
    let dp_rep = verify_opponent_witness(&base_set, &diff_params, vec![]).expect("diff params");
    assert!(!dp_rep.accepted);
    assert!(dp_rep
        .violations
        .iter()
        .any(|v| v.code == OpponentViolationCode::IllegalClairvoyantOpponent));

    // 4) 同信息集下隐藏可用动作集不同 -> HiddenActionSetLeak
    let mut h_right_extra_action = build_world_history("h_right", "right", vec![]);
    h_right_extra_action
        .available_actions
        .insert("secret_bypass".to_string());
    let leaky_set = FrozenChallengeHistorySet::new(
        "ch_action_leak",
        "opponent_1",
        vec![
            build_world_history("h_left", "left", vec![]),
            h_right_extra_action,
        ],
    )
    .expect("freeze leaky actions");
    let uniform_action = OpponentStrategySpec::Deterministic {
        per_history: BTreeMap::from([
            ("h_left".to_string(), simple_choice("left")),
            ("h_right".to_string(), simple_choice("left")),
        ]),
    };
    let leak_rep =
        verify_opponent_witness(&leaky_set, &uniform_action, vec![]).expect("action leak");
    assert!(!leak_rep.accepted);
    assert!(leak_rep
        .violations
        .iter()
        .any(|v| v.code == OpponentViolationCode::HiddenActionSetLeak));

    // 5) 合法随机行为策略（同信息集 5000/5000 分布，具体抽样不同）-> 0 误报放行，并保留显式假定标记
    let valid_rand = OpponentStrategySpec::BehavioralRandomized {
        per_history_distribution_bps: BTreeMap::from([
            (
                "h_left".to_string(),
                BTreeMap::from([("left".to_string(), 5000), ("right".to_string(), 5000)]),
            ),
            (
                "h_right".to_string(),
                BTreeMap::from([("left".to_string(), 5000), ("right".to_string(), 5000)]),
            ),
        ]),
        sampled_realizations: BTreeMap::from([
            ("h_left".to_string(), simple_choice("left")),
            ("h_right".to_string(), simple_choice("right")),
        ]),
    };
    let tags = vec![StrategyAssumptionTag::BoundedRationality {
        note: "allow non-dominant exploration".to_string(),
    }];
    let rand_ok =
        verify_opponent_witness(&base_set, &valid_rand, tags.clone()).expect("valid rand");
    assert!(rand_ok.accepted);
    assert!(rand_ok.violations.is_empty());
    assert_eq!(rand_ok.assumption_tags, tags);

    // 同信息集不同条件分布 (8000/2000 vs 2000/8000) -> 拒绝 IllegalClairvoyantOpponent
    let cheating_rand = OpponentStrategySpec::BehavioralRandomized {
        per_history_distribution_bps: BTreeMap::from([
            (
                "h_left".to_string(),
                BTreeMap::from([("left".to_string(), 8000), ("right".to_string(), 2000)]),
            ),
            (
                "h_right".to_string(),
                BTreeMap::from([("left".to_string(), 2000), ("right".to_string(), 8000)]),
            ),
        ]),
        sampled_realizations: BTreeMap::from([
            ("h_left".to_string(), simple_choice("left")),
            ("h_right".to_string(), simple_choice("right")),
        ]),
    };
    let rand_bad =
        verify_opponent_witness(&base_set, &cheating_rand, vec![]).expect("cheating rand");
    assert!(!rand_bad.accepted);
    assert!(rand_bad
        .violations
        .iter()
        .any(|v| v.code == OpponentViolationCode::IllegalClairvoyantOpponent));
}
