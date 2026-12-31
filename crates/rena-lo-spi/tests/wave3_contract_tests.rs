use rena_lo_spi::OpenQuotaConfig;

#[test]
fn open_quota_defaults_follow_carbon_b4() {
    let q = OpenQuotaConfig::default();
    assert_eq!(q.max_archived_open_slots, 8_192);
    assert!(q.validate().is_ok());
}
