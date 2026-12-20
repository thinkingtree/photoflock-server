//! Vectors as the format stores them (docs/format/encodings.md, "Vectors"): float16 values, and int8 values with a
//! scale.

use half::f16;

/// `values` as little-endian float16, narrowed with round-to-nearest-even.
pub fn encode_f16(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|value| f16::from_f32(*value).to_le_bytes()).collect()
}

/// `encode_f16`'s bytes back as 32-bit floats (exactly); None when they aren't whole float16 values.
pub fn decode_f16(data: &[u8]) -> Option<Vec<f32>> {
    if !data.len().is_multiple_of(2) {
        return None;
    }
    Some(data.as_chunks::<2>().0.iter().map(|pair| f16::from_le_bytes(*pair).to_f32()).collect())
}

/// A vector quantized to int8 as the apps do it: `scale = max(|v|) / 127` (1 when every value is 0), and each value
/// `clamp(round(v / scale), -127, 127)`, halves rounded away from zero.
pub fn quantize(values: &[f32]) -> (f32, Vec<i8>) {
    let largest = values.iter().fold(0f32, |largest, value| largest.max(value.abs()));
    let scale = if largest > 0.0 { largest / 127.0 } else { 1.0 };
    (scale, values.iter().map(|value| (value / scale).round().clamp(-127.0, 127.0) as i8).collect())
}

/// An int8 vector's bytes: the scale as a little-endian float32, then one signed byte per value.
pub fn encode_i8(values: &[f32]) -> Vec<u8> {
    let (scale, quantized) = quantize(values);
    let mut data = scale.to_le_bytes().to_vec();
    data.extend(quantized.iter().map(|value| *value as u8));
    data
}

/// `encode_i8`'s bytes back as floats (`value × scale`); None when they aren't a scale and `width` values.
pub fn decode_i8(data: &[u8], width: usize) -> Option<Vec<f32>> {
    if data.len() != 4 + width {
        return None;
    }
    let scale = f32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    Some(data[4..].iter().map(|byte| *byte as i8 as f32 * scale).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float16_matches_the_spec_examples() {
        assert_eq!(encode_f16(&[1.0, -1.0, 0.5, 0.0]), [0x00, 0x3c, 0x00, 0xbc, 0x00, 0x38, 0x00, 0x00]);
        assert_eq!(decode_f16(&[0x00, 0x3c, 0x00, 0xbc]), Some(vec![1.0, -1.0]));
        assert_eq!(decode_f16(&[0x00]), None);
        assert_eq!(encode_f16(&[1e6]), f16::INFINITY.to_le_bytes());
        // Narrowing rounds to nearest, ties to even: 1 + 2^-11 is halfway between 1 and the next float16, and goes to 1.
        assert_eq!(encode_f16(&[1.0 + 2f32.powi(-11)]), [0x00, 0x3c]);
        assert_eq!(encode_f16(&[1.0 + 3.0 * 2f32.powi(-11)]), [0x02, 0x3c]);
    }

    #[test]
    fn int8_quantizes_halves_away_from_zero_and_never_writes_minus_128() {
        let (scale, values) = quantize(&[127.0, -127.0, 0.5, -0.5, 0.0]);
        assert_eq!(scale, 1.0);
        assert_eq!(values, [127, -127, 1, -1, 0]);
        assert_eq!(quantize(&[0.0, 0.0]), (1.0, vec![0, 0]));
        assert_eq!(decode_i8(&encode_i8(&[2.0, -1.0]), 2).map(|v| v.len()), Some(2));
        assert_eq!(decode_i8(&[0, 0, 0], 0), None);
    }
}
