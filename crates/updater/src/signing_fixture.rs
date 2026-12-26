//! Small signed registry fixture for updater tests.
use crate::oci::{Registry, sha256_hex};
use crate::signature::signature_tag_for_digest;
use crate::signature::test_support::{generate_key_pair, sign_manifest_cosign};
use axum::{Router, extract::State, http::StatusCode, http::Uri, routing::get};
use jmodguard::db::ComponentRelease;
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// An expiry far past any test run.
pub const NOT_AFTER: &str = "2099-01-01T00:00:00Z";

pub fn signing() -> &'static SigningFixture {
    static FIXTURE: OnceLock<SigningFixture> = OnceLock::new();
    FIXTURE.get_or_init(SigningFixture::generate)
}

pub struct SigningFixture {
    pub public_pem: String,
    pub private_pem: String,
}

impl SigningFixture {
    pub fn generate() -> Self {
        let (public_pem, private_pem) = generate_key_pair();
        Self {
            public_pem,
            private_pem,
        }
    }

    pub fn sign(
        &self,
        objects: &mut HashMap<String, Vec<u8>>,
        component: &str,
        manifest_digest: &str,
        not_after: &str,
    ) {
        let (manifest, blobs) =
            sign_manifest_cosign(&self.private_pem, component, manifest_digest, not_after);
        let tag = signature_tag_for_digest(manifest_digest).expect("valid fixture manifest digest");
        objects.extend(blobs);
        objects.insert(tag, manifest);
    }
}

/// Adds a signed one-layer image of `release` and returns its manifest digest.
pub fn oci_image(
    objects: &mut HashMap<String, Vec<u8>>,
    release: &ComponentRelease,
    files: &[(impl AsRef<str>, &[u8])],
) -> String {
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(encoder);
    for (path, bytes) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        tar.append_data(&mut header, path.as_ref(), *bytes).unwrap();
    }
    let encoder = tar.into_inner().unwrap();
    let layer = encoder.finish().unwrap();
    let config = serde_json::to_vec(&json!({
        "architecture": "amd64",
        "os": "linux",
        "config": {"Labels": {
            "org.opencontainers.image.revision": release.source_sha,
            "io.jmodguard.release-id": release.release_id,
        }},
    }))
    .unwrap();
    let mut store = |bytes: Vec<u8>| {
        let digest = format!("sha256:{}", sha256_hex(&bytes));
        objects.insert(digest.clone(), bytes);
        digest
    };
    let manifest = json!({
        "schemaVersion": 2,
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "size": config.len(),
            "digest": store(config),
        },
        "layers": [{
            "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
            "size": layer.len(),
            "digest": store(layer),
        }],
    });
    let digest = store(serde_json::to_vec(&manifest).unwrap());
    signing().sign(objects, &release.component, &digest, NOT_AFTER);
    digest
}

type Objects = Arc<HashMap<String, Vec<u8>>>;

async fn object(State(objects): State<Objects>, uri: Uri) -> Result<Vec<u8>, StatusCode> {
    let name = uri.path().rsplit('/').next().unwrap_or("");
    objects.get(name).cloned().ok_or(StatusCode::NOT_FOUND)
}

pub async fn serve_registry(router: Router) -> (Registry, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = Registry::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (registry, server)
}

pub async fn serve_objects(
    objects: HashMap<String, Vec<u8>>,
) -> (Registry, tokio::task::JoinHandle<()>) {
    let objects = Arc::new(objects);
    serve_registry(Router::new().fallback(get(object)).with_state(objects)).await
}
