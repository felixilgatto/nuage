//! Protection of `rclone.conf`, which holds the OAuth tokens.
//!
//! With a keyring (the Secret portal in the Flatpak, the Secret Service
//! natively), `rclone.conf` is encrypted with a random password stored in
//! it, passed to rclone as `RCLONE_CONFIG_PASS`. Without one (a headless
//! server), the file stays plain, readable by the user only (`0600`), and
//! `nuage status` says so. `NUAGE_KEYRING=off` forces the second mode.
//!
//! In the Flatpak the password may be in either of two stores: the Secret
//! portal's, or the Secret Service on a desktop without that portal. At
//! login the portal may not be there *yet*, so a password is only trusted
//! once it opens `rclone.conf`, and none is ever created for a file that is
//! already encrypted.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use nuage_core::{Error, Result};

/// How long the keyring may take to answer at the first try. Past it, a
/// plain `rclone.conf` stays plain (a headless machine has no keyring).
pub(crate) const KEYRING_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the keyring may take to answer once an encrypted `rclone.conf`
/// is waiting for it: long enough to type the password of an unlock prompt.
pub(crate) const KEYRING_UNLOCK_TIMEOUT: Duration = Duration::from_secs(120);

const ENCRYPTED_HEADER: &str = "# Encrypted rclone configuration File";

/// How `rclone.conf` is protected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Protection {
    /// Encrypted with this password.
    Encrypted(String),
    /// Plain text, mode 0600.
    Plain,
}

fn attributes(config: &Path) -> HashMap<String, String> {
    HashMap::from([
        ("application".to_owned(), nuage_core::APP_ID.to_owned()),
        ("purpose".to_owned(), "rclone-config".to_owned()),
        ("path".to_owned(), config.display().to_string()),
    ])
}

/// Where a password may be kept.
#[derive(Debug, Clone)]
enum Store {
    /// The Flatpak's own keyring file, whose key the Secret portal holds.
    Portal,
    /// The Secret Service of the desktop.
    SecretService,
    /// A keyring file with a known key.
    #[cfg(test)]
    File(std::path::PathBuf),
}

impl Store {
    /// The stores to look in, the preferred one first.
    fn all() -> &'static [Self] {
        if Path::new("/.flatpak-info").exists() {
            &[Self::Portal, Self::SecretService]
        } else {
            &[Self::SecretService]
        }
    }

    /// Opens this store and no other: `oo7::Keyring::new` silently takes
    /// the Secret Service when the portal is missing.
    async fn open(&self) -> std::result::Result<oo7::Keyring, String> {
        let keyring = match self {
            Self::Portal => oo7::Keyring::File(Arc::new(
                oo7::file::Keyring::load_default()
                    .await
                    .map_err(|e| e.to_string())?,
            )),
            Self::SecretService => {
                let service = oo7::dbus::Service::new().await.map_err(|e| e.to_string())?;
                oo7::Keyring::DBus(
                    service
                        .default_collection()
                        .await
                        .map_err(|e| e.to_string())?,
                )
            }
            #[cfg(test)]
            Self::File(path) => oo7::Keyring::File(Arc::new(
                oo7::file::Keyring::load(path, oo7::Secret::from(vec![7; 64]))
                    .await
                    .map_err(|e| e.to_string())?,
            )),
        };
        keyring.unlock().await.map_err(|e| e.to_string())?;
        Ok(keyring)
    }
}

/// The passwords of `config` in the keyring.
async fn stored_passwords(
    keyring: &oo7::Keyring,
    config: &Path,
) -> std::result::Result<Vec<String>, String> {
    let items = keyring
        .search_items(&attributes(config))
        .await
        .map_err(|e| e.to_string())?;
    let mut passwords = Vec::new();
    for item in items {
        let secret = item.secret().await.map_err(|e| e.to_string())?;
        passwords.push(
            String::from_utf8(secret.as_bytes().to_vec())
                .map_err(|_| "the stored password is not text".to_owned())?,
        );
    }
    Ok(passwords)
}

async fn create_password(
    keyring: &oo7::Keyring,
    config: &Path,
) -> std::result::Result<String, String> {
    let mut bytes = [0u8; 32];
    std::io::Read::read_exact(
        &mut std::fs::File::open("/dev/urandom").map_err(|e| e.to_string())?,
        &mut bytes,
    )
    .map_err(|e| e.to_string())?;
    let password: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    keyring
        .create_item(
            "Nuage: password of the rclone configuration",
            &attributes(config),
            password.as_str(),
            true,
        )
        .await
        .map_err(|e| e.to_string())?;
    tracing::info!("created the rclone configuration password in the keyring");
    Ok(password)
}

/// The password to encrypt a plain `config` with, from the first store that
/// works, created if missing.
async fn new_password(config: &Path, stores: &[Store]) -> Option<String> {
    for store in stores {
        let password = async {
            let keyring = store.open().await?;
            match stored_passwords(&keyring, config).await?.pop() {
                Some(password) => Ok(password),
                None => create_password(&keyring, config).await,
            }
        };
        match password.await {
            Ok(password) => return Some(password),
            Err(e) => tracing::info!(?store, error = %e, "no keyring available"),
        }
    }
    None
}

/// The stored password that opens the encrypted `config`.
async fn matching_password(
    config: &Path,
    rclone: &Path,
    stores: &[Store],
) -> Result<Option<String>> {
    for store in stores {
        let passwords = async { stored_passwords(&store.open().await?, config).await };
        let passwords = match passwords.await {
            Ok(passwords) => passwords,
            Err(e) => {
                tracing::info!(?store, error = %e, "no keyring available");
                continue;
            }
        };
        for password in passwords {
            if encryption(rclone, "check", config, &password)
                .await?
                .status
                .success()
            {
                return Ok(Some(password));
            }
            tracing::warn!(?store, "this keyring's password does not open rclone.conf");
        }
    }
    Ok(None)
}

/// Runs `rclone config encryption <action>` with this password.
async fn encryption(
    rclone: &Path,
    action: &str,
    config: &Path,
    password: &str,
) -> Result<std::process::Output> {
    tokio::process::Command::new(rclone)
        .args(["config", "encryption", action])
        .args(["--password-command", "printenv NUAGE_RCLONE_CONFIG_PASS"])
        .env("RCLONE_CONFIG", config)
        .env("NUAGE_RCLONE_CONFIG_PASS", password)
        .env_remove("RCLONE_CONFIG_PASS")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| Error::Rclone(format!("cannot run {}: {e}", rclone.display())))
}

fn is_encrypted(config: &Path) -> bool {
    std::fs::read_to_string(config).is_ok_and(|t| t.starts_with(ENCRYPTED_HEADER))
}

fn restrict(config: &Path) -> Result<()> {
    if config.exists() {
        std::fs::set_permissions(config, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Whether to use the keyring (`NUAGE_KEYRING=off` disables it).
pub(crate) fn keyring_enabled() -> bool {
    std::env::var("NUAGE_KEYRING").map_or(true, |v| v != "off")
}

/// Decides how `rclone.conf` is protected and makes it so: encrypts a plain
/// file once a keyring password is available.
///
/// An encrypted file whose password is not found within `timeout` is
/// [`Error::AuthRequired`]: at login, the keyring (or the portal in front
/// of it) may not be ready yet, and the caller tries again.
pub(crate) async fn protect(
    config: &Path,
    rclone: &Path,
    use_keyring: bool,
    timeout: Duration,
) -> Result<Protection> {
    let stores = if use_keyring { Store::all() } else { &[] };
    protect_with(config, rclone, stores, timeout).await
}

async fn protect_with(
    config: &Path,
    rclone: &Path,
    stores: &[Store],
    timeout: Duration,
) -> Result<Protection> {
    if is_encrypted(config) {
        let password =
            match tokio::time::timeout(timeout, matching_password(config, rclone, stores)).await {
                Ok(password) => password?,
                Err(_) => {
                    tracing::warn!("the keyring did not answer in time");
                    None
                }
            };
        let Some(password) = password else {
            return Err(Error::AuthRequired(format!(
                "{} is encrypted, and the keyring did not give the password that opens it. Nuage keeps trying: unlock your keyring (log in to the desktop).",
                config.display()
            )));
        };
        restrict(config)?;
        return Ok(Protection::Encrypted(password));
    }

    let password = tokio::time::timeout(timeout, new_password(config, stores))
        .await
        .unwrap_or_else(|_| {
            tracing::warn!("the keyring did not answer in time");
            None
        });
    let Some(password) = password else {
        restrict(config)?;
        tracing::info!(path = %config.display(), "rclone.conf is not encrypted (no keyring); it is readable by this user only");
        return Ok(Protection::Plain);
    };
    if let Some(dir) = config.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if !config.exists() {
        std::fs::write(config, "")?;
    }
    restrict(config)?;
    let output = encryption(rclone, "set", config, &password).await?;
    if !output.status.success() || !is_encrypted(config) {
        return Err(Error::Rclone(format!(
            "cannot encrypt {}: {}",
            config.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    tracing::info!(path = %config.display(), "rclone.conf is now encrypted");
    restrict(config)?;
    Ok(Protection::Encrypted(password))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn plain_without_keyring() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("rclone.conf");
        std::fs::write(&config, "[a]\ntype = alias\n").unwrap();
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o644)).unwrap();
        let rclone = Path::new("/nonexistent/rclone");
        assert_eq!(
            protect(&config, rclone, false, KEYRING_TIMEOUT)
                .await
                .unwrap(),
            Protection::Plain
        );
        let mode = std::fs::metadata(&config).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        std::fs::write(
            &config,
            format!("{ENCRYPTED_HEADER}\n\nRCLONE_ENCRYPT_V0:\nxx"),
        )
        .unwrap();
        let err = protect(&config, rclone, false, KEYRING_TIMEOUT)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::AuthRequired(_)), "{err:?}");
    }

    /// Stands in for rclone: the "encrypted" file holds its password.
    fn fake_rclone() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-rclone.sh")
    }

    async fn passwords(store: &Store, config: &Path) -> Vec<String> {
        stored_passwords(&store.open().await.unwrap(), config)
            .await
            .unwrap()
    }

    /// At login the portal may be missing for a moment: the other store
    /// must not get a password of its own, nor be believed if it has one.
    #[tokio::test]
    async fn only_the_password_that_opens_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("rclone.conf");
        let rclone = fake_rclone();
        let portal = Store::File(dir.path().join("portal.keyring"));
        let service = Store::File(dir.path().join("service.keyring"));
        // Opening a directory as a keyring file fails: not available.
        let missing = Store::File(dir.path().to_owned());
        let both = [portal.clone(), service.clone()];
        let at_login = [missing, service.clone()];

        let first = protect_with(&config, &rclone, &both, KEYRING_TIMEOUT)
            .await
            .unwrap();
        assert!(matches!(first, Protection::Encrypted(_)));

        // Without the portal: wait, and create nothing.
        let err = protect_with(&config, &rclone, &at_login, KEYRING_TIMEOUT)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::AuthRequired(_)), "{err:?}");
        assert!(passwords(&service, &config).await.is_empty());

        // The wrong password left there by Nuage 0.2.4 is not used.
        create_password(&service.open().await.unwrap(), &config)
            .await
            .unwrap();
        let err = protect_with(&config, &rclone, &at_login, KEYRING_TIMEOUT)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::AuthRequired(_)), "{err:?}");

        // The portal is back, whatever the order.
        for stores in [both, [service, portal]] {
            let again = protect_with(&config, &rclone, &stores, KEYRING_TIMEOUT)
                .await
                .unwrap();
            assert_eq!(again, first);
        }
    }

    /// A desktop without the portal keeps using the Secret Service.
    #[tokio::test]
    async fn the_other_store_when_the_first_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("rclone.conf");
        let stores = [
            Store::File(dir.path().to_owned()),
            Store::File(dir.path().join("service.keyring")),
        ];
        let first = protect_with(&config, &fake_rclone(), &stores, KEYRING_TIMEOUT)
            .await
            .unwrap();
        assert!(matches!(first, Protection::Encrypted(_)));
        let again = protect_with(&config, &fake_rclone(), &stores, KEYRING_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(again, first);
    }
}
