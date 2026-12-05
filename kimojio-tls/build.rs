fn main() {
    let version = std::env::var("DEP_OPENSSL_VERSION_NUMBER").expect(
        "kimojio-tls requires OpenSSL 3.0 or later, but openssl-sys did not report an OpenSSL version. \
         Install OpenSSL 3.0 or later and its development headers for the target.",
    );
    let number = u64::from_str_radix(&version, 16).unwrap_or_else(|_| {
        panic!("kimojio-tls requires OpenSSL 3.0 or later. openssl-sys reported an invalid version: {version:?}.");
    });
    assert!(
        number >= 0x3000_0000,
        "kimojio-tls requires OpenSSL 3.0 or later, but openssl-sys reported version 0x{number:x}. \
         Install OpenSSL 3.0 or later and its development headers for the target.",
    );
}
