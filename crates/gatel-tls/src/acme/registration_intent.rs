//! Persist the account signing identity before any newAccount request.
use std::path::Path;
use std::sync::Arc;

use certon::storage::Storage;

const FILE: &str = "registration-intent.key";

pub(super) async fn prepare(
    directory: &Path,
    storage: Arc<dyn Storage>,
    ca: &str,
    email: &str,
) -> Result<String, String> {
    let intent =
        crate::certificate::read_optional(&directory.join(FILE), crate::certificate::Secrecy::Private)?;
    let account = match certon::account::get_account(storage.as_ref(), ca, email).await {
        Ok(account) => account,
        Err(certon::Error::Config(_))
            if !storage
                .exists(&super::account_pair::snapshot(ca, email))
                .await
                .map_err(|e| e.to_string())? =>
        {
            // Only a Gatel pair in the directory scoped by full CA URL and
            // configured email, corroborated by the pre-registration key.
            let expected = super::account_pair::legacy(directory, ca, email, intent.as_deref())?;
            certon::account::migrate_account_ca_identity(storage.clone(), ca, email, &expected)
                .await
                .map_err(|e| format!("cannot migrate ACME account: {e}"))?;
            Some(expected)
        }
        Err(error) => return Err(format!("cannot load account for registration recovery: {error}")),
    };
    if let Some(bytes) = intent {
        let key = String::from_utf8(bytes).map_err(|_| "invalid registration intent encoding")?;
        certon::crypto::decode_private_key_pem(&key)
            .map_err(|_| "invalid registration intent private key")?;
        if account.is_some_and(|account| account.private_key_pem != key) {
            return Err("registration intent conflicts with the committed account key".into());
        }
        return Ok(key);
    }
    let key = match account {
        Some(account) => account.private_key_pem,
        None => {
            certon::account::new_account(email, certon::crypto::KeyType::EcdsaP256)
                .map_err(|error| format!("cannot create registration identity: {error}"))?
                .private_key_pem
        }
    };
    storage
        .store(FILE, key.as_bytes())
        .await
        .map_err(|error| format!("cannot persist registration identity: {error}"))?;
    #[cfg(unix)]
    {
        let directory = directory.to_path_buf();
        tokio::task::spawn_blocking(move || std::fs::File::open(&directory).and_then(|file| file.sync_all()))
            .await
            .map_err(|error| format!("cannot sync registration identity directory: {error}"))?
            .map_err(|error| format!("cannot sync registration identity directory: {error}"))?;
    }
    Ok(key)
}
