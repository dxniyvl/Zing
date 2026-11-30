pub mod auth;
pub mod ftp;
pub mod probe;
pub mod proxy;

use reqwest::Client;

use crate::error::CoreError;
use crate::net::proxy::build_http_client_with_proxy;

/// Builds the default shared HTTP client tuned for segmented range transfers:
/// decompression disabled so `Content-Length` and `Range` offsets align 1:1 with wire bytes.
pub fn build_http_client() -> Result<Client, CoreError> {
    build_http_client_with_proxy(None)
}
