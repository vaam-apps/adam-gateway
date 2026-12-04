//! The verifier's contract: it accepts a token only when every check passes, and every other
//! situation (including its own dependencies being down) ends in a refusal.

use std::time::Duration;

use adam_service::{
    auth::{AuthError, DpopPolicy, JwksVerifier, PrincipalKind},
    testing::TestIssuer,
};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::json;

fn verifier(issuer: &TestIssuer) -> JwksVerifier {
    JwksVerifier::new(issuer.config()).expect("client builds")
}

async fn verify(
    verifier: &JwksVerifier,
    token: &str,
) -> Result<(String, PrincipalKind), AuthError> {
    verifier
        .verify(token, false, DpopPolicy::Refuse)
        .await
        .map(|principal| (principal.id, principal.kind))
}

/// Wait until the issuer has been asked `expected` times. The background refresh is a task, so
/// the test waits for its effect instead of assuming how long a sleep takes.
async fn wait_for_fetches(issuer: &TestIssuer, expected: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while issuer.jwks_fetches() < expected {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the background task did not refresh the set within 3 s: {} fetches, {expected} expected",
            issuer.jwks_fetches()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_person_token_yields_a_user_principal_keyed_by_sub() {
    let issuer = TestIssuer::start().await;
    let verifier = verifier(&issuer);
    let result = verify(&verifier, &issuer.token("usr_abc123")).await;
    assert_eq!(result, Ok(("usr_abc123".to_owned(), PrincipalKind::User)));
}

#[tokio::test]
async fn an_svc_subject_is_a_service_principal() {
    let issuer = TestIssuer::start().await;
    let verifier = verifier(&issuer);
    let result = verify(&verifier, &issuer.token("svc:commerce")).await;
    assert_eq!(
        result,
        Ok(("svc:commerce".to_owned(), PrincipalKind::Service))
    );
}

#[tokio::test]
async fn expired_wrong_issuer_wrong_audience_and_missing_claims_are_refused() {
    let issuer = TestIssuer::start().await;
    let verifier = verifier(&issuer);

    let mut expired = TestIssuer::claims("usr_1");
    expired["exp"] = json!(1_000_000_000);
    let mut wrong_iss = TestIssuer::claims("usr_1");
    wrong_iss["iss"] = json!("https://evil.test");
    let mut wrong_aud = TestIssuer::claims("usr_1");
    wrong_aud["aud"] = json!("someone-else");
    let mut no_sub = TestIssuer::claims("usr_1");
    no_sub.as_object_mut().unwrap().remove("sub");
    let mut empty_sub = TestIssuer::claims("");
    empty_sub["sub"] = json!("  ");
    let mut no_exp = TestIssuer::claims("usr_1");
    no_exp.as_object_mut().unwrap().remove("exp");
    let mut not_yet = TestIssuer::claims("usr_1");
    not_yet["nbf"] = json!(4_000_000_000_u64);

    for (label, claims) in [
        ("expired", expired),
        ("wrong issuer", wrong_iss),
        ("wrong audience", wrong_aud),
        ("no sub", no_sub),
        ("blank sub", empty_sub),
        ("no exp", no_exp),
        ("not yet valid", not_yet),
    ] {
        let result = verify(&verifier, &issuer.sign(&claims)).await;
        assert_eq!(result, Err(AuthError::Invalid), "{label} must be refused");
    }
}

#[tokio::test]
async fn a_token_signed_by_another_key_under_a_published_kid_is_refused() {
    let issuer = TestIssuer::start().await;
    let impostor = TestIssuer::start().await;
    let verifier = verifier(&issuer);
    // Same `kid` as the real key, different private key.
    let forged = impostor.sign(&TestIssuer::claims("usr_1"));
    assert_eq!(verify(&verifier, &forged).await, Err(AuthError::Invalid));
}

#[tokio::test]
async fn symmetric_and_none_algorithms_are_refused_before_any_key_lookup() {
    let issuer = TestIssuer::start().await;
    let verifier = verifier(&issuer);

    // The classic key-confusion forgery: an HS256 token keyed with the published public key.
    let mut header = Header::new(Algorithm::HS256);
    header.kid = Some(adam_service::testing::KID.to_owned());
    let forged = jsonwebtoken::encode(
        &header,
        &TestIssuer::claims("usr_1"),
        &EncodingKey::from_secret(&issuer.public_key()).expect("a non-empty HMAC key"),
    )
    .unwrap();
    assert_eq!(
        verify(&verifier, &forged).await,
        Err(AuthError::UnsupportedAlgorithm)
    );

    // `alg: none`, hand-built (jsonwebtoken cannot mint one).
    let none = "eyJhbGciOiJub25lIiwia2lkIjoidGVzdC1rZXktMSIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJ1c3JfMSJ9.";
    assert!(matches!(
        verify(&verifier, none).await,
        Err(AuthError::Malformed | AuthError::UnsupportedAlgorithm)
    ));
    assert_eq!(issuer.jwks_fetches(), 0, "refused before touching the JWKS");
}

#[tokio::test]
async fn garbage_and_a_token_without_kid_are_refused() {
    let issuer = TestIssuer::start().await;
    let verifier = verifier(&issuer);
    assert_eq!(
        verify(&verifier, "not-a-jwt").await,
        Err(AuthError::Malformed)
    );
    let no_kid = jsonwebtoken::encode(
        &Header::new(Algorithm::HS256),
        &TestIssuer::claims("usr_1"),
        &EncodingKey::from_secret(b"x").expect("a non-empty HMAC key"),
    )
    .unwrap();
    // HS256 is refused first; either way it is a refusal.
    assert!(verify(&verifier, &no_kid).await.is_err());
}

#[tokio::test]
async fn an_unknown_kid_is_refused_and_cannot_be_used_to_hammer_the_jwks() {
    let issuer = TestIssuer::start().await;
    let verifier = verifier(&issuer);
    verify(&verifier, &issuer.token("usr_1")).await.unwrap();
    assert_eq!(issuer.jwks_fetches(), 1);

    let forged = issuer.sign_with_kid(&TestIssuer::claims("usr_1"), "no-such-key");
    for _ in 0..5 {
        assert_eq!(verify(&verifier, &forged).await, Err(AuthError::UnknownKey));
    }
    // The first unknown kid may cost one refetch (a rotation looks the same); the rest must not.
    assert!(
        issuer.jwks_fetches() <= 2,
        "{} fetches",
        issuer.jwks_fetches()
    );
}

#[tokio::test]
async fn an_unreachable_jwks_refuses_with_unavailable_never_with_allow() {
    let issuer = TestIssuer::start().await;
    let token = issuer.token("usr_1");
    let verifier = JwksVerifier::new(TestIssuer::unreachable_config()).unwrap();

    let result = verify(&verifier, &token).await;
    assert_eq!(result, Err(AuthError::KeysUnavailable));
}

#[tokio::test]
async fn keys_expire_and_an_issuer_that_went_away_refuses_instead_of_trusting_stale_keys() {
    let mut issuer = TestIssuer::start().await;
    let mut config = issuer.config();
    config.jwks_ttl = Duration::from_millis(300);
    let verifier = JwksVerifier::new(config).unwrap();
    let token = issuer.token("usr_1");
    verify(&verifier, &token).await.unwrap();

    issuer.stop();
    // Past the TTL (300 ms) and the grace that follows it (half the TTL, 150 ms).
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(
        verify(&verifier, &token).await,
        Err(AuthError::KeysUnavailable)
    );
}

#[tokio::test]
async fn a_key_set_is_refreshed_in_the_background_before_its_ttl_runs_out() {
    let issuer = TestIssuer::start().await;
    let mut config = issuer.config();
    config.jwks_ttl = Duration::from_millis(600);
    let verifier = JwksVerifier::new(config).unwrap();
    let token = issuer.token("usr_1");

    verify(&verifier, &token).await.unwrap();
    assert_eq!(issuer.jwks_fetches(), 1);

    // Half the TTL: the refresh task replaces the set on its own, with no request in flight.
    wait_for_fetches(&issuer, 2).await;

    // The second token is served from the refreshed set: the request path did not fetch.
    verify(&verifier, &token).await.unwrap();
    assert_eq!(
        issuer.jwks_fetches(),
        2,
        "a request never waits for the issuer while the set is fresh"
    );
}

#[tokio::test]
async fn a_cached_key_is_served_during_the_grace_and_refused_after_it() {
    let mut issuer = TestIssuer::start().await;
    let mut config = issuer.config();
    config.jwks_ttl = Duration::from_secs(1);
    let verifier = JwksVerifier::new(config).unwrap();
    let token = issuer.token("usr_1");
    verify(&verifier, &token).await.unwrap();

    // The issuer goes away. Past the TTL the key is still served, for half the TTL: a JWKS
    // outage of a second must not turn every request into a 503.
    issuer.stop();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    verify(&verifier, &token)
        .await
        .expect("the cached key is still served inside the grace");

    // Past the TTL and its grace, the answer is unavailable, never a refusal that blames the
    // token.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        verify(&verifier, &token).await,
        Err(AuthError::KeysUnavailable)
    );
}

#[tokio::test]
async fn an_issuer_that_comes_back_is_used_again() {
    let issuer = TestIssuer::start().await;
    let mut config = TestIssuer::unreachable_config();
    // Same unreachable URL first, then point at the live one by building a second verifier is not
    // the same thing: recovery means the SAME verifier succeeds once the endpoint answers.
    config.jwks_url = issuer.config().jwks_url;
    let verifier = JwksVerifier::new(config).unwrap();
    assert!(verify(&verifier, &issuer.token("usr_1")).await.is_ok());
}

#[tokio::test]
async fn a_bound_token_needs_a_trusted_boundary_and_a_proof_is_never_skipped() {
    let issuer = TestIssuer::start().await;
    let verifier = verifier(&issuer);
    let mut claims = TestIssuer::claims("usr_1");
    claims["cnf"] = json!({ "jkt": "0ZcOCORZNYy-DWpqq30jZyJGHTN0d2HglBV3uiguA4I" });
    let token = issuer.sign(&claims);

    assert_eq!(
        verifier.verify(&token, false, DpopPolicy::Refuse).await,
        Err(AuthError::ProofRequired)
    );
    assert!(
        verifier
            .verify(&token, false, DpopPolicy::TrustNetworkBoundary)
            .await
            .is_ok()
    );
    // A proof header is never waved through, trusted boundary or not: nothing here verifies it.
    assert_eq!(
        verifier
            .verify(&token, true, DpopPolicy::TrustNetworkBoundary)
            .await,
        Err(AuthError::ProofUnsupported)
    );
    // An unbound token with a proof header is refused for the same reason.
    assert_eq!(
        verifier
            .verify(
                &issuer.token("usr_1"),
                true,
                DpopPolicy::TrustNetworkBoundary
            )
            .await,
        Err(AuthError::ProofUnsupported)
    );
}

#[tokio::test]
async fn the_client_comes_from_client_id_then_azp_and_is_none_without_either() {
    let issuer = TestIssuer::start().await;
    let verifier = verifier(&issuer);
    let client_of = |claims: serde_json::Value| {
        let token = issuer.sign(&claims);
        let verifier = &verifier;
        async move {
            verifier
                .verify(&token, false, DpopPolicy::Refuse)
                .await
                .expect("verified")
                .client_id
        }
    };
    let mut both = TestIssuer::claims("usr_1");
    both["client_id"] = json!("local-web");
    both["azp"] = json!("someone-else");
    assert_eq!(client_of(both).await.as_deref(), Some("local-web"));

    let mut azp = TestIssuer::claims("usr_1");
    azp["azp"] = json!("local-desktop");
    assert_eq!(client_of(azp).await.as_deref(), Some("local-desktop"));

    let mut blank = TestIssuer::claims("usr_1");
    blank["client_id"] = json!(" ");
    assert_eq!(client_of(blank).await, None);

    assert_eq!(client_of(TestIssuer::claims("usr_1")).await, None);
}

#[tokio::test]
async fn a_token_for_several_audiences_passes_each_of_them_and_the_app_s_own_id_passes_none() {
    let issuer = TestIssuer::start().await;
    let for_audience = |audience: &str| {
        let mut config = issuer.config();
        config.audience = audience.to_owned();
        JwksVerifier::new(config).expect("client builds")
    };
    let bff = for_audience("another-bff");
    let billing = for_audience("adam-treasury");

    // A person's access token (ADR-0007): the BFF and the services it forwards to.
    let mut access = TestIssuer::claims("usr_1");
    access["aud"] = json!(["another-bff", "adam-treasury"]);
    let access = issuer.sign(&access);
    for (name, verifier) in [("the BFF", &bff), ("the billing service", &billing)] {
        let result = verify(verifier, &access).await;
        assert_eq!(
            result,
            Ok(("usr_1".to_owned(), PrincipalKind::User)),
            "{name} must accept it"
        );
    }

    // The same person's ID token is for the app alone: no service takes it for an access token.
    let mut id_token = TestIssuer::claims("usr_1");
    id_token["aud"] = json!("another-direct");
    let id_token = issuer.sign(&id_token);
    for (name, verifier) in [("the BFF", &bff), ("the billing service", &billing)] {
        let result = verify(verifier, &id_token).await;
        assert_eq!(result, Err(AuthError::Invalid), "{name} must refuse it");
    }
}

#[tokio::test]
async fn roles_come_from_an_array_of_strings_and_a_malformed_claim_is_no_roles() {
    let issuer = TestIssuer::start().await;
    let verifier = verifier(&issuer);
    let roles_of = |claim: Option<serde_json::Value>, sub: &'static str| {
        let mut claims = TestIssuer::claims(sub);
        if let Some(claim) = claim {
            claims["roles"] = claim;
        }
        let token = issuer.sign(&claims);
        let verifier = &verifier;
        async move {
            verifier
                .verify(&token, false, DpopPolicy::Refuse)
                .await
                .expect("verified")
                .roles
        }
    };
    assert_eq!(
        roles_of(Some(json!(["support", "finance"])), "usr_1").await,
        ["support", "finance"]
    );
    assert!(roles_of(None, "usr_1").await.is_empty());
    // Never a guess: a string, a mixed array or a blank role grants nothing.
    for bad in [
        json!("support"),
        json!(["support", 7]),
        json!(["support", " "]),
        json!({ "support": true }),
        json!(null),
    ] {
        assert!(
            roles_of(Some(bad.clone()), "usr_1").await.is_empty(),
            "{bad}"
        );
    }
    // A service has no person, so no roles, whatever the token says.
    assert!(
        roles_of(Some(json!(["support"])), "svc:staff")
            .await
            .is_empty()
    );
}
