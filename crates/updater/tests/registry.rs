#![cfg(test)]
use axum::{
    Router,
    body::Body,
    extract::State,
    http::{StatusCode, Uri},
    response::Response,
    routing::get,
};
use jmodguard_updater::http_client_builder;
// The source modules compile with cfg(test), keeping fixture trust out of the
// normal library.
// Their own unit cases run in the library test target, not again here.
macro_rules! library_unit_tests {
    ($($item:item)*) => {};
}
#[path = "../src/oci.rs"]
pub mod oci;
#[path = "../src/signature.rs"]
pub mod signature;
#[path = "../src/signing_fixture.rs"]
pub mod signing_fixture;
use oci::Registry;
use serde_json::json;
use signature::signature_rejection_phrase;
use signing_fixture::{BadSignature, signature_not_after_far_future, signing};
use std::{collections::HashMap, io::Write, sync::Arc};

#[derive(Clone, Default)]
struct RegistryFixture {
    tag: String,
    objects: HashMap<String, Vec<u8>>,
}

async fn serve_object(State(fixture): State<Arc<RegistryFixture>>, uri: Uri) -> Response {
    let reference = uri.path().rsplit('/').next().unwrap_or("");
    let key = if reference == "latest" {
        &fixture.tag
    } else {
        reference
    };
    match fixture.objects.get(key) {
        Some(bytes) => Response::new(Body::from(bytes.clone())),
        None => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::empty())
            .unwrap(),
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{}", jmodguard_updater::oci::sha256_hex(bytes))
}

fn image(fixture: &mut RegistryFixture, source: char, binary: &[u8]) -> String {
    let component = "api";
    let sha = source.to_string().repeat(40);
    let config = serde_json::to_vec(&json!({
        "architecture":"amd64","os":"linux","config":{"Labels":{
            "io.jmodguard.component":component,"io.jmodguard.channel":"development",
            "io.jmodguard.release-id":format!("v1.0.{source}"),
            "io.jmodguard.published-at":"2026-09-23T00:00:00Z",
            "io.jmodguard.min-schema":"15","io.jmodguard.max-schema":"15",
            "io.jmodguard.result-schema":"15","io.jmodguard.min-api":"1",
            "io.jmodguard.max-api":"1","io.jmodguard.launcher-protocol":"1",
            "io.jmodguard.base-abi":"debian-trixie-amd64",
            "io.jmodguard.update-control":"3", "io.jmodguard.upgrade-min-core":"15",
            "io.jmodguard.upgrade-min-guild":"1", "io.jmodguard.guild-schema":"14",
            "io.jmodguard.launcher-revision":"7", "io.jmodguard.min-launcher-revision":"4",
            "org.opencontainers.image.revision":sha
        }}
    }))
    .unwrap();
    let mut tar_bytes = Vec::new();
    {
        let mut tar = tar::Builder::new(&mut tar_bytes);
        let mut header = tar::Header::new_gnu();
        header.set_size(binary.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        tar.append_data(&mut header, "usr/local/bin/jmodguard-api", binary)
            .unwrap();
        tar.finish().unwrap();
    }
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&tar_bytes).unwrap();
    let layer = encoder.finish().unwrap();
    let config_digest = digest(&config);
    let layer_digest = digest(&layer);
    let manifest=serde_json::to_vec(&json!({
        "schemaVersion":2,
        "config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":config_digest,"size":config.len()},
        "layers":[{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":layer_digest,"size":layer.len()}]
    })).unwrap();
    fixture.objects.insert(config_digest, config);
    fixture.objects.insert(layer_digest, layer);
    let manifest_digest = digest(&manifest);
    fixture.objects.insert(sha, manifest.clone());
    fixture.objects.insert(manifest_digest.clone(), manifest);
    signing().sign(
        &mut fixture.objects,
        component,
        &manifest_digest,
        &signature_not_after_far_future(),
    );
    manifest_digest
}

async fn serve(fixture: RegistryFixture) -> (Registry, tokio::task::JoinHandle<()>) {
    let router = Router::new()
        .fallback(get(serve_object))
        .with_state(Arc::new(fixture));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (Registry::new(&format!("http://{addr}")).unwrap(), server)
}

#[tokio::test]
async fn signature_policy_refuses_before_staging_download() {
    for (index, bad) in BadSignature::ALL.into_iter().enumerate() {
        let mut fixture = RegistryFixture::default();
        let source = char::from(b'a' + index as u8);
        let digest = image(&mut fixture, source, b"\x7fELFsigned");
        fixture.tag = digest.clone();
        // The same image is a valid release until its signature is damaged.
        let (registry, server) = serve(fixture.clone()).await;
        let release = registry.discover("api", "latest").await.unwrap();
        server.abort();
        signing().damage(&mut fixture.objects, "api", &digest, bad);
        if matches!(bad, BadSignature::Wrong) {
            let tag = jmodguard_updater::signature::signature_tag_for_digest(&digest).unwrap();
            let body: serde_json::Value = serde_json::from_slice(&fixture.objects[&tag]).unwrap();
            assert!(body.get("payloadType").is_none());
            assert!(
                body["layers"][0]["annotations"]["dev.cosignproject.cosign/signature"]
                    .as_str()
                    .is_some_and(|value| !value.is_empty())
            );
        }
        let (registry, server) = serve(fixture).await;
        for error in [
            registry.discover("api", "latest").await.unwrap_err(),
            registry
                .files(&release, &["usr/local/bin/jmodguard-api"])
                .await
                .unwrap_err(),
        ] {
            assert_eq!(error.to_string(), bad.phrase(), "{error:?}");
            assert_eq!(signature_rejection_phrase(&error), Some(bad.phrase()));
        }
        server.abort();
    }
}

#[test]
fn normal_library_rejects_the_test_signing_key() {
    let manifest = b"manifest-bytes";
    let digest = digest(manifest);
    let now = "2026-09-23T00:00:00Z".parse().unwrap();
    let fixture = signing();
    let envelope = signature::test_support::sign_manifest(
        &fixture.private_pem,
        &fixture.public_pem,
        "api",
        &digest,
        &signature_not_after_far_future(),
    );
    signature::verify_manifest_signature(
        "api",
        &digest,
        manifest,
        &envelope,
        now,
        signature::SignatureExpiry::Enforce,
    )
    .unwrap();
    // The linked crate is built without cfg(test), like the shipped updater.
    let error = jmodguard_updater::signature::verify_manifest_signature(
        "api",
        &digest,
        manifest,
        &envelope,
        now,
        jmodguard_updater::signature::SignatureExpiry::Enforce,
    )
    .unwrap_err();
    assert_eq!(
        jmodguard_updater::signature::signature_rejection_phrase(&error),
        Some("image signature used an untrusted key")
    );
}
