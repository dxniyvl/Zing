pub mod auth;
pub mod ftp;
pub mod probe;
pub mod proxy;

use reqwest::Client;

use crate::error::CoreError;
use crate::net::proxy::{build_http_client_with_proxy, build_http1_bulk_client_with_proxy};

/// Builds the default shared HTTP client tuned for segmented range transfers:
/// decompression disabled so `Content-Length` and `Range` offsets align 1:1 with wire bytes.
pub fn build_http_client() -> Result<Client, CoreError> {
    build_http_client_with_proxy(None)
}

/// Builds the shared HTTP/1.1-only bulk transfer client so segmented workers open
/// independent TCP connections instead of multiplexing over a single HTTP/2 stream.
pub fn build_http1_bulk_client() -> Result<Client, CoreError> {
    build_http1_bulk_client_with_proxy(None)
}
