// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Full-duplex rustls streams for Kimojio.
//!
//! Build the configuration once and reuse it across connections.
//!
//! ```
//! use kimojio::{AsyncStreamWrite, OwnedFd, SplittableStream};
//! use kimojio_rustls::{TlsStream, provider, rustls::{ClientConfig, RootCertStore}};
//! use std::sync::Arc;
//!
//! fn configure(roots: RootCertStore) -> Result<Arc<ClientConfig>, rustls::Error> {
//!     let config = ClientConfig::builder_with_provider(provider())
//!         .with_safe_default_protocol_versions()?
//!         .with_root_certificates(roots)
//!         .with_no_client_auth();
//!     Ok(Arc::new(config))
//! }
//!
//! async fn send(fd: OwnedFd, config: Arc<ClientConfig>) -> Result<(), Box<dyn std::error::Error>> {
//!     let name = "example.com".try_into().unwrap();
//!     let stream = TlsStream::client(fd, config, name, None).await?;
//!     let (_reader, mut writer) = stream.split().await?;
//!     writer.write(b"hello", None).await?;
//!     writer.shutdown().await?;
//!     Ok(())
//! }
//! ```

mod stream;

pub use rustls;
pub use rustls_symcrypt::default_symcrypt_provider_arc as provider;
pub use stream::*;
