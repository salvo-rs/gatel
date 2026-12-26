use std::io::Read;
use std::path::Path;

use gatel_model::{SecretRef, SecretString};
use zeroize::Zeroizing;

/// Read the material a reference names.
///
/// The same bounds as any other secret file: it must be inside the
/// configuration directory, small, and not readable by anyone else on the
/// machine.
pub fn resolve_secret(reference: &SecretRef, root: &Path) -> Result<SecretString, String> {
    match reference {
        SecretRef::Env(name) => std::env::var(name)
            .map_err(|_| format!("the environment variable `{name}` is not set"))
            .and_then(|value| {
                let value = SecretString::new(value);
                if value.expose().len() as u64 > MAX_SECRET_BYTES {
                    Err(format!("`{reference}` is larger than {MAX_SECRET_BYTES} bytes"))
                } else {
                    Ok(value)
                }
            }),
        SecretRef::File(_) => {
            let path = reference.resolve_path(root)?;
            let metadata =
                std::fs::metadata(&path).map_err(|error| format!("cannot read `{reference}`: {error}"))?;
            if !metadata.is_file() {
                return Err(format!("`{reference}` is not a regular file"));
            }
            // Validate the handle whose bytes will be read, not a prior path
            // lookup that could now name a different inode.
            let file =
                std::fs::File::open(&path).map_err(|error| format!("cannot read `{reference}`: {error}"))?;
            let metadata = file
                .metadata()
                .map_err(|error| format!("cannot inspect `{reference}`: {error}"))?;
            if !metadata.is_file() {
                return Err(format!("`{reference}` is not a regular file"));
            }
            if metadata.len() > MAX_SECRET_BYTES {
                return Err(format!("`{reference}` is larger than {MAX_SECRET_BYTES} bytes"));
            }
            check_permissions(reference, &metadata)?;
            let contents = read_bounded(file, reference)?;
            // A trailing newline is what an editor adds, not part of the secret.
            Ok(SecretString::new(contents.trim_end_matches(['\r', '\n'])))
        }
    }
}

/// A secret is a password, a token or a key. Anything much larger is a mistake.
const MAX_SECRET_BYTES: u64 = 64 * 1024;

fn read_bounded(reader: impl Read, reference: &SecretRef) -> Result<Zeroizing<String>, String> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_SECRET_BYTES as usize + 1));
    reader
        .take(MAX_SECRET_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read `{reference}`: {error}"))?;
    if bytes.len() as u64 > MAX_SECRET_BYTES {
        return Err(format!("`{reference}` is larger than {MAX_SECRET_BYTES} bytes"));
    }
    std::str::from_utf8(&bytes)
        .map(|s| Zeroizing::new(s.to_owned()))
        .map_err(|_| format!("`{reference}` is not valid UTF-8"))
}

#[cfg(unix)]
fn check_permissions(reference: &SecretRef, metadata: &std::fs::Metadata) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = metadata.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(format!(
            "`{reference}` is readable by group or others (mode {mode:o}); use 0600"
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_permissions(_reference: &SecretRef, _metadata: &std::fs::Metadata) -> Result<(), String> {
    // Windows ACLs do not map onto a mode, and guessing would either reject
    // reasonable setups or give false assurance.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_file_secret_is_read_without_its_trailing_newline() {
        let directory = std::env::temp_dir().join(format!(
            "gatel-secret-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let token = directory.join("token");
        std::fs::write(&token, "s3cret\n").unwrap();
        // Readable by nobody else, because that is what resolving requires —
        // and a test that wrote it any other way would only pass on a platform
        // where the requirement does nothing.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let resolved = resolve_secret(&SecretRef::parse("token").unwrap(), &directory).unwrap();
        assert_eq!(resolved.expose(), "s3cret");

        let missing = resolve_secret(&SecretRef::parse("absent").unwrap(), &directory).unwrap_err();
        assert!(missing.contains("absent"), "{missing}");
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn an_unset_environment_variable_says_which_one() {
        let error = resolve_secret(
            &SecretRef::parse("env:GATEL_DEFINITELY_UNSET").unwrap(),
            Path::new("."),
        )
        .unwrap_err();
        assert!(error.contains("GATEL_DEFINITELY_UNSET"), "{error}");
    }

    #[test]
    fn an_unbounded_or_growing_reader_is_stopped_at_the_secret_limit() {
        use std::cell::Cell;
        use std::rc::Rc;
        struct Infinite(Rc<Cell<usize>>);
        impl Read for Infinite {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                buffer.fill(b'x');
                self.0.set(self.0.get() + buffer.len());
                Ok(buffer.len())
            }
        }
        let read = Rc::new(Cell::new(0));
        let reference = SecretRef::parse("token").unwrap();
        let error = read_bounded(Infinite(Rc::clone(&read)), &reference).unwrap_err();
        assert!(error.contains("larger than"));
        assert_eq!(read.get() as u64, MAX_SECRET_BYTES + 1);
    }

    #[test]
    fn bounded_secret_reads_accept_the_exact_limit_and_redact_invalid_utf8() {
        let reference = SecretRef::parse("token").unwrap();
        let bytes = vec![b'x'; MAX_SECRET_BYTES as usize];
        assert_eq!(
            read_bounded(bytes.as_slice(), &reference).unwrap().len(),
            bytes.len()
        );
        let mut invalid = b"SECRET-SENTINEL".to_vec();
        invalid.push(0xff);
        let error = read_bounded(invalid.as_slice(), &reference).unwrap_err();
        assert!(error.contains("not valid UTF-8"));
        assert!(!error.contains("SECRET-SENTINEL"));
    }
}
