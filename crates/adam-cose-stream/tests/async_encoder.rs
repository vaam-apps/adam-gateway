//! The encoder that may wait (a keystore, a prompt) writes the same bytes as the one that answers at once, in both modes.

use std::convert::Infallible;

use adam_cose_stream::{Alg, Params, encode_stream, encode_stream_with};
use ring::signature::Ed25519KeyPair;

fn key() -> Ed25519KeyPair {
    // a fixed test seed: Ed25519 is deterministic, so the two encoders can be compared byte for byte
    Ed25519KeyPair::from_seed_unchecked(&[9u8; 32]).expect("a seed")
}

/// Drive a future that never really waits.
fn ready<T>(future: impl Future<Output = T>) -> T {
    let mut future = std::pin::pin!(future);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    match future.as_mut().poll(&mut cx) {
        std::task::Poll::Ready(v) => v,
        std::task::Poll::Pending => panic!("pending"),
    }
}

#[test]
fn the_waiting_encoder_writes_the_same_bytes_in_both_modes() {
    let k = key();
    for (data, chunk) in [(vec![1u8; 100], None), (vec![2u8; 2500], Some(1000))] {
        let params = Params {
            alg: Alg::Ed25519,
            method: "POST",
            path: "/v1/responses",
            content_type: "application/json",
            exp: 1_795_000_060,
            chunk,
        };
        let now = encode_stream(
            &|m| k.sign(m).as_ref().to_vec(),
            [3; 8],
            [4; 16],
            [5; 16],
            &params,
            &data,
        );
        let later = ready(encode_stream_with(
            |m: Vec<u8>| std::future::ready(Ok::<_, Infallible>(k.sign(&m).as_ref().to_vec())),
            [3; 8],
            [4; 16],
            [5; 16],
            &params,
            &data,
        ))
        .unwrap();
        assert_eq!(now.body, later.body);
        assert_eq!(now.media_type, later.media_type);
    }
}

#[test]
fn a_signer_that_fails_ends_the_encoding_with_its_error() {
    let params = Params {
        alg: Alg::Ed25519,
        method: "POST",
        path: "/p",
        content_type: "application/json",
        exp: 1,
        chunk: None,
    };
    let out = ready(encode_stream_with(
        |_m: Vec<u8>| std::future::ready(Err::<Vec<u8>, &str>("locked")),
        [0; 8],
        [0; 16],
        [0; 16],
        &params,
        b"x",
    ));
    assert_eq!(out.err(), Some("locked"));
}
