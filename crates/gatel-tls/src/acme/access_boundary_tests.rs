//! Access-boundary verification across ACME namespace creation, `.gatel-identity-*.tmp`
//! staging, and post-rotation credentials on Unix and Windows.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use certon::storage::CertificateResource;
use gatel_plan::Acme as AcmeConfig;

use super::challenge::Challenges;
use super::{AtomicCertStore, Issuer};
use crate::ServerMaterial;
use crate::certificate::{Certificate, Secrecy};

struct TempFixture(PathBuf);

impl TempFixture {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        #[cfg(unix)]
        let base = if Path::new("/tmp").is_dir() {
            PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        #[cfg(not(unix))]
        let base = std::env::temp_dir();
        let path = base.join(format!(
            "gatel-access-boundary-{tag}-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn self_signed_pair(domain: &str) -> (String, String) {
    let generated = rcgen::generate_simple_self_signed(vec![domain.to_string()]).unwrap();
    (generated.cert.pem(), generated.signing_key.serialize_pem())
}

fn acme_config(state_dir: &Path) -> AcmeConfig {
    AcmeConfig {
        directory: "https://127.0.0.1:1/directory".to_string(),
        email: "ops@example.com".to_string(),
        agreed: true,
        directory_path: Some(state_dir.display().to_string()),
        renew_before: std::time::Duration::from_secs(86_400),
    }
}

fn find_staging_files(directory: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".gatel-identity-") && name.ends_with(".tmp"))
        })
        .collect()
}

fn encode_cert_store_record(resource: &CertificateResource) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "resource": resource,
        "chain": std::str::from_utf8(&resource.certificate_pem).unwrap(),
        "key": std::str::from_utf8(&resource.private_key_pem).unwrap(),
    }))
    .unwrap()
}

fn cert_resource(issuer_key: &str, domain: &str) -> CertificateResource {
    let (chain, key) = self_signed_pair(domain);
    CertificateResource {
        sans: vec![domain.to_string()],
        certificate_pem: chain.into_bytes(),
        private_key_pem: key.into_bytes(),
        issuer_key: issuer_key.to_string(),
        issuer_data: Some(serde_json::json!({ "order": "fixture" })),
    }
}

#[cfg(unix)]
mod unix_tests {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::os::unix::process::CommandExt;

    use super::*;

    const UNPRIVILEGED_UID: u32 = 65534;
    const UNPRIVILEGED_GID: u32 = 65534;
    const PROBE_DENY_ENV: &str = "GATEL_ACCESS_BOUNDARY_DENY_PATHS";
    const PROBE_ALLOW_ENV: &str = "GATEL_ACCESS_BOUNDARY_ALLOW_PATHS";
    const PROBE_SENTINEL: &str = "GATEL_UNPRIVILEGED_PROBE_VERIFIED";

    fn assert_private_dir(path: &Path) {
        let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode & 0o077,
            0,
            "directory `{}` is accessible by group or others (mode {mode:04o})",
            path.display()
        );
        assert_eq!(mode, 0o700, "expected 0700 on `{}`", path.display());
    }

    fn assert_private_file(path: &Path) {
        let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode & 0o077,
            0,
            "private file `{}` is accessible by group or others (mode {mode:04o})",
            path.display()
        );
        assert_eq!(mode, 0o600, "expected 0600 on `{}`", path.display());
    }

    fn write_mode(path: &Path, bytes: &[u8], mode: u32) {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true).mode(mode);
        use std::io::Write;
        let mut file = options.open(path).unwrap();
        file.write_all(bytes).unwrap();
        file.sync_all().unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn running_as_root(probe_dir: &Path) -> bool {
        let marker = probe_dir.join(".euid-probe");
        std::fs::write(&marker, b"").unwrap();
        let uid = std::fs::metadata(&marker).unwrap().uid();
        let _ = std::fs::remove_file(&marker);
        uid == 0
    }

    fn ancestors_traversable_by_others(path: &Path) -> bool {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        canonical.ancestors().all(|ancestor| {
            std::fs::metadata(ancestor)
                .map(|meta| meta.permissions().mode() & 0o001 != 0)
                .unwrap_or(false)
        })
    }

    #[test]
    fn unix_unprivileged_reader_probe() {
        let deny_raw = std::env::var_os(PROBE_DENY_ENV);
        let allow_raw = std::env::var_os(PROBE_ALLOW_ENV);
        if deny_raw.is_none() && allow_raw.is_none() {
            return;
        }
        if let Some(raw) = allow_raw {
            for path in std::env::split_paths(&raw) {
                if path.as_os_str().is_empty() {
                    continue;
                }
                std::fs::read(&path).unwrap_or_else(|error| {
                    panic!(
                        "expected public path `{}` to be readable by unprivileged account: {error}",
                        path.display()
                    )
                });
            }
        }
        if let Some(raw) = deny_raw {
            for path in std::env::split_paths(&raw) {
                if path.as_os_str().is_empty() {
                    continue;
                }
                let Err(file_err) = std::fs::File::open(&path) else {
                    panic!("unprivileged account unexpectedly opened `{}`", path.display());
                };
                assert_eq!(
                    file_err.kind(),
                    std::io::ErrorKind::PermissionDenied,
                    "expected PermissionDenied opening `{}`, got {file_err:?}",
                    path.display()
                );
                if let Err(dir_err) = std::fs::read_dir(&path) {
                    assert!(
                        matches!(
                            dir_err.kind(),
                            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotADirectory
                        ),
                        "unexpected directory error on `{}`: {dir_err:?}",
                        path.display()
                    );
                } else {
                    panic!("unprivileged account unexpectedly listed `{}`", path.display());
                }
            }
        }
        println!("{PROBE_SENTINEL}");
    }

    fn verify_unprivileged_account_denied(fixture_root: &Path, deny: &[&Path], allow: &[&Path]) {
        if !running_as_root(fixture_root) || !ancestors_traversable_by_others(fixture_root) {
            return;
        }
        let deny_joined = std::env::join_paths(deny).unwrap();
        let allow_joined = std::env::join_paths(allow).unwrap();
        let current_exe = std::env::current_exe().unwrap();

        let run_with = |exe: &Path| -> std::io::Result<std::process::Output> {
            let mut command = std::process::Command::new(exe);
            command
                .args([
                    "--exact",
                    "acme::access_boundary_tests::unix_tests::unix_unprivileged_reader_probe",
                    "--nocapture",
                ])
                .env(PROBE_DENY_ENV, &deny_joined)
                .env(PROBE_ALLOW_ENV, &allow_joined)
                .uid(UNPRIVILEGED_UID)
                .gid(UNPRIVILEGED_GID);
            command.output()
        };

        let output = match run_with(&current_exe) {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                // `CARGO_TARGET_DIR` may live under `/root` (0700). Stage an executable
                // copy inside the traversable fixture root so `65534:65534` can exec it.
                let staged_exe = fixture_root.join("unprivileged-probe-runner");
                std::fs::copy(&current_exe, &staged_exe).unwrap();
                std::fs::set_permissions(&staged_exe, std::fs::Permissions::from_mode(0o755)).unwrap();
                let result = run_with(&staged_exe);
                let _ = std::fs::remove_file(&staged_exe);
                match result {
                    Ok(output) => output,
                    Err(copy_err) if copy_err.kind() == std::io::ErrorKind::InvalidInput => return,
                    Err(copy_err) => panic!("failed to spawn unprivileged probe: {copy_err}"),
                }
            }
            // Single-UID rootless user namespaces may not map UID/GID 65534.
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => return,
            Err(error) => panic!("failed to spawn unprivileged probe: {error}"),
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains(PROBE_SENTINEL),
            "unprivileged reader probe failed (status {:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
    }

    #[test]
    fn ancestors_traversable_check_detects_non_traversable_parent() {
        let fixture = TempFixture::new("unix-ancestors");
        std::fs::set_permissions(fixture.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let isolated_tmpdir = fixture.path().join("private-tmpdir");
        let nested_fixture = isolated_tmpdir.join("child");
        std::fs::create_dir_all(&nested_fixture).unwrap();
        std::fs::set_permissions(&isolated_tmpdir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&nested_fixture, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!ancestors_traversable_by_others(&nested_fixture));
    }

    #[tokio::test]
    async fn acme_and_manual_key_rotation_enforce_unix_access_boundaries() {
        let fixture = TempFixture::new("unix-rotation");
        // Keep the outer fixture traversable (0755) so that when running as root,
        // the `nobody` subprocess reaches the exact 0700 service directories and 0600 files.
        std::fs::set_permissions(fixture.path(), std::fs::Permissions::from_mode(0o755)).unwrap();

        let state_root = fixture.path().join("acme-state");
        std::fs::create_dir(&state_root).unwrap();
        std::fs::set_permissions(&state_root, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_private_dir(&state_root);

        let config = acme_config(&state_root);
        let issuer = Issuer::new(&config, fixture.path(), Challenges::new()).unwrap();
        let namespace_dir = issuer.directory().to_path_buf();
        assert_private_dir(&state_root.join("accounts-v1"));
        assert_private_dir(&namespace_dir);

        // 1. Account lock, registration-intent.key, and account-v2-<hash>.key creation & rotation.
        let lock = super::super::account_lock::acquire(&namespace_dir).await.unwrap();
        let lock_path = namespace_dir.join("account.lock");
        assert_private_file(&lock_path);

        let storage: Arc<dyn certon::storage::Storage> = Arc::new(
            super::super::account_storage::AccountStorage::new(&namespace_dir, lock, Arc::default()),
        );
        let intent_pem = super::super::registration_intent::prepare(
            &namespace_dir,
            storage.clone(),
            &config.directory,
            &config.email,
        )
        .await
        .unwrap();
        let intent_path = namespace_dir.join("registration-intent.key");
        assert_private_file(&intent_path);

        let mut initial_account =
            certon::account::new_account(&config.email, certon::crypto::KeyType::EcdsaP256).unwrap();
        initial_account.private_key_pem = intent_pem;
        initial_account.location = "https://fixture.example/accounts/1".into();
        certon::account::save_account(storage.as_ref(), &config.directory, &initial_account)
            .await
            .unwrap();

        let snapshot_key = super::super::account_pair::snapshot(&config.directory, &config.email);
        let account_record = namespace_dir.join(
            super::super::account_pair::key(&snapshot_key)
                .unwrap()
                .unwrap()
                .record,
        );
        assert_private_file(&account_record);

        // 2. AtomicCertStore (`certificate-<hash>.identity`) initial write, staging check, and rotation.
        let issuer_key = certon::storage::legacy_issuer_key(&config.directory);
        let cert_store = AtomicCertStore::new(namespace_dir.clone(), issuer_key.clone());
        let initial_res = cert_resource(&issuer_key, "app.example.com");
        let rotated_res = cert_resource(&issuer_key, "app.example.com");
        assert_ne!(initial_res.private_key_pem, rotated_res.private_key_pem);

        certon::CertStore::save(&cert_store, &issuer_key, &initial_res)
            .await
            .unwrap();
        let loaded_initial = cert_store.load_cached("app.example.com").unwrap().unwrap();
        assert_eq!(loaded_initial.private_key_pem, initial_res.private_key_pem);

        let cert_record_path = std::fs::read_dir(&namespace_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("certificate-") && n.ends_with(".identity"))
            })
            .expect("certificate-<hash>.identity record must exist");
        assert_private_file(&cert_record_path);

        // 3. `identity_file` initial write, live `.gatel-identity-*.tmp` staging check, and rotation.
        let identity_path = issuer.identity_path("app.example.com");
        let first_pair = self_signed_pair("app.example.com");
        let second_pair = self_signed_pair("app.example.com");
        assert_ne!(first_pair.1, second_pair.1);

        super::super::identity_file::write_with(
            &identity_path,
            first_pair.0.as_bytes(),
            first_pair.1.as_bytes(),
            || {
                let staged = find_staging_files(&namespace_dir);
                assert_eq!(staged.len(), 1, "expected one live staging .tmp file");
                assert_private_file(&staged[0]);
                verify_unprivileged_account_denied(fixture.path(), &[&namespace_dir, &staged[0]], &[]);
                Ok(())
            },
        )
        .unwrap();
        assert_private_file(&identity_path);

        verify_unprivileged_account_denied(
            fixture.path(),
            &[
                &state_root,
                &namespace_dir,
                &intent_path,
                &account_record,
                &cert_record_path,
                &identity_path,
            ],
            &[],
        );

        // Rotate account snapshot, `certificate-<hash>.identity`, and `site.identity`.
        let mut rotated_account =
            certon::account::new_account(&config.email, certon::crypto::KeyType::EcdsaP256).unwrap();
        rotated_account.location = "https://fixture.example/accounts/2".into();
        certon::account::save_account(storage.as_ref(), &config.directory, &rotated_account)
            .await
            .unwrap();
        assert_private_file(&account_record);
        let reloaded_account =
            certon::account::get_account(storage.as_ref(), &config.directory, &config.email)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(reloaded_account.private_key_pem, rotated_account.private_key_pem);

        let rotated_cert_bytes = encode_cert_store_record(&rotated_res);
        super::super::identity_file::publish_with(&cert_record_path, &rotated_cert_bytes, || {
            let staged = find_staging_files(&namespace_dir);
            assert_eq!(staged.len(), 1, "expected one live cert-store staging .tmp file");
            assert_private_file(&staged[0]);
            verify_unprivileged_account_denied(fixture.path(), &[&staged[0]], &[]);
            Ok(())
        })
        .unwrap();
        assert_private_file(&cert_record_path);
        let loaded_rotated = cert_store.load_cached("app.example.com").unwrap().unwrap();
        assert_eq!(loaded_rotated.private_key_pem, rotated_res.private_key_pem);

        super::super::identity_file::write_with(
            &identity_path,
            second_pair.0.as_bytes(),
            second_pair.1.as_bytes(),
            || {
                let staged = find_staging_files(&namespace_dir);
                assert_eq!(staged.len(), 1, "expected one live rotation staging .tmp file");
                assert_private_file(&staged[0]);
                verify_unprivileged_account_denied(fixture.path(), &[&staged[0]], &[]);
                Ok(())
            },
        )
        .unwrap();
        assert_private_file(&identity_path);
        let reloaded_identity = super::super::identity_file::read(&identity_path)
            .unwrap()
            .unwrap();
        assert_eq!(reloaded_identity.key(), second_pair.1.as_bytes());
        assert!(find_staging_files(&namespace_dir).is_empty());

        verify_unprivileged_account_denied(
            fixture.path(),
            &[
                &namespace_dir,
                &intent_path,
                &account_record,
                &cert_record_path,
                &identity_path,
            ],
            &[],
        );

        // 4. File-level 0600 isolation & external manual TLS key rotation inside a 0755 directory.
        let manual_dir = fixture.path().join("manual-tls");
        std::fs::create_dir(&manual_dir).unwrap();
        std::fs::set_permissions(&manual_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cert_path = manual_dir.join("cert.pem");
        let key_path = manual_dir.join("key.pem");
        write_mode(&cert_path, first_pair.0.as_bytes(), 0o644);
        write_mode(&key_path, first_pair.1.as_bytes(), 0o600);

        let observations = ServerMaterial::default();
        let initial_chain = observations.read(&cert_path, Secrecy::Public).unwrap();
        let initial_key = observations.read(&key_path, Secrecy::Private).unwrap();
        Certificate::from_pem(&initial_chain, &initial_key, "manual-initial").unwrap();
        assert!(!observations.changed());

        let file_identity = manual_dir.join("direct.identity");
        super::super::identity_file::write_with(
            &file_identity,
            first_pair.0.as_bytes(),
            first_pair.1.as_bytes(),
            || {
                let staged = find_staging_files(&manual_dir);
                assert_eq!(staged.len(), 1);
                assert_private_file(&staged[0]);
                // `manual_dir` is 0755 so `nobody` traverses straight to the file inode itself.
                verify_unprivileged_account_denied(fixture.path(), &[&key_path, &staged[0]], &[&cert_path]);
                Ok(())
            },
        )
        .unwrap();
        verify_unprivileged_account_denied(fixture.path(), &[&key_path, &file_identity], &[&cert_path]);

        // External rotation mistake: staging `.tmp` at 0644 and renaming over 0600 `key.pem`
        // replaces the inode with a 0644 file, which Gatel must refuse on reload.
        let cert_tmp = manual_dir.join("cert.pem.tmp");
        let key_tmp = manual_dir.join("key.pem.tmp");
        write_mode(&cert_tmp, second_pair.0.as_bytes(), 0o644);
        write_mode(&key_tmp, second_pair.1.as_bytes(), 0o644);
        std::fs::rename(&cert_tmp, &cert_path).unwrap();
        std::fs::rename(&key_tmp, &key_path).unwrap();
        assert!(observations.changed());
        let leak_err = Certificate::from_pem_files(&cert_path, &key_path).unwrap_err();
        assert!(leak_err.contains("readable by group or others"), "{leak_err}");

        // Proper external rotation (`umask 077` / `0600` on `.tmp` before `mv`).
        write_mode(&key_tmp, second_pair.1.as_bytes(), 0o600);
        verify_unprivileged_account_denied(fixture.path(), &[&key_tmp], &[&cert_path]);
        std::fs::rename(&key_tmp, &key_path).unwrap();
        assert_private_file(&key_path);
        let reloaded_cert = Certificate::from_pem_files(&cert_path, &key_path).unwrap();
        assert_eq!(reloaded_cert.certified.cert.len(), 1);

        super::super::identity_file::write_with(
            &file_identity,
            second_pair.0.as_bytes(),
            second_pair.1.as_bytes(),
            || {
                let staged = find_staging_files(&manual_dir);
                assert_eq!(staged.len(), 1);
                assert_private_file(&staged[0]);
                verify_unprivileged_account_denied(fixture.path(), &[&staged[0]], &[&cert_path]);
                Ok(())
            },
        )
        .unwrap();
        verify_unprivileged_account_denied(fixture.path(), &[&key_path, &file_identity], &[&cert_path]);
    }
}

#[cfg(windows)]
mod windows_tests {
    use super::*;

    /// Trustees that must never hold an Allow ACE on a private key directory,
    /// `.tmp` staging file, or post-rotation credential file.
    const FORBIDDEN_TRUSTEES: &[&str] = &[
        "BU",           // BUILTIN\Users
        "S-1-5-32-545", // BUILTIN\Users
        "AU",           // NT AUTHORITY\Authenticated Users
        "S-1-5-11",     // NT AUTHORITY\Authenticated Users
        "WD",           // Everyone (World)
        "S-1-1-0",      // Everyone (World)
        "BG",           // BUILTIN\Guests
        "S-1-5-32-546", // BUILTIN\Guests
        "AN",           // NT AUTHORITY\ANONYMOUS LOGON
        "S-1-5-7",      // NT AUTHORITY\ANONYMOUS LOGON
        "IU",           // NT AUTHORITY\INTERACTIVE
        "S-1-5-4",      // NT AUTHORITY\INTERACTIVE
        "NU",           // NT AUTHORITY\NETWORK
        "S-1-5-2",      // NT AUTHORITY\NETWORK
    ];

    #[derive(Debug)]
    struct SddlAce {
        ace_type: String,
        ace_flags: String,
        rights: String,
        trustee: String,
    }

    #[derive(Debug)]
    struct ParsedDacl {
        raw: String,
        flags: String,
        aces: Vec<SddlAce>,
    }

    fn current_user_sid() -> String {
        let output = std::process::Command::new("whoami")
            .args(["/user", "/nh"])
            .output()
            .expect("whoami /user must execute on Windows");
        assert!(
            output.status.success(),
            "whoami failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let line = String::from_utf8_lossy(&output.stdout);
        let sid = line
            .split_whitespace()
            .last()
            .unwrap_or_default()
            .trim_matches('"')
            .to_string();
        assert!(
            sid.starts_with("S-1-"),
            "unexpected SID format from whoami: {line:?}"
        );
        sid
    }

    fn restrict_directory_dacl(directory: &Path, service_sid: &str) {
        let service_grant = format!("*{service_sid}:(OI)(CI)F");
        let output = std::process::Command::new("icacls")
            .arg(directory)
            .args([
                "/inheritance:r",
                "/grant:r",
                &service_grant,
                "*S-1-5-18:(OI)(CI)F",
                "*S-1-5-32-544:(OI)(CI)F",
                "/remove",
                "*S-1-5-32-545",
                "*S-1-5-11",
                "*S-1-1-0",
                "*S-1-5-32-546",
                "*S-1-5-7",
            ])
            .output()
            .expect("icacls must execute on Windows");
        assert!(
            output.status.success(),
            "icacls failed on `{}`:\nstdout: {}\nstderr: {}",
            directory.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn read_dacl_sddl(target: &Path, scratch_dir: &Path) -> ParsedDacl {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let acl_file = scratch_dir.join(format!("saved-{}.acl", NEXT.fetch_add(1, Ordering::Relaxed)));
        let output = std::process::Command::new("icacls")
            .arg(target)
            .arg("/save")
            .arg(&acl_file)
            .output()
            .expect("icacls /save must execute on Windows");
        assert!(
            output.status.success(),
            "icacls /save failed for `{}`:\nstdout: {}\nstderr: {}",
            target.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes = std::fs::read(&acl_file).unwrap();
        let _ = std::fs::remove_file(&acl_file);
        let (pairs, remainder) = bytes.as_chunks::<2>();
        assert!(remainder.is_empty(), "icacls /save output must be UTF-16LE");
        let units: Vec<u16> = pairs.iter().copied().map(u16::from_le_bytes).collect();
        let units = units.strip_prefix(&[0xFEFF]).unwrap_or(&units);
        let decoded = String::from_utf16(units).expect("valid UTF-16LE from icacls /save");
        let sddl = decoded
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("D:"))
            .unwrap_or_else(|| panic!("missing D: SDDL line for `{}` in {decoded:?}", target.display()))
            .to_string();
        parse_dacl_sddl(&sddl)
    }

    fn parse_dacl_sddl(sddl: &str) -> ParsedDacl {
        let rest = sddl.strip_prefix("D:").expect("DACL SDDL starts with D:");
        let first_paren = rest.find('(').unwrap_or(rest.len());
        let flags = rest[..first_paren].to_string();
        let mut aces = Vec::new();
        let mut cursor = &rest[first_paren..];
        while let Some(after_open) = cursor.strip_prefix('(') {
            let close = after_open.find(')').expect("terminated SDDL ACE");
            let entry = &after_open[..close];
            let fields: Vec<&str> = entry.split(';').collect();
            assert_eq!(fields.len(), 6, "SDDL ACE must have 6 fields: {entry:?}");
            aces.push(SddlAce {
                ace_type: fields[0].to_string(),
                ace_flags: fields[1].to_string(),
                rights: fields[2].to_string(),
                trustee: fields[5].to_string(),
            });
            cursor = &after_open[close + 1..];
        }
        ParsedDacl {
            raw: sddl.to_string(),
            flags,
            aces,
        }
    }

    fn assert_no_unprivileged_access(dacl: &ParsedDacl, path: &Path) {
        for ace in &dacl.aces {
            if ace.ace_type.eq_ignore_ascii_case("A") {
                assert!(
                    !FORBIDDEN_TRUSTEES
                        .iter()
                        .any(|forbidden| ace.trustee.eq_ignore_ascii_case(forbidden)),
                    "unprivileged trustee `{}` was granted access `{}` on `{}` (SDDL: {})",
                    ace.trustee,
                    ace.rights,
                    path.display(),
                    dacl.raw
                );
            }
        }
    }

    /// Windows SDDL (`icacls /save`) abbreviates well-known SIDs such as the
    /// built-in local Administrator (`S-1-5-21-<domain>-500` -> `LA`), LocalSystem
    /// (`S-1-5-18` -> `SY`), LocalService (`S-1-5-19` -> `LS`), and NetworkService
    /// (`S-1-5-20` -> `NS`).
    fn trustee_matches_sid(trustee: &str, sid: &str) -> bool {
        trustee.eq_ignore_ascii_case(sid)
            || (sid.starts_with("S-1-5-21-") && sid.ends_with("-500") && trustee.eq_ignore_ascii_case("LA"))
            || (sid.eq_ignore_ascii_case("S-1-5-18") && trustee.eq_ignore_ascii_case("SY"))
            || (sid.eq_ignore_ascii_case("S-1-5-19") && trustee.eq_ignore_ascii_case("LS"))
            || (sid.eq_ignore_ascii_case("S-1-5-20") && trustee.eq_ignore_ascii_case("NS"))
    }

    fn assert_restricted_root_dir(target: &Path, service_sid: &str, scratch_dir: &Path) {
        let dacl = read_dacl_sddl(target, scratch_dir);
        assert!(
            dacl.flags.contains('P'),
            "root directory `{}` must disable parent ACL inheritance (expected P in `{}`)",
            target.display(),
            dacl.raw
        );
        assert_no_unprivileged_access(&dacl, target);
        assert!(
            dacl.aces.iter().any(|ace| {
                ace.ace_type == "A"
                    && trustee_matches_sid(&ace.trustee, service_sid)
                    && ace.ace_flags.contains("OI")
                    && ace.ace_flags.contains("CI")
                    && ace.rights == "FA"
            }),
            "root directory `{}` missing (OI)(CI)FA for service SID `{service_sid}`: {}",
            target.display(),
            dacl.raw
        );
    }

    fn assert_inherited_nested_dir(target: &Path, service_sid: &str, scratch_dir: &Path) {
        let dacl = read_dacl_sddl(target, scratch_dir);
        assert_no_unprivileged_access(&dacl, target);
        assert!(
            dacl.aces.iter().any(|ace| {
                ace.ace_type == "A"
                    && trustee_matches_sid(&ace.trustee, service_sid)
                    && ace.ace_flags.contains("OI")
                    && ace.ace_flags.contains("CI")
                    && ace.ace_flags.contains("ID")
                    && ace.rights == "FA"
            }),
            "nested directory `{}` did not inherit (OI)(CI)(ID)FA for `{service_sid}`: {}",
            target.display(),
            dacl.raw
        );
    }

    fn assert_inherited_private_file(target: &Path, service_sid: &str, scratch_dir: &Path) {
        let dacl = read_dacl_sddl(target, scratch_dir);
        assert_no_unprivileged_access(&dacl, target);
        assert!(
            dacl.aces.iter().any(|ace| {
                ace.ace_type == "A"
                    && trustee_matches_sid(&ace.trustee, service_sid)
                    && ace.ace_flags.contains("ID")
                    && ace.rights == "FA"
            }),
            "private file `{}` did not inherit (ID)FA for `{service_sid}`: {}",
            target.display(),
            dacl.raw
        );
    }

    #[test]
    fn sddl_trustee_matches_local_administrator_abbreviation_only_for_rid_500() {
        let runner_admin = "S-1-5-21-1326781838-1725453237-3268527573-500";
        let regular_user = "S-1-5-21-1326781838-1725453237-3268527573-1001";
        let dacl = parse_dacl_sddl("D:AI(A;ID;FA;;;SY)(A;ID;FA;;;S-1-5-32-544)(A;ID;FA;;;LA)");
        assert_no_unprivileged_access(&dacl, Path::new("account.lock"));
        assert!(
            dacl.aces
                .iter()
                .any(|ace| trustee_matches_sid(&ace.trustee, runner_admin))
        );
        assert!(
            !dacl
                .aces
                .iter()
                .any(|ace| trustee_matches_sid(&ace.trustee, regular_user))
        );
    }

    #[tokio::test]
    async fn acme_and_manual_key_rotation_inherit_restricted_windows_dacl() {
        let fixture = TempFixture::new("win-rotation");
        let scratch = fixture.path().join("acl-scratch");
        std::fs::create_dir(&scratch).unwrap();

        let service_sid = current_user_sid();
        let protected_root = fixture.path().join("protected");
        std::fs::create_dir(&protected_root).unwrap();
        restrict_directory_dacl(&protected_root, &service_sid);
        assert_restricted_root_dir(&protected_root, &service_sid, &scratch);

        // 1. ACME namespace creation (`state\accounts-v1\<hash>`) inherits `(OI)(CI)` with zero broad ACEs.
        let state_dir = protected_root.join("acme-state");
        let config = acme_config(&state_dir);
        let issuer = Issuer::new(&config, &protected_root, Challenges::new()).unwrap();
        let namespace_dir = issuer.directory().to_path_buf();

        assert_inherited_nested_dir(&state_dir, &service_sid, &scratch);
        assert_inherited_nested_dir(&state_dir.join("accounts-v1"), &service_sid, &scratch);
        assert_inherited_nested_dir(&namespace_dir, &service_sid, &scratch);

        // 2. Account lock, registration-intent.key, and account-v2-<hash>.key creation & rotation.
        let lock = super::super::account_lock::acquire(&namespace_dir).await.unwrap();
        let lock_path = namespace_dir.join("account.lock");
        assert_inherited_private_file(&lock_path, &service_sid, &scratch);

        let storage: Arc<dyn certon::storage::Storage> = Arc::new(
            super::super::account_storage::AccountStorage::new(&namespace_dir, lock, Arc::default()),
        );
        let intent_pem = super::super::registration_intent::prepare(
            &namespace_dir,
            storage.clone(),
            &config.directory,
            &config.email,
        )
        .await
        .unwrap();
        let intent_path = namespace_dir.join("registration-intent.key");
        assert_inherited_private_file(&intent_path, &service_sid, &scratch);

        let mut initial_account =
            certon::account::new_account(&config.email, certon::crypto::KeyType::EcdsaP256).unwrap();
        initial_account.private_key_pem = intent_pem;
        initial_account.location = "https://fixture.example/accounts/1".into();
        certon::account::save_account(storage.as_ref(), &config.directory, &initial_account)
            .await
            .unwrap();

        let snapshot_key = super::super::account_pair::snapshot(&config.directory, &config.email);
        let account_record = namespace_dir.join(
            super::super::account_pair::key(&snapshot_key)
                .unwrap()
                .unwrap()
                .record,
        );
        assert_inherited_private_file(&account_record, &service_sid, &scratch);

        // Rotate account snapshot to a new private key and verify post-rotation DACL & reload.
        let mut rotated_account =
            certon::account::new_account(&config.email, certon::crypto::KeyType::EcdsaP256).unwrap();
        rotated_account.location = "https://fixture.example/accounts/2".into();
        certon::account::save_account(storage.as_ref(), &config.directory, &rotated_account)
            .await
            .unwrap();
        assert_inherited_private_file(&account_record, &service_sid, &scratch);
        let reloaded_account =
            certon::account::get_account(storage.as_ref(), &config.directory, &config.email)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(reloaded_account.private_key_pem, rotated_account.private_key_pem);

        // 3. `AtomicCertStore` (`certificate-<hash>.identity`) initial save, staging `.tmp`, and rotation.
        let issuer_key = certon::storage::legacy_issuer_key(&config.directory);
        let cert_store = AtomicCertStore::new(namespace_dir.clone(), issuer_key.clone());
        let initial_res = cert_resource(&issuer_key, "app.example.com");
        let rotated_res = cert_resource(&issuer_key, "app.example.com");
        assert_ne!(initial_res.private_key_pem, rotated_res.private_key_pem);

        certon::CertStore::save(&cert_store, &issuer_key, &initial_res)
            .await
            .unwrap();
        let loaded_initial = cert_store.load_cached("app.example.com").unwrap().unwrap();
        assert_eq!(loaded_initial.private_key_pem, initial_res.private_key_pem);

        let cert_record_path = std::fs::read_dir(&namespace_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("certificate-") && n.ends_with(".identity"))
            })
            .expect("certificate-<hash>.identity record must exist");
        assert_inherited_private_file(&cert_record_path, &service_sid, &scratch);

        let rotated_cert_bytes = encode_cert_store_record(&rotated_res);
        super::super::identity_file::publish_with(&cert_record_path, &rotated_cert_bytes, || {
            let staged = find_staging_files(&namespace_dir);
            assert_eq!(staged.len(), 1, "expected one live cert-store staging .tmp file");
            assert_inherited_private_file(&staged[0], &service_sid, &scratch);
            Ok(())
        })
        .unwrap();
        assert_inherited_private_file(&cert_record_path, &service_sid, &scratch);
        let loaded_rotated = cert_store.load_cached("app.example.com").unwrap().unwrap();
        assert_eq!(loaded_rotated.private_key_pem, rotated_res.private_key_pem);

        // 4. `identity_file` initial write, `.gatel-identity-*.tmp` staging check, and post-rotation check.
        let identity_path = issuer.identity_path("app.example.com");
        let first_pair = self_signed_pair("app.example.com");
        let second_pair = self_signed_pair("app.example.com");
        assert_ne!(first_pair.1, second_pair.1);

        super::super::identity_file::write_with(
            &identity_path,
            first_pair.0.as_bytes(),
            first_pair.1.as_bytes(),
            || {
                let staged = find_staging_files(&namespace_dir);
                assert_eq!(staged.len(), 1, "expected one live initial staging .tmp file");
                assert_inherited_private_file(&staged[0], &service_sid, &scratch);
                Ok(())
            },
        )
        .unwrap();
        assert_inherited_private_file(&identity_path, &service_sid, &scratch);
        let initial_loaded = super::super::identity_file::read(&identity_path)
            .unwrap()
            .unwrap();
        assert_eq!(initial_loaded.key(), first_pair.1.as_bytes());

        super::super::identity_file::write_with(
            &identity_path,
            second_pair.0.as_bytes(),
            second_pair.1.as_bytes(),
            || {
                let staged = find_staging_files(&namespace_dir);
                assert_eq!(staged.len(), 1, "expected one live rotation staging .tmp file");
                assert_inherited_private_file(&staged[0], &service_sid, &scratch);
                Ok(())
            },
        )
        .unwrap();
        assert_inherited_private_file(&identity_path, &service_sid, &scratch);
        let rotated_loaded = super::super::identity_file::read(&identity_path)
            .unwrap()
            .unwrap();
        assert_eq!(rotated_loaded.key(), second_pair.1.as_bytes());
        assert!(find_staging_files(&namespace_dir).is_empty());

        // 5. Manual TLS private key initial load and same-directory `.tmp` atomic rotation.
        let manual_dir = protected_root.join("manual-tls");
        std::fs::create_dir(&manual_dir).unwrap();
        assert_inherited_nested_dir(&manual_dir, &service_sid, &scratch);

        let cert_path = manual_dir.join("cert.pem");
        let key_path = manual_dir.join("key.pem");
        std::fs::write(&cert_path, first_pair.0.as_bytes()).unwrap();
        crate::certificate::write_key(&key_path, &first_pair.1);
        assert_inherited_private_file(&key_path, &service_sid, &scratch);

        let observations = ServerMaterial::default();
        let chain = observations.read(&cert_path, Secrecy::Public).unwrap();
        let key = observations.read(&key_path, Secrecy::Private).unwrap();
        Certificate::from_pem(&chain, &key, "manual-initial").unwrap();
        assert!(!observations.changed());

        let cert_tmp = manual_dir.join("cert.pem.tmp");
        let key_tmp = manual_dir.join("key.pem.tmp");
        std::fs::write(&cert_tmp, second_pair.0.as_bytes()).unwrap();
        std::fs::write(&key_tmp, second_pair.1.as_bytes()).unwrap();
        assert_inherited_private_file(&key_tmp, &service_sid, &scratch);

        std::fs::rename(&cert_tmp, &cert_path).unwrap();
        std::fs::rename(&key_tmp, &key_path).unwrap();
        assert!(observations.changed());
        assert_inherited_private_file(&key_path, &service_sid, &scratch);
        let reloaded = Certificate::from_pem_files(&cert_path, &key_path).unwrap();
        assert_eq!(reloaded.certified.cert.len(), 1);
    }

    #[test]
    fn windows_rename_preserves_staging_directory_dacl_across_directory_move() {
        let fixture = TempFixture::new("win-staging-pitfall");
        let scratch = fixture.path().join("acl-scratch");
        std::fs::create_dir(&scratch).unwrap();
        let service_sid = current_user_sid();

        let restricted_dir = fixture.path().join("restricted-keys");
        std::fs::create_dir(&restricted_dir).unwrap();
        restrict_directory_dacl(&restricted_dir, &service_sid);

        let permissive_staging = fixture.path().join("permissive-staging");
        std::fs::create_dir(&permissive_staging).unwrap();
        let grant_users = std::process::Command::new("icacls")
            .arg(&permissive_staging)
            .args(["/grant", "*S-1-5-32-545:(OI)(CI)R"])
            .output()
            .unwrap();
        assert!(grant_users.status.success());

        // A `.tmp` file created in a permissive directory carries `BUILTIN\Users` (`BU`)
        // across `std::fs::rename` (`MoveFileEx`) into the restricted directory!
        let leaked_tmp = permissive_staging.join("leaked.key.tmp");
        let target_key = restricted_dir.join("server.key");
        std::fs::write(&leaked_tmp, b"leaked-staging-example").unwrap();
        std::fs::rename(&leaked_tmp, &target_key).unwrap();
        let leaked_dacl = read_dacl_sddl(&target_key, &scratch);
        assert!(
            leaked_dacl.aces.iter().any(|ace| {
                ace.ace_type == "A"
                    && (ace.trustee.eq_ignore_ascii_case("BU")
                        || ace.trustee.eq_ignore_ascii_case("S-1-5-32-545"))
            }),
            "expected MoveFileEx from permissive directory to retain BUILTIN\\Users ACE: {}",
            leaked_dacl.raw
        );

        // Staging `.tmp` inside the restricted `(OI)(CI)` directory itself replaces the target
        // with a clean inherited DACL granting zero access to `BUILTIN\Users`.
        let safe_tmp = restricted_dir.join("server.key.tmp");
        std::fs::write(&safe_tmp, b"safe-in-place-staging").unwrap();
        assert_inherited_private_file(&safe_tmp, &service_sid, &scratch);
        std::fs::rename(&safe_tmp, &target_key).unwrap();
        assert_inherited_private_file(&target_key, &service_sid, &scratch);
    }
}
