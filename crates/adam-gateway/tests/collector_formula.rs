//! The arithmetic the OpenTelemetry Collector does to price a call (ADR-0058, "The collector prices"),
//! written here in `i64` exactly as OTTL evaluates it, so the design's claims about overflow and
//! rounding are checked by a test. The collector's statements themselves are proven in slice 6.
#![allow(clippy::unwrap_used, clippy::expect_used)]

/// A count above this is not a count; the gateway never sends one and the collector clamps it.
const MAX_TOKENS: i64 = 10_000_000;
/// The generator refuses a charged price above this (nano-USD per million tokens: USD 100 per million).
const MAX_PRICE: i64 = 100_000_000_000;

/// `(uncached x p_in + cached x p_cached + out x p_out + 999999) / 1000000`, every step checked.
fn cost_nano(
    prompt: i64,
    cached: i64,
    out: i64,
    p_in: i64,
    p_cached: i64,
    p_out: i64,
) -> Option<i64> {
    let (prompt, out) = (prompt.min(MAX_TOKENS), out.min(MAX_TOKENS));
    let uncached = prompt.checked_sub(cached)?;
    let total = uncached
        .checked_mul(p_in)?
        .checked_add(cached.checked_mul(p_cached)?)?
        .checked_add(out.checked_mul(p_out)?)?
        .checked_add(999_999)?;
    Some(total / 1_000_000)
}

/// The same, in `u128`, the reference.
fn reference(
    prompt: u128,
    cached: u128,
    out: u128,
    p_in: u128,
    p_cached: u128,
    p_out: u128,
) -> u128 {
    let total = (prompt - cached) * p_in + cached * p_cached + out * p_out;
    total.div_ceil(1_000_000)
}

#[test]
fn the_worst_case_fits_in_i64_with_headroom() {
    // Ten million input tokens, none cached, ten million output, both at the price cap.
    let worst =
        cost_nano(MAX_TOKENS, 0, MAX_TOKENS, MAX_PRICE, MAX_PRICE, MAX_PRICE).expect("no overflow");
    assert_eq!(worst, 2 * MAX_TOKENS * (MAX_PRICE / 1_000_000));
    // The widest intermediate: the three terms, plus the rounding term.
    let widest = (MAX_TOKENS * MAX_PRICE) * 3 + 999_999;
    assert!(
        widest < i64::MAX / 3,
        "a factor of three of headroom: {widest} against {}",
        i64::MAX
    );
}

#[test]
fn it_equals_the_reference_everywhere_it_is_defined() {
    let counts = [0_i64, 1, 2, 7, 999, 1_000, 123_456, 9_999_999, 10_000_000];
    let prices = [
        0_i64,
        1,
        9_000_000,
        390_000_000,
        1_170_000_000,
        14_250_000_000,
        MAX_PRICE,
    ];
    for &prompt in &counts {
        for &cached in counts.iter().filter(|c| **c <= prompt) {
            for &out in &counts {
                for &p_in in &prices {
                    for &p_out in &prices {
                        let p_cached = p_in / 30;
                        let got = cost_nano(prompt, cached, out, p_in, p_cached, p_out)
                            .expect("no overflow");
                        let want = reference(
                            prompt as u128,
                            cached as u128,
                            out as u128,
                            p_in as u128,
                            p_cached as u128,
                            p_out as u128,
                        );
                        assert_eq!(got as u128, want, "{prompt} {cached} {out} {p_in} {p_out}");
                    }
                }
            }
        }
    }
}

#[test]
fn the_total_is_rounded_up_once_to_a_whole_nano_usd() {
    // One output token at USD 1.17 per million is 1,170 nano-USD exactly.
    assert_eq!(cost_nano(0, 0, 1, 0, 0, 1_170_000_000), Some(1_170));
    // A price of 1 nano-USD per million: one token is a millionth of a nano-USD, charged one whole nano-USD, not zero.
    assert_eq!(cost_nano(0, 0, 1, 0, 0, 1), Some(1));
    // Two tokens are still one nano-USD (rounded once on the total), a million and one are two.
    assert_eq!(cost_nano(0, 0, 2, 0, 0, 1), Some(1));
    assert_eq!(cost_nano(0, 0, 1_000_001, 0, 0, 1), Some(2));
    // Nothing used, nothing owed.
    assert_eq!(cost_nano(0, 0, 0, MAX_PRICE, MAX_PRICE, MAX_PRICE), Some(0));
}

#[test]
fn the_example_of_the_adr_prices_the_stub_call() {
    // 1000 input tokens (400 cached) and 500 output at the charged example price (0.39, 0.0117, 1.17 USD per million).
    assert_eq!(
        cost_nano(1000, 400, 500, 390_000_000, 11_700_000, 1_170_000_000),
        Some(823_680)
    );
    // Rounded up to a micro-USD for the transitional column, as the collector's last statement does: 824.
    assert_eq!((823_680 + 999) / 1000, 824);
}

#[test]
fn a_count_over_the_bound_is_clamped_not_overflowed() {
    let clamped = cost_nano(
        i64::MAX / 4,
        0,
        i64::MAX / 4,
        MAX_PRICE,
        MAX_PRICE,
        MAX_PRICE,
    );
    assert_eq!(
        clamped,
        cost_nano(MAX_TOKENS, 0, MAX_TOKENS, MAX_PRICE, MAX_PRICE, MAX_PRICE)
    );
}

/// With cache writes priced apart (ADR-0058, amended 2026-12-02): `(prompt - cached - written) x p_in +
/// cached x p_cached + written x p_write + out x p_out`, rounded up once. Every step checked.
#[allow(clippy::too_many_arguments)]
fn cost_nano_with_writes(
    prompt: i64,
    cached: i64,
    written: i64,
    out: i64,
    p_in: i64,
    p_cached: i64,
    p_write: i64,
    p_out: i64,
) -> Option<i64> {
    let (prompt, out) = (prompt.min(MAX_TOKENS), out.min(MAX_TOKENS));
    let uncached = prompt.checked_sub(cached)?.checked_sub(written)?;
    let total = uncached
        .checked_mul(p_in)?
        .checked_add(cached.checked_mul(p_cached)?)?
        .checked_add(written.checked_mul(p_write)?)?
        .checked_add(out.checked_mul(p_out)?)?
        .checked_add(999_999)?;
    Some(total / 1_000_000)
}

#[test]
fn four_priced_terms_still_fit_in_i64_and_equal_the_reference() {
    let worst = cost_nano_with_writes(
        MAX_TOKENS, 0, MAX_TOKENS, MAX_TOKENS, MAX_PRICE, MAX_PRICE, MAX_PRICE, MAX_PRICE,
    )
    .expect("no overflow");
    assert!(worst > 0);
    // Four terms of at most 10^7 x 10^11 each: under half of i64::MAX, so a factor of two of headroom.
    const { assert!(4 * MAX_TOKENS * MAX_PRICE + 999_999 < i64::MAX / 2) };

    let counts = [0_i64, 1, 7, 1_000, 123_456, 10_000_000];
    let prices = [0_i64, 1, 11_700_000, 390_000_000, 487_500_000, MAX_PRICE];
    for &prompt in &counts {
        for &cached in counts.iter().filter(|c| **c <= prompt) {
            for &written in counts.iter().filter(|w| **w <= prompt - cached) {
                for &out in &counts {
                    for &p_in in &prices {
                        for &p_write in &prices {
                            let got = cost_nano_with_writes(
                                prompt,
                                cached,
                                written,
                                out,
                                p_in,
                                p_in / 30,
                                p_write,
                                1_170_000_000,
                            )
                            .expect("no overflow");
                            let want = ((prompt - cached - written) as u128 * p_in as u128
                                + cached as u128 * (p_in / 30) as u128
                                + written as u128 * p_write as u128
                                + out as u128 * 1_170_000_000)
                                .div_ceil(1_000_000);
                            assert_eq!(got as u128, want);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn an_anthropic_call_with_a_write_costs_more_than_the_same_call_priced_as_plain_input() {
    // The stub's Anthropic call: 1,000 input tokens, 400 read from the cache, 100 written to it, 500 output, at the
    // charged example prices (0.39 plain, 0.0117 read, 1.17 output USD per million) and a write at 1.25 times
    // the plain price (Anthropic's 5-minute write, as the ADR quotes it): 0.4875 USD per million.
    let with = cost_nano_with_writes(
        1000,
        400,
        100,
        500,
        390_000_000,
        11_700_000,
        487_500_000,
        1_170_000_000,
    );
    let without = cost_nano(1000, 400, 500, 390_000_000, 11_700_000, 1_170_000_000);
    assert_eq!(with, Some(833_430));
    assert_eq!(without, Some(823_680));
    // The difference is the write premium: 100 tokens x (0.4875 - 0.39) USD per million = 9,750 nano-USD, which
    // the collector would lose on every such call if it priced a write as plain input.
    assert_eq!(with.unwrap() - without.unwrap(), 9_750);
}
