//! `outputs.line_dt`: when each line of a chunk's text was on screen in full (its last
//! print, see `render::transcript`).
//!
//! One zigzag LEB128 varint per line: the line's offset from the chunk's `t` in whole
//! milliseconds, rounded up so that a seek lands on or just after the print, stored as the
//! change from the line before (the first line's from 0). Lines mostly arrive in order and
//! close together, so a line usually costs one byte. NULL when the times are unknown:
//! rows indexed before schema v4, and text whose lines no longer match them.

/// The column value for a chunk at `t` whose lines of `text` have the times `line_t`.
pub(crate) fn encode(t: f64, line_t: &[f64], text: &str) -> Option<Vec<u8>> {
    if line_t.is_empty() || line_t.len() != text.split('\n').count() {
        return None;
    }
    let mut out = Vec::with_capacity(line_t.len());
    let mut prev = 0i64;
    for &lt in line_t {
        // Saturating float-to-int cast: a nonsense time cannot wrap around.
        let ms = ((lt - t) * 1000.0).ceil() as i64;
        let d = ms.wrapping_sub(prev);
        prev = ms;
        let mut z = ((d << 1) ^ (d >> 63)) as u64;
        loop {
            let b = (z & 0x7f) as u8;
            z >>= 7;
            if z == 0 {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }
    Some(out)
}

/// The line times stored for a chunk at `t` with `lines` lines; `None` when there are none
/// or they do not fit.
pub(crate) fn decode(t: f64, blob: Option<&[u8]>, lines: usize) -> Option<Vec<f64>> {
    let blob = blob?;
    let mut out = Vec::with_capacity(lines);
    let (mut ms, mut z, mut shift) = (0i64, 0u64, 0u32);
    for &b in blob {
        if shift >= 64 {
            return None;
        }
        z |= u64::from(b & 0x7f) << shift;
        shift += 7;
        if b & 0x80 == 0 {
            let d = ((z >> 1) as i64) ^ -((z & 1) as i64);
            ms = ms.wrapping_add(d);
            out.push(t + ms as f64 / 1000.0);
            (z, shift) = (0, 0);
        }
    }
    (shift == 0 && out.len() == lines).then_some(out)
}

/// Seek position of line `i` of a chunk at `t`.
pub(crate) fn line_time(t: f64, times: Option<&[f64]>, i: usize) -> f64 {
    times.and_then(|ts| ts.get(i)).copied().unwrap_or(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_rounds_up_to_the_millisecond() {
        let t = 1000.25;
        let line_t = [t, t + 0.0004, t + 3.0, t - 1.5, t + 86_400.123];
        let blob = encode(t, &line_t, "a\nb\nc\nd\ne").unwrap();
        assert_eq!(blob.len(), 1 + 1 + 2 + 2 + 4, "{blob:?}");
        let back = decode(t, Some(&blob), 5).unwrap();
        for (want, got) in line_t.iter().zip(&back) {
            assert!(*got >= *want - 1e-9 && *got - *want < 0.001, "{want} -> {got}");
        }
    }

    #[test]
    fn unknown_or_mismatched_times_are_none() {
        assert_eq!(encode(0.0, &[], "a"), None);
        assert_eq!(encode(0.0, &[0.0], "a\nb"), None, "redaction joined or split lines");
        let blob = encode(0.0, &[0.0, 1.0], "a\nb").unwrap();
        assert_eq!(decode(0.0, None, 2), None);
        assert_eq!(decode(0.0, Some(&blob), 3), None, "the text changed since");
        assert_eq!(decode(0.0, Some(&[0x80]), 1), None, "truncated varint");
        assert_eq!(decode(0.0, Some(&[0xff; 11]), 1), None, "overlong varint");
        assert_eq!(line_time(5.0, None, 3), 5.0);
        assert_eq!(line_time(5.0, Some(&[5.0, 6.5]), 1), 6.5);
        assert_eq!(line_time(5.0, Some(&[5.0, 6.5]), 2), 5.0);
    }
}
