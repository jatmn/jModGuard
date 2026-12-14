use jmodguard_updater::http_client_builder;
use rustls::crypto::{CryptoProvider, aws_lc_rs};

// This is the only test in this executable, so other callers cannot install the provider first.
#[test]
fn first_https_client_uses_aws_lc_rs() {
    assert!(CryptoProvider::get_default().is_none());

    let builder = http_client_builder();
    let provider = CryptoProvider::get_default().expect("builder must install a Rustls provider");
    let expected = aws_lc_rs::default_provider();
    assert!(
        std::ptr::eq(
            provider.signature_verification_algorithms.all,
            expected.signature_verification_algorithms.all,
        ),
        "the installed Rustls provider must be AWS-LC"
    );

    builder
        .https_only(true)
        .build()
        .expect("first HTTPS client must build with AWS-LC installed");
}
