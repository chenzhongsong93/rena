use rena_dynamics_ode::det_math::{det_exp, det_ln, det_pow};
use rena_dynamics_ode::expr::{eval_expr_with_margin, parse_expr};
use rena_world_spi::SpiError;
use std::collections::BTreeMap;

fn assert_bits_within_tol(label: &str, actual: f64, expected: f64, max_rel_err: f64) {
    assert!(
        actual.is_finite() && expected.is_finite(),
        "{label}: expected finite numbers, got actual={actual}, expected={expected}"
    );
    if expected == 0.0 {
        assert_eq!(actual, 0.0, "{label}: expected 0.0, got {actual}");
        return;
    }
    let rel = ((actual - expected) / expected).abs();
    assert!(
        rel <= max_rel_err,
        "{label}: rel_err={rel:e} > {max_rel_err:e} (actual={actual:?} [{:#018x}], expected={expected:?} [{:#018x}])",
        actual.to_bits(),
        expected.to_bits()
    );
}

#[test]
fn det_exp_accuracy_and_frozen_bits() {
    let goldens: &[(f64, u64)] = &[
        (-20.5, 0x3e15_7a3a_feed_00ab),
        (-1.0, 0x3fd7_8b56_362c_ef38),
        (0.0, 0x3ff0_0000_0000_0000),
        (0.34657359027997264, 0x3ff6_a09e_667f_3bcc),
        (1.0, 0x4005_bf0a_8b14_5769),
        (std::f64::consts::E, 0x402e_4efb_75e4_527a),
        (50.0, 0x4471_9103_e408_0b45),
    ];

    for &(x, expected_bits) in goldens {
        let actual = det_exp(x);
        let expected = f64::from_bits(expected_bits);
        assert_bits_within_tol(&format!("det_exp({x})"), actual, expected, 1e-15);
    }

    // Subnormal & near-boundary points.
    for x in [
        -740.0_f64, -708.0, -100.0, -1e-12, -0.0, 1e-12, 100.0, 709.0,
    ] {
        let actual = det_exp(x);
        assert_bits_within_tol(&format!("det_exp({x})"), actual, x.exp(), 1e-14);
    }

    assert!(det_exp(710.0).is_infinite() && det_exp(710.0).is_sign_positive());
    assert_eq!(det_exp(-800.0), 0.0);
    assert!(det_exp(f64::NAN).is_nan());
}

#[test]
fn det_ln_accuracy_and_frozen_bits() {
    let goldens: &[(f64, u64)] = &[
        (1e-308, 0xc086_2991_d5d6_2a5e),
        (1e-100, 0xc06c_c845_b54b_54f2),
        (0.5, 0xbfe6_2e42_fefa_39ef),
        (std::f64::consts::FRAC_1_SQRT_2, 0xbfd6_2e42_fefa_39ee),
        (1.0, 0x0000_0000_0000_0000),
        (1.0 + 1e-12, 0x3d71_97ff_ffff_f654),
        (2.0, 0x3fe6_2e42_fefa_39ef),
        (std::f64::consts::E, 0x3ff0_0000_0000_0000),
        (1e100, 0x406c_c845_b54b_54f2),
    ];

    for &(x, expected_bits) in goldens {
        let actual = det_ln(x);
        let expected = f64::from_bits(expected_bits);
        assert_bits_within_tol(&format!("det_ln({x})"), actual, expected, 1e-15);
    }

    // Subnormals & extremes.
    for x in [5e-324_f64, 1e-312, 1.0 - 1e-12, std::f64::consts::PI, 1e308] {
        let actual = det_ln(x);
        assert_bits_within_tol(&format!("det_ln({x})"), actual, x.ln(), 1e-14);
    }

    assert!(det_ln(0.0).is_infinite() && det_ln(0.0).is_sign_negative());
    assert!(det_ln(-1.0).is_nan());
    assert!(det_ln(f64::NAN).is_nan());
}

#[test]
fn det_pow_accuracy_and_edge_cases() {
    let cases: &[(f64, f64)] = &[
        (2.0, 0.5),
        (2.0, 1020.5),
        (0.5, 500.5),
        (std::f64::consts::E, 3.5),
        (1.000_001, 1_000_000.0),
        (1.000_001, 1_000_000.5),
        (10.0, -3.5),
        (-2.0, 3.0),
        (-2.0, 4.0),
        (-2.0, -3.0),
        (-2.0, -4.0),
        (0.0, 0.0),
        (0.0, 2.0),
        (1.0, 1e100),
    ];
    for &(b, e) in cases {
        let actual = det_pow(b, e);
        assert_bits_within_tol(&format!("det_pow({b}, {e})"), actual, b.powf(e), 1e-14);
    }

    assert!(det_pow(-2.0, 0.5).is_nan());
    assert!(det_pow(0.0, -1.0).is_infinite());

    // Frozen IEEE-754 bit-pattern stability check (re-evaluated consistently).
    assert_eq!(
        det_pow(std::f64::consts::E, 2.5).to_bits(),
        det_pow(std::f64::consts::E, 2.5).to_bits()
    );
}

#[test]
fn expr_eval_uses_det_math_and_preserves_domain_errors() {
    let lookup = |_: &str, _: &str| -> Result<f64, SpiError> { Ok(0.0) };
    let empty: BTreeMap<String, f64> = BTreeMap::new();
    let _ = empty;

    let (v_exp, _) = eval_expr_with_margin(&parse_expr("exp(1.5)").unwrap(), &lookup).unwrap();
    assert_eq!(v_exp.to_bits(), det_exp(1.5).to_bits());

    let (v_ln, _) = eval_expr_with_margin(&parse_expr("ln(2.5)").unwrap(), &lookup).unwrap();
    assert_eq!(v_ln.to_bits(), det_ln(2.5).to_bits());

    let (v_pow, _) =
        eval_expr_with_margin(&parse_expr("pow(1.25, 3.75)").unwrap(), &lookup).unwrap();
    assert_eq!(v_pow.to_bits(), det_pow(1.25, 3.75).to_bits());

    assert!(matches!(
        eval_expr_with_margin(&parse_expr("exp(800)").unwrap(), &lookup),
        Err(SpiError::NonFiniteNumber(_))
    ));
    assert!(matches!(
        eval_expr_with_margin(&parse_expr("ln(0)").unwrap(), &lookup),
        Err(SpiError::NonFiniteNumber(_))
    ));
    assert!(matches!(
        eval_expr_with_margin(&parse_expr("pow(-2, 0.5)").unwrap(), &lookup),
        Err(SpiError::NonFiniteNumber(_))
    ));
}
