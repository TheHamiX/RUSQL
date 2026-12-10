use rusql_accelerated::{compare_i64_into, Comparison, Dispatch, Kernel};

#[test]
fn short_unaligned_tails_nulls_and_integer_boundaries_match_scalar() {
    let values = [
        7,
        i64::MIN,
        i64::MIN + 1,
        -1,
        0,
        1,
        9_007_199_254_740_992,
        9_007_199_254_740_993,
        i64::MAX - 1,
        i64::MAX,
        42,
        -100,
        7,
        9,
        10,
        11,
        12,
        13,
    ];
    for start in 0..8 {
        for end in start..=values.len() {
            let slice = &values[start..end];
            let nulls = [0b10100100101010101];
            for rhs in [
                i64::MIN,
                -1,
                0,
                9_007_199_254_740_992,
                9_007_199_254_740_993,
                i64::MAX,
            ] {
                for op in Comparison::ALL {
                    let mut scalar = [u64::MAX];
                    let mut auto = [u64::MAX];
                    assert_eq!(
                        compare_i64_into(slice, &nulls, rhs, op, Dispatch::Scalar, &mut scalar)
                            .unwrap(),
                        Kernel::Scalar
                    );
                    compare_i64_into(slice, &nulls, rhs, op, Dispatch::Auto, &mut auto).unwrap();
                    let expected = slice.iter().enumerate().fold(0u64, |mask, (i, &v)| {
                        let yes = match op {
                            Comparison::Eq => v == rhs,
                            Comparison::Ne => v != rhs,
                            Comparison::Lt => v < rhs,
                            Comparison::Le => v <= rhs,
                            Comparison::Gt => v > rhs,
                            Comparison::Ge => v >= rhs,
                        };
                        mask | (u64::from(yes && nulls[0] & (1 << i) == 0) << i)
                    });
                    assert_eq!(scalar[0], expected);
                    assert_eq!(auto, scalar, "{start}..{end} {rhs} {op:?}");
                }
            }
        }
    }
}

#[test]
fn multiword_null_masks_and_output_validation() {
    let values: Vec<_> = (0..139).map(|i| i as i64).collect();
    let nulls = [1 << 63, 1, (1 << 10) - 1];
    let mut scalar = [0; 3];
    let mut auto = [0; 3];
    compare_i64_into(
        &values,
        &nulls,
        63,
        Comparison::Ge,
        Dispatch::Scalar,
        &mut scalar,
    )
    .unwrap();
    compare_i64_into(
        &values,
        &nulls,
        63,
        Comparison::Ge,
        Dispatch::Auto,
        &mut auto,
    )
    .unwrap();
    assert_eq!(auto, scalar);
    assert_eq!(scalar, [0, u64::MAX - 1, 1 << 10]);
    assert!(compare_i64_into(
        &values,
        &nulls[..2],
        0,
        Comparison::Eq,
        Dispatch::Auto,
        &mut auto
    )
    .is_err());
    assert!(compare_i64_into(
        &values,
        &nulls,
        0,
        Comparison::Eq,
        Dispatch::Auto,
        &mut auto[..2]
    )
    .is_err());
}

#[test]
fn runtime_dispatch_reports_real_kernel_and_scalar_override() {
    let values = [i64::MIN, 0, i64::MAX, 9_007_199_254_740_993, -1, 1, 2, 3];
    let mut output = [0];
    let kernel = compare_i64_into(
        &values,
        &[0],
        0,
        Comparison::Ge,
        Dispatch::Auto,
        &mut output,
    )
    .unwrap();
    assert_eq!(
        kernel,
        if rusql_accelerated::avx512_available() {
            Kernel::Avx512
        } else {
            Kernel::Scalar
        }
    );
    assert_eq!(
        compare_i64_into(
            &values,
            &[0],
            0,
            Comparison::Ge,
            Dispatch::Scalar,
            &mut output
        )
        .unwrap(),
        Kernel::Scalar
    );
}
