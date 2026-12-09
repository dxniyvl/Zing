use std::sync::Arc;

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use zing_ipc::AuthScheme;

use crate::error::CoreError;
use crate::storage::db::DbActor;

/// Scope distinguishing origin-server credentials from proxy credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialScope {
    Site,
    Proxy,
}

impl CredentialScope {
    fn as_str(self) -> &'static str {
        match self {
            Self::Site => "site",
            Self::Proxy => "proxy",
        }
    }
}

/// Stored credential entry. Custom `Debug` always redacts `password`.
#[derive(Clone, PartialEq, Eq)]
pub struct CredentialEntry {
    pub scope: CredentialScope,
    pub host: String,
    pub realm: String,
    pub scheme: Option<AuthScheme>,
    pub domain: Option<String>,
    pub username: String,
    pub password: String,
}

impl Drop for CredentialEntry {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.password);
    }
}

impl std::fmt::Debug for CredentialEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialEntry")
            .field("scope", &self.scope)
            .field("host", &self.host)
            .field("realm", &self.realm)
            .field("scheme", &self.scheme)
            .field("domain", &self.domain)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

/// Secure credential store backed by SQLite + Windows DPAPI (`CryptProtectData`).
#[derive(Debug, Clone)]
pub struct CredentialVault {
    actor: Arc<DbActor>,
}

impl CredentialVault {
    pub(crate) fn from_actor(actor: Arc<DbActor>) -> Self {
        Self { actor }
    }

    /// Saves or updates a credential encrypted with Windows DPAPI (current user scope).
    pub fn save(&self, entry: &CredentialEntry) -> Result<(), CoreError> {
        let entry = entry.clone();
        self.actor.write_sync(move |conn| save_credential_on_conn(conn, &entry))
    }

    /// Async counterpart of `save` executing on the dedicated SQLite writer actor.
    pub async fn save_async(&self, entry: CredentialEntry) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| save_credential_on_conn(conn, &entry))
            .await
    }

    /// Looks up a credential matching `(scope, host, realm)`, falling back to wildcard realm `""`.
    pub fn find(
        &self,
        scope: CredentialScope,
        host: &str,
        realm: Option<&str>,
    ) -> Result<Option<CredentialEntry>, CoreError> {
        let host = host.to_string();
        let realm = realm.map(ToString::to_string);
        self.actor
            .read_sync(move |conn| find_credential_on_conn(conn, scope, &host, realm.as_deref()))
    }

    /// Async counterpart of `find` executing on the read-only SQLite pool.
    pub async fn find_async(
        &self,
        scope: CredentialScope,
        host: String,
        realm: Option<String>,
    ) -> Result<Option<CredentialEntry>, CoreError> {
        self.actor
            .read_async(move |conn| find_credential_on_conn(conn, scope, &host, realm.as_deref()))
            .await
    }

    /// Deletes a stored credential by key.
    pub fn delete(&self, scope: CredentialScope, host: &str, realm: &str) -> Result<(), CoreError> {
        let host = host.to_ascii_lowercase();
        let realm = realm.trim().to_string();
        self.actor.write_sync(move |conn| {
            conn.execute(
                "DELETE FROM credentials WHERE scope = ?1 AND host = ?2 AND realm = ?3",
                params![scope.as_str(), host, realm],
            )?;
            Ok(())
        })
    }
}

fn save_credential_on_conn(
    conn: &rusqlite::Connection,
    entry: &CredentialEntry,
) -> Result<(), CoreError> {
    let host = entry.host.to_ascii_lowercase();
    let realm = entry.realm.trim().to_string();
    let secret_blob = dpapi_protect(entry.password.as_bytes())?;
    let scheme_str = entry
        .scheme
        .map(|s| serde_json::to_string(&s).map(|j| j.trim_matches('"').to_string()))
        .transpose()
        .map_err(|e| CoreError::Internal(e.to_string()))?;
    let now_ms = chrono::Utc::now().timestamp_millis();

    conn.execute(
        "
        INSERT INTO credentials (scope, host, realm, scheme, domain, username, secret_blob, updated_at_ms)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
        ON CONFLICT(scope, host, realm) DO UPDATE SET
            scheme = excluded.scheme,
            domain = excluded.domain,
            username = excluded.username,
            secret_blob = excluded.secret_blob,
            updated_at_ms = excluded.updated_at_ms
        ",
        params![
            entry.scope.as_str(),
            host,
            realm,
            scheme_str,
            entry.domain,
            entry.username,
            secret_blob,
            now_ms,
        ],
    )?;
    Ok(())
}

fn find_credential_on_conn(
    conn: &rusqlite::Connection,
    scope: CredentialScope,
    host: &str,
    realm: Option<&str>,
) -> Result<Option<CredentialEntry>, CoreError> {
    let host_norm = host.to_ascii_lowercase();
    let realm_exact = realm.unwrap_or("").trim();

    type VaultRow = (String, Option<String>, Option<String>, String, Vec<u8>);
    let found: Option<VaultRow> = if !realm_exact.is_empty() {
        let mut stmt = conn.prepare_cached(
            "SELECT realm, scheme, domain, username, secret_blob
             FROM credentials
             WHERE scope = ?1 AND host = ?2 AND realm IN (?3, '')
             ORDER BY (realm = ?3) DESC
             LIMIT 1",
        )?;
        stmt.query_row(params![scope.as_str(), host_norm, realm_exact], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
        })
        .optional()?
    } else {
        let mut stmt = conn.prepare_cached(
            "SELECT realm, scheme, domain, username, secret_blob
             FROM credentials
             WHERE scope = ?1 AND host = ?2 AND realm = ''",
        )?;
        stmt.query_row(params![scope.as_str(), host_norm], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
        })
        .optional()?
    };

    let Some((stored_realm, scheme_str, domain, username, blob)) = found else {
        return Ok(None);
    };

    let plain = dpapi_unprotect(&blob)?;
    let password = String::from_utf8(plain).map_err(|e| {
        let msg = format!("invalid utf-8 credential: {e}");
        let mut bytes = e.into_bytes();
        zeroize::Zeroize::zeroize(&mut bytes);
        CoreError::Internal(msg)
    })?;
    let scheme = scheme_str
        .and_then(|s| serde_json::from_str::<AuthScheme>(&format!("\"{s}\"")).ok());

    Ok(Some(CredentialEntry {
        scope,
        host: host_norm,
        realm: stored_realm,
        scheme,
        domain,
        username,
        password,
    }))
}

/// Encrypts sensitive bytes using Windows DPAPI (`CryptProtectData`, current user scope).
pub fn dpapi_protect(plaintext: &[u8]) -> Result<Vec<u8>, CoreError> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{HLOCAL, LocalFree};
        use windows_sys::Win32::Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
        };

        let cb_data = u32::try_from(plaintext.len()).map_err(|_| {
            CoreError::Internal("DPAPI plaintext payload exceeds u32::MAX bytes".to_string())
        })?;
        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: cb_data,
            pbData: plaintext.as_ptr() as *mut u8,
        };
        let mut out_blob = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };

        // SAFETY: `in_blob` points to valid `plaintext` bytes for the synchronous call;
        // `out_blob.pbData` allocated by DPAPI is copied and freed via `LocalFree`.
        unsafe {
            let ok = CryptProtectData(
                &in_blob,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            );
            if ok == 0 {
                return Err(CoreError::Io(std::io::Error::last_os_error()));
            }
            let encrypted = if out_blob.pbData.is_null() || out_blob.cbData == 0 {
                Vec::new()
            } else {
                let slice =
                    std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
                slice.to_vec()
            };
            if !out_blob.pbData.is_null() {
                LocalFree(out_blob.pbData as HLOCAL);
            }
            Ok(encrypted)
        }
    }

    #[cfg(not(windows))]
    {
        let _ = plaintext;
        Err(CoreError::Internal(
            "DPAPI credential encryption is only supported on Windows".to_string(),
        ))
    }
}

/// Decrypts bytes encrypted with `dpapi_protect`.
pub fn dpapi_unprotect(ciphertext: &[u8]) -> Result<Vec<u8>, CoreError> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{HLOCAL, LocalFree};
        use windows_sys::Win32::Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
        };

        if ciphertext.is_empty() {
            return Ok(Vec::new());
        }

        let cb_data = u32::try_from(ciphertext.len()).map_err(|_| {
            CoreError::Internal("DPAPI ciphertext payload exceeds u32::MAX bytes".to_string())
        })?;
        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: cb_data,
            pbData: ciphertext.as_ptr() as *mut u8,
        };
        let mut out_blob = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };

        // SAFETY: `in_blob` references `ciphertext` for the synchronous call;
        // `out_blob.pbData` is null/zero-length guarded and zeroized before `LocalFree`.
        unsafe {
            let ok = CryptUnprotectData(
                &in_blob,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            );
            if ok == 0 {
                return Err(CoreError::Io(std::io::Error::last_os_error()));
            }
            let plain = if out_blob.pbData.is_null() || out_blob.cbData == 0 {
                Vec::new()
            } else {
                let slice =
                    std::slice::from_raw_parts_mut(out_blob.pbData, out_blob.cbData as usize);
                let v = slice.to_vec();
                zeroize::Zeroize::zeroize(slice);
                v
            };
            if !out_blob.pbData.is_null() {
                LocalFree(out_blob.pbData as HLOCAL);
            }
            Ok(plain)
        }
    }

    #[cfg(not(windows))]
    {
        let _ = ciphertext;
        Err(CoreError::Internal(
            "DPAPI credential decryption is only supported on Windows".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpapi_roundtrip_and_redacted_debug() {
        let secret = b"super-secret-password-123!";
        let enc = dpapi_protect(secret).expect("dpapi protect");
        #[cfg(windows)]
        assert_ne!(enc.as_slice(), secret);
        let dec = dpapi_unprotect(&enc).expect("dpapi unprotect");
        assert_eq!(dec.as_slice(), secret);

        let entry = CredentialEntry {
            scope: CredentialScope::Site,
            host: "example.com".to_string(),
            realm: "Protected".to_string(),
            scheme: Some(AuthScheme::Basic),
            domain: None,
            username: "alice".to_string(),
            password: "super-secret-password-123!".to_string(),
        };
        let dbg = format!("{entry:?}");
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains("super-secret-password-123!"));
    }

    #[test]
    fn dpapi_handles_empty_input_without_ub() {
        let enc = dpapi_protect(b"").expect("dpapi protect empty");
        let dec = dpapi_unprotect(&enc).expect("dpapi unprotect empty");
        assert!(dec.is_empty());
        assert!(dpapi_unprotect(b"").expect("unprotect empty slice").is_empty());
    }
}
