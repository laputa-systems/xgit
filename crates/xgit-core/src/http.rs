//! HTTP transport on Rustls; the remote-http unit replaces this file.

#[allow(dead_code)]
fn dependencies() {
    use rustls as _;
    use rustls_graviola as _;
    use rustls_native_certs as _;
    use rustls_pemfile as _;
    use rustls_pki_types as _;
    use webpki_roots as _;
}
