//! Scoped WebUI publication using a Bunny Storage Zone password. This never
//! calls the account API or recursively deletes a Storage directory.
use crate::http_client_builder;
use crate::oci::{Registry, VerifiedReleaseLayer, sha256_hex};
use anyhow::{Context, Result, ensure};
use jmodguard::db::{ComponentRelease, UpdateControl};
use reqwest::StatusCode;
use std::time::Duration;

const ROOT_HTML: &str = "index.html";
const ADMIN_HTML: &str = "administration/index.html";
const SHARED_ASSETS: [&str; 2] = ["style.css", "administration.js"];
const LEGACY_DASHBOARD: &str = "app.js";
const SPLIT_DASHBOARD: &str = "workspace.js";
const RUNTIME: &str = "webui-runtime.js";
const SELECTED_ASSETS: [&str; 3] = [LEGACY_DASHBOARD, SPLIT_DASHBOARD, RUNTIME];

pub enum ReleaseVerification {
    Mismatch,
    Verified {
        root_hash: String,
        admin_hash: String,
    },
}

/// Expected package metadata for one installed WebUI release.
#[derive(Default)]
pub struct InstalledWebuiInventory(Option<(ComponentRelease, Vec<ExpectedFile>)>);

struct ExpectedFile {
    path: String,
    len: usize,
    hash: String,
}

pub struct Storage {
    http: reqwest::Client,
    root: String,
    password: String,
}

impl Storage {
    pub fn new(hostname: &str, zone: &str, password: &str) -> Result<Self> {
        ensure!(
            hostname == "storage.bunnycdn.com" || hostname.ends_with(".storage.bunnycdn.com"),
            "invalid Bunny Storage hostname"
        );
        ensure!(
            !zone.is_empty() && zone.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'),
            "invalid Bunny Storage zone"
        );
        ensure!(!password.is_empty(), "Bunny Storage password is missing");
        Ok(Self {
            http: http_client_builder()
                .timeout(Duration::from_secs(30))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            root: format!("https://{hostname}/{zone}"),
            password: password.to_owned(),
        })
    }

    fn url(&self, path: &str) -> Result<String> {
        ensure!(
            is_managed(path),
            "Storage path is outside managed WebUI files"
        );
        Ok(format!("{}/{}", self.root, path))
    }

    pub async fn get(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let response = self
            .http
            .get(self.url(path)?)
            .header("AccessKey", &self.password)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let mut response = response
            .error_for_status()
            .map_err(reqwest::Error::without_url)?;
        let mut out = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)?
        {
            ensure!(
                out.len().saturating_add(chunk.len()) <= 32 * 1024 * 1024,
                "Storage object too large"
            );
            out.extend_from_slice(&chunk);
        }
        Ok(Some(out))
    }

    pub async fn put_verified(&self, path: &str, data: &[u8], content_type: &str) -> Result<()> {
        ensure!(data.len() <= 32 * 1024 * 1024, "WebUI object too large");
        let hash = sha256_hex(data);
        self.http
            .put(self.url(path)?)
            .header("AccessKey", &self.password)
            .header("Checksum", hash.to_ascii_uppercase())
            .header("Content-Type", content_type)
            .body(data.to_vec())
            .send()
            .await
            .map_err(reqwest::Error::without_url)?
            .error_for_status()
            .map_err(reqwest::Error::without_url)?;
        let stored = self
            .get(path)
            .await?
            .context("uploaded WebUI object is missing")?;
        ensure!(
            sha256_hex(&stored) == hash,
            "uploaded WebUI object did not verify"
        );
        Ok(())
    }

    pub async fn delete(&self, path: &str) -> Result<()> {
        ensure!(
            path.starts_with("assets/releases/"),
            "only immutable managed assets may be pruned"
        );
        let response = self
            .http
            .delete(self.url(path)?)
            .header("AccessKey", &self.password)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        ensure!(
            response.status().is_success() || response.status() == StatusCode::NOT_FOUND,
            "Storage DELETE failed: {}",
            response.status()
        );
        Ok(())
    }

    /// Upload immutable files first, then administration HTML, then root HTML
    /// last. On a switching error, restore only the exact HTML files that we
    /// read before publication and leave old managed assets intact.
    pub async fn publish(
        &self,
        registry: &Registry,
        release: &ComponentRelease,
    ) -> Result<Vec<String>> {
        let paths = ReleasePaths::new(release)?;
        let layer = registry.release_layer(release, &paths.requested()).await?;
        let files = paths.read(layer).await?;
        let old_root = self.get(ROOT_HTML).await?;
        let old_admin = self.get(ADMIN_HTML).await?;
        let assets = &files[2..];
        for (asset, body) in assets {
            let mime = if asset.ends_with(".css") {
                "text/css; charset=utf-8"
            } else {
                "text/javascript; charset=utf-8"
            };
            self.put_verified(asset, body, mime).await?;
        }
        let switched = async {
            self.put_verified(ADMIN_HTML, &files[1].1, "text/html; charset=utf-8")
                .await?;
            self.put_verified(ROOT_HTML, &files[0].1, "text/html; charset=utf-8")
                .await?;
            Ok::<(), anyhow::Error>(())
        }
        .await;
        if let Err(error) = switched {
            let recovery = self.restore_html(ROOT_HTML, old_root).await;
            let admin_recovery = self.restore_html(ADMIN_HTML, old_admin).await;
            if let Err(recovery_error) = recovery.and(admin_recovery) {
                return Err(
                    error.context(format!("HTML restoration also failed: {recovery_error:#}"))
                );
            }
            return Err(error);
        }
        Ok(assets.iter().map(|(path, _)| path.clone()).collect())
    }

    /// Reconcile a response lost after the HTML switch. Adoption requires all
    /// stored files to match the digest-pinned public release package.
    pub async fn verify_release(
        &self,
        registry: &Registry,
        release: &ComponentRelease,
    ) -> Result<ReleaseVerification> {
        let paths = ReleasePaths::new(release)?;
        let layer = registry.release_layer(release, &paths.requested()).await?;
        self.compare_release(&paths.read(layer).await?).await
    }

    /// Re-check the Storage files of the durably installed release. As with
    /// launcher boot repair, the signature must still verify, but
    /// `io.jmodguard.not-after` does not block this re-read.
    pub async fn verify_installed_release(
        &self,
        registry: &Registry,
        control: &UpdateControl,
        release: &ComponentRelease,
    ) -> Result<ReleaseVerification> {
        let paths = ReleasePaths::new(release)?;
        let layer = registry
            .installed_layer(control, release, &paths.requested())
            .await?;
        self.compare_release(&paths.read(layer).await?).await
    }

    /// Reconfirm installed identity and current registry trust, then compare
    /// freshly read Storage bytes with the expected package inventory.
    pub async fn verify_installed_release_cached(
        &self,
        registry: &Registry,
        control: &UpdateControl,
        release: &ComponentRelease,
        inventory: &mut InstalledWebuiInventory,
    ) -> Result<ReleaseVerification> {
        // Leave no warm entry if trust confirmation fails or is cancelled.
        let cached = inventory.0.take().filter(|(cached, _)| cached == release);
        let paths = ReleasePaths::new(release)?;
        let layer = registry
            .installed_layer(control, release, &paths.requested())
            .await?;
        let expected = match cached {
            Some(entry) => entry,
            None => {
                let files = paths
                    .read(layer)
                    .await?
                    .into_iter()
                    .map(|(path, body)| ExpectedFile {
                        path,
                        len: body.len(),
                        hash: sha256_hex(&body),
                    })
                    .collect();
                (release.clone(), files)
            }
        };
        let (_, files) = inventory.0.insert(expected);
        for file in files.iter() {
            let Some(actual) = self.get(&file.path).await? else {
                return Ok(ReleaseVerification::Mismatch);
            };
            if actual.len() != file.len || sha256_hex(&actual) != file.hash {
                return Ok(ReleaseVerification::Mismatch);
            }
        }
        Ok(ReleaseVerification::Verified {
            root_hash: files[0].hash.clone(),
            admin_hash: files[1].hash.clone(),
        })
    }

    async fn compare_release(&self, expected: &[(String, Vec<u8>)]) -> Result<ReleaseVerification> {
        for (path, expected_bytes) in expected {
            if self.get(path).await?.as_ref() != Some(expected_bytes) {
                return Ok(ReleaseVerification::Mismatch);
            }
        }
        Ok(ReleaseVerification::Verified {
            root_hash: sha256_hex(&expected[0].1),
            admin_hash: sha256_hex(&expected[1].1),
        })
    }

    async fn restore_html(&self, path: &str, previous: Option<Vec<u8>>) -> Result<()> {
        if let Some(bytes) = previous {
            self.put_verified(path, &bytes, "text/html; charset=utf-8")
                .await
        } else {
            // Only a file known absent before the switch may be removed.
            let response = self
                .http
                .delete(self.url(path)?)
                .header("AccessKey", &self.password)
                .send()
                .await
                .map_err(reqwest::Error::without_url)?;
            ensure!(
                response.status().is_success() || response.status() == StatusCode::NOT_FOUND,
                "Storage HTML restore failed"
            );
            Ok(())
        }
    }

    pub async fn prune_release(&self, source_sha: &str) -> Result<()> {
        ensure!(
            source_sha.len() == 40 && source_sha.bytes().all(|c| c.is_ascii_hexdigit()),
            "invalid managed WebUI SHA"
        );
        let prefix = format!("assets/releases/{source_sha}/");
        for file in SHARED_ASSETS.into_iter().chain(SELECTED_ASSETS) {
            self.delete(&format!("{prefix}{file}")).await?;
        }
        Ok(())
    }
}

/// The first four files are common to both package layouts. The final three
/// are selected by the signed archive's inventory.
struct ReleasePaths {
    prefix: String,
    destinations: Vec<String>,
    archive: Vec<String>,
}

impl ReleasePaths {
    fn new(release: &ComponentRelease) -> Result<Self> {
        ensure!(release.component == "webui", "not a WebUI release");
        let prefix = format!("assets/releases/{}/", release.source_sha);
        let destinations: Vec<_> = [ROOT_HTML.to_owned(), ADMIN_HTML.to_owned()]
            .into_iter()
            .chain(
                SHARED_ASSETS
                    .into_iter()
                    .chain(SELECTED_ASSETS)
                    .map(|name| format!("{prefix}{name}")),
            )
            .collect();
        let archive = destinations
            .iter()
            .map(|path| format!("webui/{path}"))
            .collect();
        Ok(Self {
            prefix,
            destinations,
            archive,
        })
    }

    fn requested(&self) -> Vec<&str> {
        self.archive.iter().map(String::as_str).collect()
    }

    async fn read(&self, layer: VerifiedReleaseLayer<'_>) -> Result<Vec<(String, Vec<u8>)>> {
        let requested = self.requested();
        let (required, optional) = requested.split_at(2 + SHARED_ASSETS.len());
        let mut files = layer.read_with_optional(required, optional).await?;
        let dashboard = match (
            files.contains_key(optional[0]),
            files.contains_key(optional[1]),
            files.contains_key(optional[2]),
        ) {
            (true, false, false) => LEGACY_DASHBOARD,
            (false, true, true) => SPLIT_DASHBOARD,
            _ => anyhow::bail!("invalid WebUI package layout"),
        };
        for (html, script) in [(required[0], dashboard), (required[1], "administration.js")] {
            let content = std::str::from_utf8(&files[html])?;
            let contains = |name| content.contains(&format!("/{}{name}", self.prefix));
            ensure!(
                contains(script)
                    && contains("style.css")
                    && (contains(RUNTIME) == (dashboard == SPLIT_DASHBOARD)),
                "{html} does not reference this release's assets"
            );
        }
        Ok(self
            .destinations
            .iter()
            .zip(&self.archive)
            .filter_map(|(path, source)| files.remove(source).map(|bytes| (path.clone(), bytes)))
            .collect())
    }
}

fn is_managed(path: &str) -> bool {
    if matches!(path, ROOT_HTML | ADMIN_HTML) {
        return true;
    }
    let Some(rest) = path.strip_prefix("assets/releases/") else {
        return false;
    };
    let Some((sha, file)) = rest.split_once('/') else {
        return false;
    };
    sha.len() == 40
        && sha.bytes().all(|c| c.is_ascii_hexdigit())
        && (SHARED_ASSETS.contains(&file) || SELECTED_ASSETS.contains(&file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signing_fixture::{signature_not_after_far_future, signing};
    use axum::{
        Router,
        body::Bytes,
        extract::State,
        http::{Method, StatusCode, Uri},
        routing::any,
    };
    use std::{collections::HashMap, sync::Arc};
    use tokio::sync::Mutex;
    #[tokio::test]
    async fn storage_status_errors_omit_urls() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(|| async { StatusCode::FORBIDDEN }));
            axum::serve(listener, app).await.unwrap();
        });
        let storage = Storage {
            http: http_client_builder().build().unwrap(),
            root: format!("http://{address}/PRIVATE_ZONE"),
            password: "PRIVATE_PASSWORD".into(),
        };
        for result in [
            storage.get("index.html").await.map(|_| ()),
            storage
                .put_verified("index.html", b"html", "text/html")
                .await,
        ] {
            let error = result.unwrap_err();
            let request = error.downcast_ref::<reqwest::Error>().unwrap();
            assert!(request.url().is_none());
            assert_eq!(request.status(), Some(StatusCode::FORBIDDEN));
            assert!(!format!("{error:#} {error:?}").contains("PRIVATE_"));
        }
        server.abort();
        let _ = server.await;
    }

    async fn serve(router: Router) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (address, server)
    }

    async fn object(
        State(objects): State<Arc<HashMap<String, Vec<u8>>>>,
        uri: Uri,
    ) -> (StatusCode, Vec<u8>) {
        match objects.get(uri.path().rsplit('/').next().unwrap_or("")) {
            Some(bytes) => (StatusCode::OK, bytes.clone()),
            None => (StatusCode::NOT_FOUND, vec![]),
        }
    }

    async fn webui_registry() -> (
        Registry,
        ComponentRelease,
        HashMap<String, Vec<u8>>,
        tokio::task::JoinHandle<()>,
    ) {
        let mut release = ComponentRelease {
            upgrade: None,
            component: "webui".into(),
            channel: "latest".into(),
            release_id: "webui-fixture".into(),
            source_sha: "d".repeat(40),
            published_at: "2025-01-01T00:00:00Z".into(),
            image: "ghcr.io/jatmn/jmodguard-webui".into(),
            digest: String::new(),
            min_schema: 15,
            max_schema: 15,
            result_schema: 15,
            min_api: 1,
            max_api: 1,
            launcher_protocol: 1,
            launcher: None,
            base_abi: "static-webui-v1".into(),
        };
        let assets = format!("assets/releases/{}", release.source_sha);
        let preload = format!(r#"<link rel="modulepreload" href="/{assets}/webui-runtime.js">"#);
        let files = HashMap::from([
            (
                ROOT_HTML.to_owned(),
                format!(r#"{preload}<script src="/{assets}/workspace.js"></script><link href="/{assets}/style.css">"#)
                    .into_bytes(),
            ),
            (
                ADMIN_HTML.to_owned(),
                format!(r#"{preload}<script src="/{assets}/administration.js"></script><link href="/{assets}/style.css">"#)
                    .into_bytes(),
            ),
            (format!("{assets}/workspace.js"), b"dashboard JavaScript".to_vec()),
            (format!("{assets}/style.css"), b"shared stylesheet".to_vec()),
            (
                format!("{assets}/administration.js"),
                b"administration JavaScript".to_vec(),
            ),
            (
                format!("{assets}/webui-runtime.js"),
                b"shared JavaScript".to_vec(),
            ),
        ]);
        let mut layer = Vec::new();
        {
            let mut tar = tar::Builder::new(&mut layer);
            for (path, bytes) in &files {
                let mut header = tar::Header::new_gnu();
                header.set_size(bytes.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                tar.append_data(&mut header, format!("webui/{path}"), bytes.as_slice())
                    .unwrap();
            }
            tar.finish().unwrap();
        }
        let config = serde_json::to_vec(&serde_json::json!({
            "architecture": "amd64",
            "os": "linux",
            "config": {"Labels": {
                "org.opencontainers.image.revision": release.source_sha,
                "io.jmodguard.release-id": release.release_id,
            }},
        }))
        .unwrap();
        let digest = |bytes: &[u8]| format!("sha256:{}", sha256_hex(bytes));
        let manifest = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": digest(&config),
                "size": config.len(),
            },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar",
                "digest": digest(&layer),
                "size": layer.len(),
            }],
        }))
        .unwrap();
        release.digest = digest(&manifest);
        let mut objects = HashMap::new();
        objects.insert(digest(&config), config);
        objects.insert(digest(&layer), layer);
        objects.insert(release.digest.clone(), manifest);
        signing().sign(
            &mut objects,
            "webui",
            &release.digest,
            &signature_not_after_far_future(),
        );
        let (registry_address, registry_server) = serve(
            Router::new()
                .fallback(any(object))
                .with_state(Arc::new(objects)),
        )
        .await;
        let registry = Registry::new(&format!("http://{registry_address}")).unwrap();
        (registry, release, files, registry_server)
    }

    #[derive(Default)]
    struct StorageFixture {
        files: HashMap<String, Vec<u8>>,
        uploads: Vec<String>,
        fail_root_upload: bool,
    }

    async fn stored(
        State(state): State<Arc<Mutex<StorageFixture>>>,
        method: Method,
        uri: Uri,
        body: Bytes,
    ) -> (StatusCode, Vec<u8>) {
        let path = uri.path().trim_start_matches("/zone/");
        let mut state = state.lock().await;
        match method {
            Method::GET => match state.files.get(path) {
                Some(bytes) => (StatusCode::OK, bytes.clone()),
                None => (StatusCode::NOT_FOUND, vec![]),
            },
            Method::PUT => {
                state.uploads.push(path.to_owned());
                state.files.insert(path.to_owned(), body.to_vec());
                // The server may have stored the new HTML before reporting failure.
                if path == ROOT_HTML && std::mem::take(&mut state.fail_root_upload) {
                    return (StatusCode::INTERNAL_SERVER_ERROR, vec![]);
                }
                (StatusCode::CREATED, vec![])
            }
            Method::DELETE => {
                state.files.remove(path);
                (StatusCode::OK, vec![])
            }
            _ => (StatusCode::METHOD_NOT_ALLOWED, vec![]),
        }
    }

    async fn webui_storage(
        fixture: StorageFixture,
    ) -> (
        Storage,
        Arc<Mutex<StorageFixture>>,
        tokio::task::JoinHandle<()>,
    ) {
        let state = Arc::new(Mutex::new(fixture));
        let (storage_address, storage_server) = serve(
            Router::new()
                .fallback(any(stored))
                .with_state(Arc::clone(&state)),
        )
        .await;
        let storage = Storage {
            http: http_client_builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            root: format!("http://{storage_address}/zone"),
            password: "zone-only-secret".into(),
        };
        (storage, state, storage_server)
    }

    #[tokio::test]
    async fn publish_restores_html_when_root_upload_fails() {
        let (registry, release, files, registry_server) = webui_registry().await;
        let old_asset = format!("assets/releases/{}/app.js", "b".repeat(40));
        let assets = format!("assets/releases/{}", release.source_sha);
        for old_admin in [Some(b"previous administration HTML".as_slice()), None] {
            let mut previous = HashMap::from([
                (ROOT_HTML.to_owned(), b"previous root HTML".to_vec()),
                (old_asset.clone(), b"previous JavaScript".to_vec()),
            ]);
            if let Some(admin) = old_admin {
                previous.insert(ADMIN_HTML.to_owned(), admin.to_vec());
            }
            let (storage, state, storage_server) = webui_storage(StorageFixture {
                files: previous.clone(),
                fail_root_upload: true,
                ..StorageFixture::default()
            })
            .await;

            let error = storage.publish(&registry, &release).await.unwrap_err();
            assert_eq!(
                error.downcast_ref::<reqwest::Error>().unwrap().status(),
                Some(StatusCode::INTERNAL_SERVER_ERROR)
            );
            assert!(!format!("{error:#}").contains("HTML restoration also failed"));

            let state = state.lock().await;
            let mut asset_uploads = state.uploads[..4].to_vec();
            asset_uploads.sort_unstable();
            assert_eq!(
                asset_uploads,
                [
                    format!("{assets}/administration.js"),
                    format!("{assets}/style.css"),
                    format!("{assets}/webui-runtime.js"),
                    format!("{assets}/workspace.js"),
                ]
            );
            assert_eq!(&state.uploads[4..6], [ADMIN_HTML, ROOT_HTML]);
            previous.extend(
                files
                    .iter()
                    .filter(|(path, _)| path.starts_with(&assets))
                    .map(|(path, bytes)| (path.clone(), bytes.clone())),
            );
            assert_eq!(
                state.files, previous,
                "failed publication must restore the prior HTML"
            );
            storage_server.abort();
        }
        registry_server.abort();
    }
}
