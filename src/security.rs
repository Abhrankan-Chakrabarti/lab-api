use axum::{extract::Query, http::StatusCode, response::IntoResponse, Json};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spdm_attest::doe::{
    build_get_measurements_doe_request, DoeFrame, DoeTransport, MockDoeTransport,
};
use spdm_attest::{verify_attestation, AttestationOptions, AttestationReport};
use std::time::Instant;
use stverify::{Signer, SigningKey, Verifier};

#[derive(Deserialize)]
pub struct SpdmDemoQuery {
    pub platform: Option<String>,
    pub tamper: Option<bool>,
}

#[derive(Serialize)]
pub struct SpdmDemoResponse {
    pub platform: String,
    pub doe_request_bytes: usize,
    pub doe_response_bytes: usize,
    pub quote_bytes: usize,
    pub nonce_hex: String,
    pub tamper_simulated: bool,
    pub elapsed_us: u128,
    pub report: AttestationReport,
}

#[derive(Deserialize)]
pub struct StverifyDemoRequest {
    pub payload: Option<String>,
    pub tamper: Option<bool>,
}

#[derive(Serialize)]
pub struct StverifyDemoResponse {
    pub verified: bool,
    pub tamper_simulated: bool,
    pub shard_name: &'static str,
    pub sha256_hex: String,
    pub pubkey_hex: String,
    pub signature_hex: String,
    pub manifest: String,
    pub elapsed_us: u128,
    pub message: String,
}

pub async fn spdm_demo_handler(Query(params): Query<SpdmDemoQuery>) -> impl IntoResponse {
    let platform = params
        .platform
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "NVIDIA-H100-SXM5-CC".to_string());
    let tamper = params.tamper.unwrap_or(false);

    let start = Instant::now();
    let mut nonce = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut nonce);

    let mut transport = MockDoeTransport::new(&platform);
    let doe_req = build_get_measurements_doe_request(nonce);
    let doe_resp = match transport.exchange(&doe_req) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };

    let quote_slice = match DoeFrame::decode_spdm(&doe_resp) {
        Ok(q) => q,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };

    let bundle = match transport.last_bundle {
        Some(b) => b,
        None => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "missing mock bundle" })),
            )
                .into_response();
        }
    };

    let mut golden = bundle.golden_manifest.clone();
    if tamper && !golden.measurements.is_empty() {
        golden.measurements[0].expected_hash =
            "0000000000000000000000000000000000000000000000000000000000000000".to_string();
    }

    let options = AttestationOptions {
        expected_nonce: Some(nonce),
        golden_manifest: Some(golden),
    };

    match verify_attestation(
        quote_slice,
        bundle.cert_chain_pem.as_bytes(),
        bundle.root_ca_pem.as_bytes(),
        &options,
    ) {
        Ok(report) => {
            let elapsed_us = start.elapsed().as_micros();
            (
                StatusCode::OK,
                Json(SpdmDemoResponse {
                    platform,
                    doe_request_bytes: doe_req.len(),
                    doe_response_bytes: doe_resp.len(),
                    quote_bytes: quote_slice.len(),
                    nonce_hex: hex::encode(nonce),
                    tamper_simulated: tamper,
                    elapsed_us,
                    report,
                }),
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub async fn stverify_demo_handler(Query(params): Query<StverifyDemoRequest>) -> impl IntoResponse {
    let payload_text = params
        .payload
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "llama-3-70b-tensor-shard-weights".to_string());
    let tamper = params.tamper.unwrap_or(false);

    let start = Instant::now();
    let mut csprng = rand::rngs::OsRng;
    let signing_key = SigningKey::generate(&mut csprng);
    let verifying_key = signing_key.verifying_key();

    // Construct valid safetensors framing (8-byte LE header len + JSON header + payload)
    let header_json = br#"{"weight":{"dtype":"F16","shape":[4,4],"data_offsets":[0,32]}}"#;
    let mut shard_bytes = Vec::new();
    shard_bytes.extend_from_slice(&(header_json.len() as u64).to_le_bytes());
    shard_bytes.extend_from_slice(header_json);
    shard_bytes.extend_from_slice(payload_text.as_bytes());

    let digest: [u8; 32] = Sha256::digest(&shard_bytes).into();
    let sha256_hex = hex::encode(digest);
    let shard_name = "model-00001-of-00001.safetensors";
    let manifest = format!("{}  {}\n", sha256_hex, shard_name);

    let sig = signing_key.sign(manifest.as_bytes());
    let mut verify_target = manifest.as_bytes().to_vec();
    if tamper && !verify_target.is_empty() {
        verify_target[0] ^= 0x01;
    }

    let verified = verifying_key.verify(&verify_target, &sig).is_ok();
    let elapsed_us = start.elapsed().as_micros();

    (
        StatusCode::OK,
        Json(StverifyDemoResponse {
            verified,
            tamper_simulated: tamper,
            shard_name,
            sha256_hex,
            pubkey_hex: hex::encode(verifying_key.to_bytes()),
            signature_hex: hex::encode(sig.to_bytes()),
            manifest: manifest.trim_end().to_string(),
            elapsed_us,
            message: if verified {
                "[OK] VERIFIED: Ed25519 manifest signature & SHA-256 framing valid".to_string()
            } else {
                "[FAIL] SHARD MISMATCH: Ed25519 manifest signature verification failed".to_string()
            },
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::to_bytes, body::Body, http::Request, routing::get, Router};
    use tower::ServiceExt;

    fn security_test_app() -> Router {
        Router::new()
            .route("/v1/security/spdm-demo", get(spdm_demo_handler))
            .route("/v1/security/stverify-demo", get(stverify_demo_handler))
    }

    #[tokio::test]
    async fn spdm_demo_valid_attestation_succeeds() {
        let resp = security_test_app()
            .oneshot(
                Request::builder()
                    .uri("/v1/security/spdm-demo")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["tamper_simulated"], false);
        assert_eq!(json["report"]["success"], true);
        assert_eq!(json["report"]["nonce_verified"], true);
        assert_eq!(json["report"]["signature_verified"], true);
        assert_eq!(json["report"]["cert_chain_verified"], true);
    }

    #[tokio::test]
    async fn spdm_demo_tampered_golden_fails_attestation() {
        let resp = security_test_app()
            .oneshot(
                Request::builder()
                    .uri("/v1/security/spdm-demo?tamper=true")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["tamper_simulated"], true);
        assert_eq!(json["report"]["success"], false);
    }

    #[tokio::test]
    async fn stverify_demo_valid_shard_succeeds() {
        let resp = security_test_app()
            .oneshot(
                Request::builder()
                    .uri("/v1/security/stverify-demo")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["verified"], true);
        assert_eq!(json["tamper_simulated"], false);
    }

    #[tokio::test]
    async fn stverify_demo_tampered_shard_fails() {
        let resp = security_test_app()
            .oneshot(
                Request::builder()
                    .uri("/v1/security/stverify-demo?tamper=true")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["verified"], false);
        assert_eq!(json["tamper_simulated"], true);
    }
}
