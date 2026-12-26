//! Private certon snapshots and read-only support for Gatel's 0.3 pairs.
use std::path::{Path, PathBuf};

use certon::error::{Error, Result, StorageError};
use certon::storage::Storage;

const MAGIC: &[u8] = b"GATEL-ACCOUNT-1\n";
const LIMIT: usize = crate::certificate::MAX_PEM_BYTES as usize;

pub(super) struct Key {
    pub(super) record: String,
    component: Component,
}

enum Component {
    Registration,
    Private,
    Snapshot,
    Receipt,
}

fn digest(part: &str) -> bool {
    part.len() == 64
        && part
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub(super) fn snapshot(ca: &str, email: &str) -> String {
    let prefix = certon::storage::account_key_prefix(&certon::storage::issuer_key(ca), email);
    format!("{prefix}/_certon/account.v1.key")
}

fn record(prefix: &str) -> String {
    let mut hash = gatel_model::Hasher::new();
    hash.update_str("acme-account-record-v1");
    hash.update_str(prefix);
    format!("account-{}.key", hash.finish())
}

pub(super) fn key(key: &str) -> Result<Option<Key>> {
    if key.len() > 4096 || key.contains(['\\', ':']) {
        return Err(invalid("unsupported ACME storage path"));
    }
    let parts: Vec<_> = key.split('/').collect();
    if parts
        .iter()
        .any(|part| part.is_empty() || *part == "." || *part == "..")
    {
        return Err(invalid("non-canonical ACME storage path"));
    }
    if !parts[0].eq_ignore_ascii_case("acme") {
        return if key == "registration-intent.key" {
            Ok(None)
        } else {
            Err(invalid("unsupported key in scoped ACME storage"))
        };
    }
    // Keep certon's virtual paths out of the filesystem. Only the original
    // 0.3 pair shares a record, and that record is now read-only.
    let bound = |component| {
        let mut hash = gatel_model::Hasher::new();
        hash.update_str("acme-account-snapshot-v2");
        hash.update_str(key);
        Ok(Some(Key {
            record: format!("account-v2-{}.key", hash.finish()),
            component,
        }))
    };
    let absent = || Err(Error::from(StorageError::NotFound(key.into())));
    let (email, file) = match parts.as_slice() {
        [
            "acme",
            "_certon-ca-v2",
            ca,
            "users",
            "_certon-account-v2",
            id,
            "_certon",
            "account.v1.key",
        ] if digest(ca) && digest(id) => return bound(Component::Snapshot),
        [
            "acme",
            "_certon-ca-v2",
            ca,
            "_certon",
            "account-migrations",
            id,
            file,
        ] if digest(ca) && digest(id) && file.strip_suffix(".key").is_some_and(digest) => {
            return bound(Component::Receipt);
        }
        // Probes for intermediate layouts Gatel never wrote, including
        // cleanup of obsolete split files during delete_account_locally.
        [
            "acme",
            "_certon-ca-v2",
            ca,
            "users",
            "_certon-account-v2",
            id,
            file,
        ] if digest(ca) && digest(id) && component_file(file) => return absent(),
        ["acme", "_certon-ca-v2", ca, "users", _, file] if digest(ca) && component_file(file) => {
            return absent();
        }
        [
            "acme",
            "_certon-ca-v2",
            ca,
            "users",
            _,
            "_certon",
            "account.v1.key",
        ] if digest(ca) => return absent(),
        ["acme", _, "users", _, "_certon", "account.v1.key"] => return absent(),
        ["acme", _, "users", email, file] => (*email, *file),
        _ => return Err(invalid("unsupported ACME account storage layout")),
    };
    let username = match email.split_once('@') {
        Some(("", rest)) => rest,
        Some((name, _)) => name,
        None => email,
    };
    let component = if file == format!("{username}.json") {
        Component::Registration
    } else if file == format!("{username}.key") {
        Component::Private
    } else {
        return Err(invalid("unsupported ACME account component"));
    };
    Ok(Some(Key {
        record: record(key.rsplit_once('/').unwrap().0),
        component,
    }))
}

pub(super) fn legacy(
    directory: &Path,
    ca: &str,
    email: &str,
    intent: Option<&[u8]>,
) -> std::result::Result<certon::account::AcmeAccount, String> {
    let issuer = certon::storage::legacy_issuer_key(ca);
    let email = email.strip_prefix("mailto:").unwrap_or(email).trim();
    let identity = if email.is_empty() { "default" } else { email };
    let prefix = format!(
        "{}/users/{}",
        certon::storage::acme_ca_prefix(&issuer),
        certon::storage::safe_key(identity)
    );
    let bytes = crate::certificate::read_optional(
        &directory.join(record(&prefix)),
        crate::certificate::Secrecy::Private,
    )?
    .ok_or("missing scoped legacy ACME account")?;
    let (registration, private) = decode(&bytes).map_err(|e| e.to_string())?;
    if Some(private) != intent {
        return Err("legacy ACME account conflicts with registration intent".into());
    }
    let mut account: certon::account::AcmeAccount =
        serde_json::from_slice(registration).map_err(|_| "invalid ACME registration")?;
    account.private_key_pem =
        String::from_utf8(private.to_vec()).map_err(|_| "invalid account key encoding")?;
    Ok(account)
}

fn component_file(file: &str) -> bool {
    file.ends_with(".json") || file.ends_with(".key")
}

pub(super) struct Accounts {
    directory: PathBuf,
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Other(message.into())
}

impl Accounts {
    pub(super) fn new(directory: &Path) -> Self {
        Self {
            directory: directory.to_owned(),
        }
    }

    pub(super) async fn store(&self, inner: &dyn Storage, key: Key, value: &[u8]) -> Result<()> {
        if value.len() > LIMIT {
            return Err(invalid("ACME account record exceeds size limit"));
        }
        match key.component {
            Component::Snapshot => {
                // certon serializes even invalid keys. Reject them before
                // replacing the last usable snapshot.
                let snapshot: serde_json::Value =
                    serde_json::from_slice(value).map_err(|_| invalid("invalid ACME account snapshot"))?;
                let pem = snapshot["private_key_pem"]
                    .as_str()
                    .ok_or_else(|| invalid("missing ACME account key"))?;
                certon::crypto::decode_private_key_pem(pem)
                    .map_err(|_| invalid("invalid ACME account private key"))?;
            }
            Component::Receipt => {}
            _ => return Err(invalid("legacy ACME account is read-only")),
        }
        inner.store(&key.record, value).await?;
        #[cfg(unix)]
        {
            let directory = self.directory.clone();
            tokio::task::spawn_blocking(move || {
                std::fs::File::open(&directory).and_then(|file| file.sync_all())
            })
            .await
            .map_err(|error| invalid(format!("ACME account directory sync task failed: {error}")))?
            .map_err(|error| invalid(format!("ACME account directory sync failed: {error}")))?;
        }
        Ok(())
    }

    pub(super) fn load(&self, key: Key, original: &str) -> Result<Vec<u8>> {
        let bytes = crate::certificate::read_optional(
            &self.directory.join(&key.record),
            crate::certificate::Secrecy::Private,
        )
        .map_err(invalid)?
        .ok_or_else(|| Error::from(StorageError::NotFound(original.into())))?;
        match key.component {
            Component::Registration => Ok(decode(&bytes)?.0.to_vec()),
            Component::Private => Ok(decode(&bytes)?.1.to_vec()),
            _ => Ok(bytes),
        }
    }

    pub(super) async fn delete(&self, inner: &dyn Storage, key: Key) -> Result<()> {
        if !matches!(key.component, Component::Snapshot) {
            return Err(invalid("cannot delete legacy ACME account or migration receipt"));
        }
        inner.delete(&key.record).await?;
        #[cfg(unix)]
        {
            let directory = self.directory.clone();
            tokio::task::spawn_blocking(move || {
                std::fs::File::open(&directory).and_then(|file| file.sync_all())
            })
            .await
            .map_err(|error| invalid(format!("ACME account deletion sync task failed: {error}")))?
            .map_err(|error| invalid(format!("ACME account deletion sync failed: {error}")))?;
        }
        Ok(())
    }
}

fn validate(registration: &[u8], private: &[u8]) -> Result<()> {
    serde_json::from_slice::<certon::account::AcmeAccount>(registration)
        .map_err(|_| invalid("invalid ACME account registration"))?;
    let pem = std::str::from_utf8(private).map_err(|_| invalid("invalid ACME account key encoding"))?;
    certon::crypto::decode_private_key_pem(pem).map_err(|_| invalid("invalid ACME account private key"))?;
    Ok(())
}

fn decode(bytes: &[u8]) -> Result<(&[u8], &[u8])> {
    let header = MAGIC.len() + 8;
    if bytes.len() < header || bytes.len() > LIMIT || !bytes.starts_with(MAGIC) {
        return Err(invalid("invalid ACME account record header"));
    }
    let registration = u32::from_be_bytes(bytes[MAGIC.len()..MAGIC.len() + 4].try_into().unwrap()) as usize;
    let private = u32::from_be_bytes(bytes[MAGIC.len() + 4..header].try_into().unwrap()) as usize;
    let end = header
        .checked_add(registration)
        .ok_or_else(|| invalid("invalid ACME account lengths"))?;
    if registration == 0 || private == 0 || end.checked_add(private) != Some(bytes.len()) {
        return Err(invalid("invalid ACME account lengths"));
    }
    let pair = (&bytes[header..end], &bytes[end..]);
    validate(pair.0, pair.1)?;
    Ok(pair)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_canonical_account_components_share_a_record() {
        for email in [
            "ops@example.com",
            "ops_plus_tag@example.com",
            "default",
            "@example.com",
        ] {
            let username = match email.split_once('@') {
                Some(("", rest)) => rest,
                Some((name, _)) => name,
                None => email,
            };
            let prefix = format!("acme/issuer/users/{email}/{username}");
            assert_eq!(
                key(&format!("{prefix}.json")).unwrap().unwrap().record,
                key(&format!("{prefix}.key")).unwrap().unwrap().record
            );
        }
        assert!(key("registration-intent.key").unwrap().is_none());
        for invalid in [
            "",
            "/acme/a",
            "acme//users/u/u.key",
            "acme/a/users/../u.key",
            "acme/a/users/u/u.key:stream",
            "acme/a/users/u/u.key/",
        ] {
            assert!(key(invalid).is_err(), "{invalid}");
        }
        assert!(key(&"a".repeat(4097)).is_err());
    }
}
