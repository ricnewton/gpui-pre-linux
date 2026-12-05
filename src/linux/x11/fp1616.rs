/// XInput event positions use signed FP16.16, whose fractional unit is 2^-16.
/// Decode before the existing display-scale conversion.
fn fp1616_to_logical_px(value: i32, scale_factor: f32) -> f32 {
    value as f32 / 65536.0 / scale_factor
}

#[cfg(test)]
mod fp1616_tests {
    use super::fp1616_to_logical_px;

    #[test]
    fn signed_fractional_and_scaled_positions() {
        assert_eq!(fp1616_to_logical_px(286 << 16, 1.0), 286.0);
        assert_eq!(fp1616_to_logical_px(286 << 16, 2.0), 143.0);
        assert_eq!(fp1616_to_logical_px((3 << 16) + (1 << 15), 1.0), 3.5);
        assert_eq!(fp1616_to_logical_px(-((3 << 16) + (1 << 15)), 1.0), -3.5);
        assert_eq!(fp1616_to_logical_px(0, 1.0), 0.0);

        // Native 1100px witness: X=286, bed content origin=123, 2.05px/mm.
        let bed_x_mm = (fp1616_to_logical_px(286 << 16, 1.0) - 123.0) / 2.05;
        assert!((bed_x_mm - 79.512_195).abs() < 0.000_01);
    }
}
