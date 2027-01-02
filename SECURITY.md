# Security Policy

## Reporting a Vulnerability

If you discover a security vulnerability in Gatel, please report it responsibly.

**Do NOT open a public GitHub issue for security vulnerabilities.**

Instead, please report security issues by emailing the maintainers directly or
using [GitHub's private vulnerability reporting](https://github.com/salvo-rs/gatel/security/advisories/new).

Include the following in your report:

- Description of the vulnerability
- Steps to reproduce
- Potential impact
- Suggested fix (if any)

We will acknowledge receipt within 48 hours and aim to provide a fix within 7
days for critical issues.

## Supported Versions

| Version | Supported          |
|---------|--------------------|
| latest  | Yes                |
| < latest| Best effort        |

## Security Best Practices

When deploying Gatel in production:

- **Keep Gatel updated** to the latest version.
- **Use TLS** for all public-facing traffic (`tls` block in config).
- **Restrict the admin API** — bind it to `127.0.0.1` or use firewall rules.
- **Limit file server roots** — avoid serving sensitive directories.
- **Use rate limiting** to protect against abuse.
- **Run as a non-root user** — the systemd unit drops privileges automatically.
- **Lock down and verify private key, ACME, and `file:` secret directories** — verify service-account read/write access and unprivileged local-account denial across initial creation, temporary staging files, and post-rotation replacements (see below).
- **Review config** with `gatel validate` before deploying changes.

## Private Key and Secret Directory Access Verification

On Unix, Gatel creates ACME account namespace directories (`accounts-v1/<hash>/`) with mode `0700`, writes ACME staging and identity files (`.gatel-identity-<pid>-<seq>.tmp`, `certificate-<hash>.identity`, `account-v2-<hash>.key`, `registration-intent.key`, `account.lock`) with mode `0600`, and refuses private keys or `file:` secrets whose mode allows group or world access (`mode & 0o077 != 0`). On Windows, NTFS security descriptors do not map onto POSIX permission bits, so Gatel relies on inherited directory DACLs configured by the operator.

Before placing production traffic on a host, run the following four-stage verification for **both**:

- **ACME storage roots** (`acme { directory ... }`, containing `accounts-v1/<hash>/certificate-<hash>.identity`, `account-v2-<hash>.key`, `registration-intent.key`, `account.lock`, and `.gatel-identity-<pid>-<seq>.tmp`), and
- **Manual TLS private key and `file:` secret directories** (inbound/outbound TLS `key`, `--admin-token-file`, `--admin-read-token-file`, `basic-auth` `file:` hashes, and checkpoint journals).

### 1. Service Account Preparation

Run Gatel under a dedicated, non-interactive service account and lock down the parent directory before writing keys or starting the process:

- **Windows (NTFS)** — use an elevated PowerShell session and a trusted parent directory that ordinary users cannot modify. Substitute the actual service identity. Run this for each **new** storage root. The example stops if the target already exists.

  ```powershell
  $root = 'C:\ProgramData\gatel\secrets'
  $service = 'NT SERVICE\gatel'
  New-Item -ItemType Directory -Path $root -ErrorAction Stop | Out-Null
  icacls $root /inheritance:r /grant:r `
    "${service}:(OI)(CI)F" "*S-1-5-18:(OI)(CI)F" "*S-1-5-32-544:(OI)(CI)F"
  if ($LASTEXITCODE -ne 0) { throw 'Failed to restrict the new directory' }
  icacls $root
  if ($LASTEXITCODE -ne 0) { throw 'Failed to inspect the new directory' }
  ```

  Before writing any secrets, confirm that only the service account, SYSTEM and Administrators have access, each with `(OI)(CI)(F)` and no inherited entries. Stop if any other entry or unexpected child exists.

  **Existing installations** — never recursively reset permissions on a populated tree. A reset can expose keys through permissions inherited from the parent. Stop writers, leave the original ACLs intact, and provision a fresh restricted root as above. Recreate directories and files inside it without copying security descriptors or moving files from the old tree. Verify the new tree and both accounts as described below before switching paths. Keep the original protected until securely retired.

- **Unix (`0700` directory + `0600` files + `umask 077`)** — create the directory with mode `0700` owned by the service account and configure `UMask=0077` in the service unit (and `umask 077` in any external key-provisioning job):

  ```sh
  install -d -m 0700 -o gatel -g gatel /var/lib/gatel/acme /etc/gatel/secrets
  ```

### 2. Directory Inheritance Verification

After Gatel initializes ACME storage (`accounts-v1/<hash>/`) or nested secret subdirectories, verify that newly created directories inherited the restricted policy:

- **Windows**: Run `icacls "C:\ProgramData\gatel\secrets\accounts-v1" /T` and verify every nested directory carries `(I)(OI)(CI)(F)` for the service account, `SYSTEM`, and `Administrators`, with **zero** entries for `BUILTIN\Users`, `NT AUTHORITY\Authenticated Users`, or `Everyone`.
- **Unix**: Run `stat -c '%a %U:%G %n' /var/lib/gatel/acme/accounts-v1/*` (or `stat -f '%Lp %Su:%Sg %N'` on macOS/BSD) and confirm `700 gatel:gatel`. `Issuer::new` refuses startup if an existing ACME namespace directory has `mode & 0o077 != 0`.

### 3. Temporary Staging Files and Atomic Rotation

Atomic credential updates never overwrite an active key file in place:

- **ACME renewals and snapshots**: Gatel stages each update in the same directory as its destination. For example, it flushes `.gatel-identity-<pid>-<seq>.tmp` to disk and renames it over `certificate-<hash>.identity`.
- **External TLS key and `file:` secret rotation**: Provisioning tools should stage `<name>.tmp` in the **same restricted target directory**, flush, and atomically rename (`mv` / `MoveFileEx`) into place.
- **Windows DACL pitfall**: Same-volume `MoveFileEx` / `rename` **preserves the `.tmp` file's DACL** inherited from the directory where `.tmp` was created. Restricting only an existing `.key` file (or staging `.tmp` in `%TEMP%` or another directory readable by `BUILTIN\Users` before moving it into place) leaves the rotated key readable by local users! Always lock down the parent directory with `(OI)(CI)` inheritance and stage `.tmp` files inside that restricted directory.
- **Unix mode requirement**: Gatel opens `.gatel-identity-*.tmp` with mode `0600`. External rotation scripts must create `.tmp` files with mode `0600` (`umask 077` or `install -m 0600`) before `mv`: `rename` replaces the target inode with the `.tmp` inode, so a `0644` `.tmp` file both leaks key bytes during staging and causes Gatel's `check_permissions` (`mode & 0o077 == 0`) to reject the reload.

### 4. Post-Rotation / Post-Renewal Two-Account Verification

Because rotation creates a brand-new file/inode rather than mutating the old one in place, verify access boundaries both on initial deployment and after triggering a certificate renewal or key rotation:

1. **Service account verification (must succeed)**:
   - Confirm the Gatel service account can create, read, and reload initial credentials, write `.gatel-identity-*.tmp` (or external `.tmp`) staging files, and reload rotated `certificate-<hash>.identity`, `account-v2-<hash>.key`, `registration-intent.key`, manual TLS `.key`, and `file:` secret files without permission errors.
2. **Unrelated ordinary local account verification (must fail with Access Denied)**:
   - Using an unrelated, unprivileged local user account (not the service account, not in `Administrators`, `root`, or the `gatel` group), verify that listing the directory and reading initial private keys, `.gatel-identity-*.tmp` staging files, and **post-rotation new key/identity files** all fail:
   - **Windows** (from a session running as an ordinary local user such as `audit-reader`):
     ```powershell
     Get-ChildItem "C:\ProgramData\gatel\secrets" -ErrorAction Stop
     [System.IO.File]::OpenRead("C:\ProgramData\gatel\secrets\server.key").Dispose()
     # Both commands must fail with UnauthorizedAccessException (Access is denied).
     ```
   - **Unix**:
     ```sh
     runuser -u nobody -- ls /var/lib/gatel/acme/accounts-v1
     runuser -u nobody -- cat /etc/gatel/secrets/server.key >/dev/null
     # Both commands must fail with "Permission denied".
     ```

## Disclosure Policy

- We follow [coordinated disclosure](https://en.wikipedia.org/wiki/Coordinated_vulnerability_disclosure).
- Security fixes are released as patch versions.
- A security advisory is published on GitHub after the fix is available.
