#![cfg(test)]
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

#[test]
fn normal_library_rejects_the_test_signing_key() {
    let manifest = b"manifest-bytes";
    let digest = format!("sha256:{}", oci::sha256_hex(manifest));
    let now = "2026-09-23T00:00:00Z".parse().unwrap();
    let fixture = signing_fixture::signing();
    let envelope = signature::test_support::sign_manifest_with(
        &fixture.private_pem,
        &fixture.public_pem,
        "api",
        &digest,
        signing_fixture::NOT_AFTER,
        |_| {},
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
