/// Fast, deterministic token estimator calibrated for code (TypeScript, Rust, SQL, JSON).
///
/// Code averages ~3.6 characters per BPE token across modern coding tokenizers;
/// counting punctuation/whitespace boundaries alongside length avoids both wild
/// under-estimates on dense symbols (`a.b(c,d)`) and heavy tokenizer startup latency.
#[must_use]
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let char_estimate = text.len().div_ceil(4);
    let punct_breaks = text
        .bytes()
        .filter(|b| {
            matches!(
                b,
                b'(' | b')' | b'{' | b'}' | b'[' | b']' | b'.' | b',' | b':' | b';' | b'\n'
            )
        })
        .count();
    char_estimate.max((text.len() + punct_breaks) / 4).max(1)
}

/// Computes signal-to-noise ratio (`relevant_tokens / total_tokens`), clamped to `[0.0, 1.0]`.
#[must_use]
pub fn signal_to_noise_ratio(relevant_tokens: usize, total_tokens: usize) -> f64 {
    if total_tokens == 0 {
        return 1.0;
    }
    (relevant_tokens as f64 / total_tokens as f64).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::{estimate_tokens, signal_to_noise_ratio};

    #[test]
    fn empty_text_is_zero_tokens() {
        assert_eq!(estimate_tokens(""), 0);
        assert!(estimate_tokens("export function f(x: number) { return x + 1; }") >= 10);
    }

    #[test]
    fn snr_clamps_cleanly() {
        assert!((signal_to_noise_ratio(600, 1000) - 0.6).abs() < 1e-9);
        assert!((signal_to_noise_ratio(0, 0) - 1.0).abs() < 1e-9);
    }
}
