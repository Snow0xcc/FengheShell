//! Session / application configuration.
//!
//! Persists a simple JSON file in the app's data directory. Resolution is
//! **portable-first** (#141): a `config/` folder next to the executable is
//! preferred so the whole app can ride along on a USB stick and never litters
//! the user profile. When the executable lives somewhere read-only (a
//! system-wide install under Program Files / `/usr`), it falls back to the
//! per-user OS config dir (e.g. `%APPDATA%/fengheshell`, `~/.config/fengheshell`),
//! which is also where every pre-0.4.15 version stored its data — so existing
//! installs keep working untouched. See [`data_dir`].
//!
//! ## Password encryption
//!
//! Passwords are **not** stored in plaintext.  On first launch a random
//! 256-bit key is written to `secret.key` in the same config directory
//! (mode `0600` on Unix).  Every non-empty password is then encrypted with
//! **ChaCha20-Poly1305** (a random 96-bit nonce per value) and stored as
//!
//! ```text
//! enc:v1:<base64url(nonce_12_bytes || ciphertext)>
//! ```
//!
//! Legacy plaintext passwords (from older installs) are left untouched in
//! memory and silently re-encrypted the next time the config is saved.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chacha20poly1305::{
    aead::{Aead, AeadCore, KeyInit},
    ChaCha20Poly1305,
};
use directories::ProjectDirs;
use rand::rngs::OsRng;
#[cfg(test)]
use uuid::Uuid;

use super::structs::*;

#[path = "import.rs"]
mod import;

// ── Data directory resolution (portable-first, #141) ──────────────────────────
//
// All user data — sessions.json, secret.key, known_hosts, error.log — lives in
// ONE directory resolved here, and `errlog` / `known_hosts` route through it too.

static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
static PINNED_DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

/// The single directory holding all user data (sessions, encryption key,
/// known_hosts, error.log). Resolved once and cached; any one-time migration
/// from the legacy per-user dir runs exactly once.
///
/// Portable-first: prefers a `config/` folder beside the executable, falling
/// back to the per-user OS config dir when the exe dir is read-only (#141).
pub fn data_dir() -> PathBuf {
    DATA_DIR.get_or_init(resolve_data_dir).clone()
}

/// Directory for diagnostic logs (`error.log`). Kept *separate* from the config
/// dir so logs don't clutter user data: portable-first → a `log/` folder beside
/// the executable (a sibling of `config/`). On Windows, the fallback is
/// `%APPDATA%/fengheshell/fengheshell/log/log`, outside the config directory
/// (#log-dir).
pub fn log_dir() -> PathBuf {
    if let Some(dir) = PINNED_DATA_DIR.get() {
        let log = dir.join("log");
        let _ = fs::create_dir_all(&log);
        return log;
    }
    // Portable: <exe_dir>/log, sibling of the portable config/ folder.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let log = parent.join("log");
            if fs::create_dir_all(&log).is_ok() && dir_is_writable(&log) {
                return log;
            }
        }
    }
    // Resolve independently from portable configuration storage.
    let dir = user_log_dir();
    let _ = fs::create_dir_all(&dir);
    dir
}

fn user_log_dir() -> PathBuf {
    let config = legacy_data_dir().unwrap_or_else(|| std::env::temp_dir().join("fengheshell"));
    user_log_dir_from_config(&config, cfg!(target_os = "windows"))
}

fn user_log_dir_from_config(config: &Path, windows: bool) -> PathBuf {
    if windows {
        if let Some(base) = config.parent() {
            return base.join("log").join("log");
        }
    }
    config.join("log")
}

/// Pre-0.4.15 location: the per-user OS config dir
/// (`%APPDATA%/fengheshell`, `~/.config/fengheshell`, …).
fn legacy_data_dir() -> Option<PathBuf> {
    let dir = ProjectDirs::from("dev", "fengheshell", "fengheshell")
        .map(|d| d.config_dir().to_path_buf());
    if let Some(ref dir) = dir {
        migrate_renamed_app_dir(dir);
    }
    dir
}

/// Rebrand migration: FengheShell used to ship as MeatShell, so an in-place
/// upgrade still has `sessions.json`, `secret.key` and `known_hosts` in the old
/// directory. Copy them over once - the same policy as [`migrate_legacy`]: copy,
/// never move, never overwrite, so the old directory stays a safety net.
fn migrate_renamed_app_dir(new_dir: &Path) {
    let Some(old) =
        ProjectDirs::from("dev", "meatshell", "meatshell").map(|d| d.config_dir().to_path_buf())
    else {
        return;
    };
    if old == new_dir {
        return;
    }
    let mut copied = false;
    for name in ["sessions.json", "secret.key", "known_hosts"] {
        let src = old.join(name);
        let dst = new_dir.join(name);
        if src.is_file() && !dst.exists() {
            if !copied {
                // Create the directory only when there is something to move, so
                // a fresh install never ends up with an empty config dir.
                if fs::create_dir_all(new_dir).is_err() {
                    return;
                }
                copied = true;
            }
            let _ = fs::copy(&src, &dst);
        }
    }
    if copied {
        tracing::info!("migrated MeatShell configuration from {}", old.display());
    }
}

/// Portable location: a `config/` folder beside the executable.
fn portable_data_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join("config"))
}

/// True only if we can actually create and write a file in `dir` — Program Files
/// and other system locations can reject writes even when the dir appears to
/// exist, so a real write probe is the reliable test.
fn dir_is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".write_probe_{}", std::process::id()));
    match fs::write(&probe, b"") {
        Ok(()) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn resolve_data_dir() -> PathBuf {
    if let Some(dir) = PINNED_DATA_DIR.get() {
        return dir.clone();
    }
    let legacy = legacy_data_dir();

    if let Some(portable) = portable_data_dir() {
        // Already a portable install → keep using it (nothing to migrate).
        if portable.exists() && dir_is_writable(&portable) {
            return portable;
        }
        // Otherwise try to claim the portable dir. This succeeds only where the
        // exe directory is writable (i.e. not a Program Files / system install),
        // which is exactly when portable mode makes sense.
        if fs::create_dir_all(&portable).is_ok() && dir_is_writable(&portable) {
            if let Some(ref legacy) = legacy {
                migrate_legacy(legacy, &portable);
            }
            return portable;
        }
    }

    // Fall back to the legacy per-user dir (also the pre-0.4.15 location). Last
    // resort: a temp dir, so the app still launches if neither is available.
    let dir = legacy.unwrap_or_else(|| std::env::temp_dir().join("fengheshell"));
    let _ = fs::create_dir_all(&dir);
    dir
}

/// On the first launch that lands on the portable dir, copy user data over from
/// the legacy per-user dir so upgrading users keep their saved sessions. The
/// originals are left in place (copy, not move) as a safety net, and existing
/// destination files are never overwritten (#141).
fn migrate_legacy(legacy: &Path, portable: &Path) {
    if legacy == portable {
        return;
    }
    for name in ["sessions.json", "secret.key", "known_hosts"] {
        let src = legacy.join(name);
        let dst = portable.join(name);
        if src.exists() && !dst.exists() {
            match fs::copy(&src, &dst) {
                Ok(_) => {
                    // Keep the key owner-only on Unix (copy preserves bytes, not
                    // necessarily the mode).
                    #[cfg(unix)]
                    if name == "secret.key" {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o600));
                    }
                    tracing::info!(
                        "migrated {name} to portable config dir {}",
                        portable.display()
                    );
                }
                Err(e) => tracing::warn!(
                    "data migration: failed to copy {} → {}: {e}",
                    src.display(),
                    dst.display()
                ),
            }
        }
    }
}

fn sessions_file_has_connections(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    serde_json::from_str::<ConfigFile>(&raw)
        .map(|cfg| !cfg.sessions.is_empty())
        .unwrap_or(false)
}

fn restore_user_backup_if_needed(primary_dir: &Path, backup_dir: &Path) {
    if primary_dir == backup_dir {
        return;
    }
    let primary_sessions = primary_dir.join("sessions.json");
    let backup_sessions = backup_dir.join("sessions.json");
    if primary_sessions.exists() || !sessions_file_has_connections(&backup_sessions) {
        return;
    }
    let _ = fs::create_dir_all(primary_dir);
    for name in ["sessions.json", "secret.key", "known_hosts"] {
        let src = backup_dir.join(name);
        let dst = primary_dir.join(name);
        if src.exists() {
            match fs::copy(&src, &dst) {
                Ok(_) => {
                    #[cfg(unix)]
                    if name == "secret.key" {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o600));
                    }
                    tracing::info!(
                        "restored {name} from user config backup {}",
                        backup_dir.display()
                    );
                }
                Err(e) => tracing::warn!(
                    "failed to restore {} from {} to {}: {e}",
                    name,
                    src.display(),
                    dst.display()
                ),
            }
        }
    }
}

fn normalize_hex_color(value: &str) -> Option<String> {
    let digits = value.trim().strip_prefix('#').unwrap_or(value.trim());
    if digits.len() != 6 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!("#{}", digits.to_ascii_uppercase()))
}

/// A brand-new config (no file yet, or the old one was corrupt). Seeds the
/// new-user default layout (#new-user-defaults): ms wallpaper, welcome page as
/// a left sidebar, resource panel docked right, 15% wallpaper transparency, and
/// marks the migration done so it isn't re-applied.
fn fresh_config() -> ConfigFile {
    ConfigFile {
        wallpaper: "builtin:ms".to_string(),
        welcome_as_sidebar: true,
        sidebar_dock: "right".to_string(),
        wallpaper_overlay: DEFAULT_WALLPAPER_OVERLAY,
        defaults_rev: DEFAULTS_REV,
        ..ConfigFile::default()
    }
}

/// One-time push of the new default layout to *existing* users — but only for
/// each item they're still leaving at the old default, so deliberate choices are
/// never clobbered. Runs once (gated by `defaults_rev`); returns whether anything
/// changed so the caller can persist it. (#new-user-defaults)
fn migrate_defaults(cfg: &mut ConfigFile) -> bool {
    if cfg.defaults_rev >= DEFAULTS_REV {
        return false;
    }
    // rev 1: miku / welcome-as-sidebar / right-docked resources / wallpaper overlay.
    if cfg.defaults_rev < 1 {
        // Old default wallpaper → miku. A custom path, "none" (""), or any other
        // built-in means the user chose it, so leave it.
        if cfg.wallpaper == "builtin:tech" {
            cfg.wallpaper = "builtin:miku".to_string();
        }
        // Overlay still unset -> current default.
        if cfg.wallpaper_overlay <= 0.0 {
            cfg.wallpaper_overlay = DEFAULT_WALLPAPER_OVERLAY;
        }
        // Never enabled the welcome sidebar → enable it.
        if !cfg.welcome_as_sidebar {
            cfg.welcome_as_sidebar = true;
        }
        // Never moved the resource panel (empty = the old left default) → right.
        if cfg.sidebar_dock.trim().is_empty() {
            cfg.sidebar_dock = "right".to_string();
        }
    }
    // rev 2: settings show wallpaper transparency, while rev 1 accidentally
    // stored the default as panel alpha 0.38, so it displayed as ~62%.
    if cfg.defaults_rev < 2
        && (cfg.wallpaper_overlay - PREVIOUS_DEFAULT_WALLPAPER_TRANSPARENCY).abs() < 0.005
    {
        cfg.wallpaper_overlay = DEFAULT_WALLPAPER_OVERLAY;
    }
    // rev 3: reduce the default transparency from 38% to 15%. Only advance
    // users still on the previous default; preserve every custom slider value.
    if cfg.defaults_rev < 3
        && (cfg.wallpaper_overlay - PREVIOUS_DEFAULT_WALLPAPER_OVERLAY).abs() < 0.005
    {
        cfg.wallpaper_overlay = DEFAULT_WALLPAPER_OVERLAY;
    }
    cfg.defaults_rev = DEFAULTS_REV;
    true
}

fn normalize_highlight_color(color: &str) -> &'static str {
    match color {
        "yellow" => "yellow",
        "green" => "green",
        "cyan" => "cyan",
        "magenta" => "magenta",
        "gray" => "gray",
        _ => "red",
    }
}

/// Remove duplicate entries in place, keeping the *last* (most recent)
/// occurrence of each and preserving relative order (#113). The list is capped
/// at 200, so the quadratic scan is trivial.
fn dedup_keep_last(items: &mut Vec<String>) {
    let mut i = 0;
    while i < items.len() {
        if items[i + 1..].contains(&items[i]) {
            items.remove(i);
        } else {
            i += 1;
        }
    }
}

/// Display-only session groups that must never be persisted as user folders.
/// `default` maps to an empty group; `system` is owned by built-in local shells.
pub(crate) fn is_reserved_session_group(name: &str) -> bool {
    name.eq_ignore_ascii_case("default") || name.eq_ignore_ascii_case("system")
}

/// Named display groups: explicit folders ∪ the groups sessions are filed
/// under, with reserved names and ungrouped excluded, de-duplicated and
/// sorted case-insensitively. The single source of truth for group display
/// order — shared by the welcome list, drag-reorder target finding and the
/// group dropdown; if these ever drift, drop targets and rendered rows
/// disagree (#41).
pub(crate) fn named_display_groups(explicit: &[String], sessions: &[Session]) -> Vec<String> {
    let mut named: Vec<String> = explicit
        .iter()
        .filter(|group| !is_reserved_session_group(group.trim()))
        .cloned()
        .chain(
            sessions
                .iter()
                .filter(|session| {
                    !session.group.is_empty() && !is_reserved_session_group(session.group.trim())
                })
                .map(|session| session.group.clone()),
        )
        .collect();
    named.sort_by_key(|group| group.to_lowercase());
    named.dedup();
    named
}

/// Repair configurations created before #316/#324, when the Move-to menu exposed
/// the built-in `system` group as a destination for saved server sessions.
fn normalize_reserved_session_groups(cfg: &mut ConfigFile) -> bool {
    let old_group_count = cfg.groups.len();
    cfg.groups
        .retain(|group| !is_reserved_session_group(group.trim()));
    let mut changed = cfg.groups.len() != old_group_count;
    for session in &mut cfg.sessions {
        if is_reserved_session_group(session.group.trim()) {
            session.group.clear();
            changed = true;
        }
    }
    changed
}

#[cfg(any(target_os = "macos", test))]
fn normalize_macos_renderer_mode(mode: &str) -> &'static str {
    match mode {
        "femtovg" => "femtovg",
        "skia" => "skia",
        _ => "software",
    }
}

impl ConfigStore {
    /// The prefix that marks an encrypted password blob in sessions.json.
    const ENC_PREFIX: &'static str = "enc:v1:";

    /// Marks a password encrypted with the **portable export key** (issue #46).
    const EXPORT_PREFIX: &'static str = "enc:exp:v1:";

    /// Fixed 32-byte key for portable exports. Baked into the binary so an
    /// exported file decrypts on any machine. Obfuscation only — see `ExportFile`.
    const EXPORT_KEY: [u8; 32] = *b"fengheshell.export.portable.key1";
    /// The key MeatShell (and FengheShell before the rebrand) exported with.
    /// Kept **only** for decryption, so connection files exported by older
    /// builds still import after the rename.
    const LEGACY_EXPORT_KEY: [u8; 32] = *b"meatshell.export.portable.key.01";

    // ── Encryption helpers ────────────────────────────────────────────────

    /// Encrypt `plaintext` with ChaCha20-Poly1305 and return
    /// `"enc:v1:<base64url(nonce_12_bytes || ciphertext)>"`.
    fn encrypt(key: &[u8; 32], plaintext: &str) -> Result<String> {
        let cipher = ChaCha20Poly1305::new(key.into());
        let nonce = ChaCha20Poly1305::generate_nonce(&mut OsRng); // 12 random bytes
        let ciphertext = cipher
            .encrypt(&nonce, plaintext.as_bytes())
            .map_err(|e| anyhow::anyhow!("password encrypt error: {e}"))?;
        let mut blob = nonce.to_vec();
        blob.extend_from_slice(&ciphertext);
        Ok(format!(
            "{}{}",
            Self::ENC_PREFIX,
            URL_SAFE_NO_PAD.encode(&blob)
        ))
    }

    /// Try to decrypt a value produced by [`Self::encrypt`].
    /// Returns `None` if the string is not an encrypted blob (e.g. a legacy
    /// plaintext value, an empty string, or a tampered/corrupt blob).
    fn try_decrypt(key: &[u8; 32], s: &str) -> Option<String> {
        let b64 = s.strip_prefix(Self::ENC_PREFIX)?;
        let blob = URL_SAFE_NO_PAD.decode(b64).ok()?;
        if blob.len() < 12 {
            return None;
        }
        let (nonce_bytes, ciphertext) = blob.split_at(12);
        let cipher = ChaCha20Poly1305::new(key.into());
        let nonce = chacha20poly1305::Nonce::from_slice(nonce_bytes);
        let plain = cipher.decrypt(nonce, ciphertext).ok()?;
        String::from_utf8(plain).ok()
    }

    /// Decode readable local ciphertext and mark the result as plaintext. Keep
    /// undecodable existing blobs unchanged so an unrelated save cannot destroy
    /// them. Imported blobs are handled more strictly by the import validator.
    fn decrypt_local_secrets(key: &[u8; 32], cfg: &mut ConfigFile) {
        for session in &mut cfg.sessions {
            if let Some(plain) = Self::try_decrypt(key, session.password.as_str()) {
                session.password = Secret::new(plain);
            }
            if let Some(plain) = Self::try_decrypt(key, session.private_key_inline.as_str()) {
                session.private_key_inline = Secret::new(plain);
            }
            for trigger in &mut session.triggers {
                if let Some(plain) = Self::try_decrypt(key, trigger.response.as_str()) {
                    trigger.response = Secret::new(plain);
                }
            }
        }
        if let Some(plain) = Self::try_decrypt(key, cfg.webdav_password.as_str()) {
            cfg.webdav_password = Secret::new(plain);
        }
        if let Some(plain) = Self::try_decrypt(key, cfg.ai_api_key.as_str()) {
            cfg.ai_api_key = Secret::new(plain);
        }
        for profile in &mut cfg.ai_model_profiles {
            if let Some(plain) = Self::try_decrypt(key, profile.api_key.as_str()) {
                profile.api_key = Secret::new(plain);
            }
        }
    }

    // ── Key file management ───────────────────────────────────────────────

    /// Load the 32-byte key from `<config_dir>/secret.key`, or generate and
    /// persist a fresh one.  On Unix the key file is created with mode `0600`
    /// so other local accounts cannot read it.  On Windows files in `%APPDATA%`
    /// are already restricted to the owning user by default ACLs.
    fn load_or_create_key(config_dir: &Path) -> Result<[u8; 32]> {
        use rand::RngCore as _;
        let key_path = config_dir.join("secret.key");

        if key_path.exists() {
            let bytes = fs::read(&key_path)
                .with_context(|| format!("failed to read {}", key_path.display()))?;
            if bytes.len() == 32 {
                let mut key = [0u8; 32];
                key.copy_from_slice(&bytes);
                return Ok(key);
            }
            anyhow::bail!("secret.key has wrong length; refusing to replace the encryption key");
        }

        if fs::read_to_string(config_dir.join("sessions.json"))
            .map(|raw| raw.contains(Self::ENC_PREFIX))
            .unwrap_or(false)
        {
            anyhow::bail!(
                "secret.key is missing for encrypted configuration; restore the matching key"
            );
        }
        let mut key = [0u8; 32];
        OsRng.fill_bytes(&mut key);
        fs::write(&key_path, key)
            .with_context(|| format!("failed to write {}", key_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600))
                .with_context(|| format!("failed to set permissions on {}", key_path.display()))?;
        }
        tracing::info!("generated new encryption key at {}", key_path.display());
        Ok(key)
    }

    // ── Public API ────────────────────────────────────────────────────────

    /// Load (or initialise) the config file. Malformed existing data is never
    /// replaced by an empty profile; report the error and preserve the original.
    pub fn load() -> Result<Self> {
        let path = Self::config_path()?;
        let config_dir = path
            .parent()
            .context("config path has no parent directory")?
            .to_path_buf();

        fs::create_dir_all(&config_dir)
            .with_context(|| format!("failed to create config dir {}", config_dir.display()))?;

        let load_lock = lock_config(&path)?;
        // An explicitly selected profile must not import or overwrite a different
        // portable installation's shared legacy backup (including test profiles).
        let backup_dir = if PINNED_DATA_DIR.get().is_some() {
            None
        } else {
            legacy_data_dir().filter(|dir| dir != &config_dir)
        };
        if let Some(ref backup) = backup_dir {
            restore_user_backup_if_needed(&config_dir, backup);
        }

        let key = Self::load_or_create_key(&config_dir)?;

        let mut migrated = false;
        let cache = if path.exists() {
            let raw = fs::read_to_string(&path)
                .with_context(|| format!("failed to read {}", path.display()))?;
            match serde_json::from_str::<ConfigFile>(&raw) {
                Ok(mut cfg) => {
                    // Give legacy port forwards a stable id so the runtime can
                    // start/stop them individually.
                    for session in &mut cfg.sessions {
                        for forward in &mut session.forwards {
                            if forward.id.is_empty() {
                                forward.id = uuid::Uuid::new_v4().to_string();
                                migrated = true;
                            }
                        }
                    }
                    Self::decrypt_local_secrets(&key, &mut cfg);
                    // Clean up any duplicate history accumulated before #113,
                    // keeping the last (most recent) occurrence of each command.
                    dedup_keep_last(&mut cfg.command_history);
                    // `system` and `default` are display-only group names. Older
                    // builds allowed moving saved servers into `system`, creating
                    // a duplicate empty-menu folder (#316, #324).
                    migrated |= normalize_reserved_session_groups(&mut cfg);
                    // One-time push of the new default layout to existing users
                    // (only for items they never changed). (#new-user-defaults)
                    migrated |= migrate_defaults(&mut cfg);
                    cfg
                }
                Err(err) => {
                    return Err(err)
                        .context("configuration is invalid; original sessions.json preserved");
                }
            }
        } else {
            fresh_config()
        };

        let disk_snapshot = std::cell::RefCell::new(read_config_snapshot(&path)?);
        let store = Self {
            path,
            disk_snapshot,
            backup_dir,
            cache,
            key,
        };
        drop(load_lock);
        // Persist the migration so it runs exactly once (and so a later opt-out —
        // e.g. turning the welcome sidebar back off — isn't reverted next launch).
        if migrated {
            if let Err(e) = store.save() {
                tracing::warn!("failed to persist default-layout migration: {e:#}");
            }
        }
        Ok(store)
    }

    fn config_path() -> Result<PathBuf> {
        Ok(data_dir().join("sessions.json"))
    }

    pub fn sessions(&self) -> &[Session] {
        &self.cache.sessions
    }

    /// Drag-to-reorder a saved session (`dir < 0` = up). The stored Vec order
    /// is the display order within a group (same convention as quick commands).
    /// Same-group hops swap neighbours; when there is no same-group neighbour
    /// the hop crosses the group boundary instead: the session moves into the
    /// nearest visible display group along `dir`, landing at that group's
    /// boundary (first member moving down, last moving up). Returns whether
    /// anything changed.
    pub fn reorder_session(&mut self, id: &str, dir: isize) -> bool {
        // Display group of a session: ungrouped (and reserved names) render
        // under "default"; everything else under its own group. Mirrors
        // build_session_rows in src/app/session_models.rs.
        fn display_group(session: &Session) -> String {
            if session.group.is_empty() || is_reserved_session_group(session.group.trim()) {
                "default".to_string()
            } else {
                session.group.clone()
            }
        }

        let Some(idx) = self.cache.sessions.iter().position(|s| s.id == id) else {
            return false;
        };
        let group = display_group(&self.cache.sessions[idx]);

        // Same-group neighbour in stored (= display) order → plain swap.
        let same_group_target = {
            let sessions = &self.cache.sessions;
            if dir < 0 {
                (0..idx)
                    .rev()
                    .find(|&i| display_group(&sessions[i]) == group)
            } else {
                (idx + 1..sessions.len()).find(|&i| display_group(&sessions[i]) == group)
            }
        };
        if let Some(target) = same_group_target {
            self.cache.sessions.swap(idx, target);
            return true;
        }

        // Cross-group hop. Display order: "default" first (only when ungrouped
        // sessions exist), then named groups — explicit folders ∪ sessions'
        // groups — alphabetically. Collapsed groups are skipped: their rows
        // are hidden, so a card must never land inside one.
        let Some(collapsed_groups) = self.cache.collapsed_session_groups.clone() else {
            // Mirrors build_session_rows: no collapse list = everything
            // collapsed, so no visible target group can exist.
            return false;
        };
        let is_collapsed = |name: &str| collapsed_groups.iter().any(|g| g == name);

        let mut display: Vec<String> = Vec::new();
        if self
            .cache
            .sessions
            .iter()
            .any(|s| display_group(s) == "default")
        {
            display.push("default".to_string());
        }
        display.extend(named_display_groups(
            &self.cache.groups,
            &self.cache.sessions,
        ));

        let Some(pos) = display.iter().position(|g| g == &group) else {
            return false;
        };
        let target_group = if dir < 0 {
            (0..pos).rev().find(|&i| !is_collapsed(&display[i]))
        } else {
            (pos + 1..display.len()).find(|&i| !is_collapsed(&display[i]))
        }
        .map(|i| display[i].clone());
        let Some(target_group) = target_group else {
            return false;
        };

        let source_group = self.cache.sessions[idx].group.clone();
        let mut moved = self.cache.sessions.remove(idx);
        moved.group = if target_group == "default" {
            String::new()
        } else {
            target_group.clone()
        };
        let insert_at = {
            let members: Vec<usize> = self
                .cache
                .sessions
                .iter()
                .enumerate()
                .filter(|(_, s)| display_group(s) == target_group)
                .map(|(i, _)| i)
                .collect();
            if members.is_empty() {
                idx.min(self.cache.sessions.len())
            } else if dir < 0 {
                members[members.len() - 1] + 1
            } else {
                members[0]
            }
        };
        self.cache.sessions.insert(insert_at, moved);

        // A named source group that just lost its last member would vanish
        // from the list (changing the row count mid-drag, which drops the
        // dragging row's pointer grab); keep it as an empty folder. Register
        // it in `groups` directly rather than via add_group: the folder was
        // visibly expanded during the drag, and add_group would collapse it.
        if group != "default"
            && !self.cache.sessions.iter().any(|s| s.group == source_group)
            && !self.cache.groups.iter().any(|g| g == &source_group)
        {
            self.cache.groups.push(source_group);
        }
        true
    }

    pub fn upsert(&mut self, mut session: Session) {
        for forward in &mut session.forwards {
            if forward.id.is_empty() {
                forward.id = uuid::Uuid::new_v4().to_string();
            }
        }
        if is_reserved_session_group(session.group.trim()) {
            session.group.clear();
        }
        if let Some(existing) = self.cache.sessions.iter_mut().find(|s| s.id == session.id) {
            *existing = session;
        } else {
            self.cache.sessions.push(session);
        }
    }

    pub fn remove(&mut self, id: &str) {
        self.cache.sessions.retain(|s| s.id != id);
    }

    pub fn get(&self, id: &str) -> Option<&Session> {
        self.cache.sessions.iter().find(|s| s.id == id)
    }

    pub fn download_dir(&self) -> &str {
        &self.cache.download_dir
    }

    pub fn set_download_dir(&mut self, dir: String) {
        self.cache.download_dir = dir;
    }

    /// UI language code ("zh" default / "en").
    pub fn language(&self) -> &str {
        if self.cache.language.is_empty() {
            "zh"
        } else {
            &self.cache.language
        }
    }

    pub fn set_language(&mut self, lang: String) {
        self.cache.language = lang;
    }

    /// Theme preference: "system" (default) | "dark" | "light".
    pub fn theme_pref(&self) -> &str {
        if self.cache.theme_pref.is_empty() {
            "system"
        } else {
            &self.cache.theme_pref
        }
    }

    pub fn set_theme_pref(&mut self, pref: String) {
        self.cache.theme_pref = pref;
    }

    /// Renderer preference for the current platform.
    #[cfg(target_os = "macos")]
    pub fn renderer_mode(&self) -> &str {
        normalize_macos_renderer_mode(&self.cache.renderer_mode)
    }

    /// Missing and invalid Windows values deliberately use software so upgrades
    /// preserve the high-DPI/VM compatibility from #224.
    #[cfg(target_os = "windows")]
    pub fn renderer_mode(&self) -> &str {
        match self.cache.renderer_mode.as_str() {
            "auto" => "auto",
            "gpu" => "gpu",
            _ => "software",
        }
    }

    #[cfg(target_os = "macos")]
    pub fn set_renderer_mode(&mut self, mode: String) {
        self.cache.renderer_mode = normalize_macos_renderer_mode(&mode).into();
    }

    /// Linux previously used Slint's automatic renderer selection and had no
    /// settings entry. Keep that behaviour for existing configurations.
    #[cfg(target_os = "linux")]
    pub fn renderer_mode(&self) -> &str {
        match self.cache.renderer_mode.as_str() {
            "gpu" => "gpu",
            "software" => "software",
            _ => "auto",
        }
    }

    #[cfg(target_os = "windows")]
    pub fn set_renderer_mode(&mut self, mode: String) {
        self.cache.renderer_mode = match mode.as_str() {
            "auto" => "auto".into(),
            "gpu" => "gpu".into(),
            _ => "software".into(),
        };
    }

    #[cfg(target_os = "linux")]
    pub fn set_renderer_mode(&mut self, mode: String) {
        self.cache.renderer_mode = match mode.as_str() {
            "gpu" => "gpu".into(),
            "software" => "software".into(),
            _ => "auto".into(),
        };
    }

    /// Terminal font family ("" = built-in default).
    pub fn font_family(&self) -> &str {
        &self.cache.font_family
    }

    pub fn set_font_family(&mut self, family: String) {
        self.cache.font_family = family;
    }

    /// Terminal font size in px (falls back to 13 when unset).
    pub fn font_size(&self) -> u32 {
        if self.cache.font_size == 0 {
            13
        } else {
            self.cache.font_size
        }
    }

    pub fn set_font_size(&mut self, size: u32) {
        self.cache.font_size = size.clamp(8, 32);
    }

    pub fn terminal_line_spacing(&self) -> f32 {
        let value = self.cache.terminal_line_spacing;
        if value <= 0.0 {
            1.0
        } else {
            value.clamp(0.8, 1.5)
        }
    }

    pub fn set_terminal_line_spacing(&mut self, value: f32) {
        self.cache.terminal_line_spacing = value.clamp(0.8, 1.5);
    }

    pub fn paste_confirm_enabled(&self) -> bool {
        !self.cache.paste_confirm_disabled
    }

    pub fn set_paste_confirm_enabled(&mut self, enabled: bool) {
        self.cache.paste_confirm_disabled = !enabled;
    }

    pub fn extra_paste_shortcuts_enabled(&self) -> bool {
        !self.cache.extra_paste_shortcuts_disabled
    }

    pub fn set_extra_paste_shortcuts_enabled(&mut self, enabled: bool) {
        self.cache.extra_paste_shortcuts_disabled = !enabled;
    }

    pub fn editor_embedded(&self) -> bool {
        self.cache.editor_embedded
    }

    pub fn set_editor_embedded(&mut self, embedded: bool) {
        self.cache.editor_embedded = embedded;
    }

    pub fn zen_mode(&self) -> bool {
        self.cache.zen_mode
    }

    pub fn set_zen_mode(&mut self, enabled: bool) {
        self.cache.zen_mode = enabled;
    }

    /// Force regular terminal text to render with a bold face (#262).
    pub fn terminal_bold(&self) -> bool {
        self.cache.terminal_bold
    }

    pub fn set_terminal_bold(&mut self, bold: bool) {
        self.cache.terminal_bold = bold;
    }

    /// Selected terminal insertion cursor shape. Legacy and invalid values use
    /// the existing block cursor so upgrades preserve the current appearance.
    pub fn terminal_cursor_style(&self) -> &str {
        match self.cache.terminal_cursor_style.as_str() {
            "bar" => "bar",
            "underline" => "underline",
            _ => "block",
        }
    }

    pub fn set_terminal_cursor_style(&mut self, style: String) {
        self.cache.terminal_cursor_style = match style.as_str() {
            "bar" => "bar".into(),
            "underline" => "underline".into(),
            _ => "block".into(),
        };
    }

    pub fn terminal_cursor_color(&self) -> &str {
        if normalize_hex_color(&self.cache.terminal_cursor_color).is_some() {
            &self.cache.terminal_cursor_color
        } else {
            ""
        }
    }

    pub fn set_terminal_cursor_color(&mut self, color: &str) -> bool {
        let Some(normalized) = normalize_hex_color(color) else {
            return false;
        };
        self.cache.terminal_cursor_color = normalized;
        true
    }

    /// Whether client-side highlighting of otherwise unstyled output is active.
    pub fn output_highlight_enabled(&self) -> bool {
        !self.cache.output_highlight_disabled
    }

    pub fn set_output_highlight_enabled(&mut self, enabled: bool) {
        self.cache.output_highlight_disabled = !enabled;
    }

    pub fn json_format_output(&self) -> bool {
        !self.cache.json_format_disabled
    }

    pub fn set_json_format_output(&mut self, enabled: bool) {
        self.cache.json_format_disabled = !enabled;
    }

    /// Global default for session logging (#265).
    pub fn session_log_enabled(&self) -> bool {
        self.cache.session_log_enabled
    }

    pub fn set_session_log_enabled(&mut self, enabled: bool) {
        self.cache.session_log_enabled = enabled;
    }

    /// Custom session-log folder as configured ("" = default location).
    pub fn session_log_dir_setting(&self) -> &str {
        &self.cache.session_log_dir
    }

    pub fn set_session_log_dir(&mut self, dir: String) {
        self.cache.session_log_dir = dir.trim().to_string();
    }

    /// Folder session logs are written to: the custom folder, or
    /// `<log dir>/sessions` beside `error.log`.
    pub fn session_log_dir(&self) -> PathBuf {
        let custom = self.cache.session_log_dir.trim();
        if custom.is_empty() {
            log_dir().join("sessions")
        } else {
            PathBuf::from(custom)
        }
    }

    /// Selected built-in rule set. Unknown values safely fall back to the
    /// conservative log-level preset for forward/backward compatibility.
    pub fn output_highlight_preset(&self) -> &str {
        match self.cache.output_highlight_preset.as_str() {
            "devops" => "devops",
            _ => "log",
        }
    }

    pub fn set_output_highlight_preset(&mut self, preset: String) {
        self.cache.output_highlight_preset = match preset.as_str() {
            "devops" => "devops".to_string(),
            _ => "log".to_string(),
        };
    }

    pub fn output_highlight_rules(&self) -> &[OutputHighlightRule] {
        &self.cache.output_highlight_rules
    }

    pub fn add_output_highlight_rule(&mut self, mut rule: OutputHighlightRule) {
        rule.pattern = rule.pattern.trim().to_string();
        rule.color = normalize_highlight_color(&rule.color).to_string();
        self.cache.output_highlight_rules.push(rule);
    }

    pub fn remove_output_highlight_rule(&mut self, index: usize) {
        if index < self.cache.output_highlight_rules.len() {
            self.cache.output_highlight_rules.remove(index);
        }
    }

    pub fn set_output_highlight_rule_enabled(&mut self, index: usize, enabled: bool) {
        if let Some(rule) = self.cache.output_highlight_rules.get_mut(index) {
            rule.enabled = enabled;
        }
    }

    /// Global UI scale in percent (#100). Defaults to 100.
    pub fn ui_scale(&self) -> u32 {
        if self.cache.ui_scale == 0 {
            100
        } else {
            self.cache.ui_scale
        }
    }

    pub fn set_ui_scale(&mut self, percent: u32) {
        self.cache.ui_scale = percent.clamp(80, 200);
    }

    /// Immersive wallpaper id ("" = none).
    pub fn wallpaper(&self) -> &str {
        &self.cache.wallpaper
    }

    pub fn set_wallpaper(&mut self, id: impl Into<String>) {
        self.cache.wallpaper = id.into();
    }

    /// Whether the SFTP panel follows the terminal's cd (default true).
    pub fn sftp_follow_cd(&self) -> bool {
        !self.cache.sftp_no_follow_cd
    }

    pub fn set_sftp_follow_cd(&mut self, follow: bool) {
        self.cache.sftp_no_follow_cd = !follow;
    }

    /// Whether the quick-command bar under the terminal is hidden.
    pub fn cmd_bar_hidden(&self) -> bool {
        self.cache.hide_cmd_bar
    }

    pub fn set_cmd_bar_hidden(&mut self, hidden: bool) {
        self.cache.hide_cmd_bar = hidden;
    }

    /// Saved quick commands (#55).
    pub fn quick_commands(&self) -> &[QuickCommand] {
        &self.cache.quick_commands
    }

    pub fn set_quick_commands(&mut self, cmds: Vec<QuickCommand>) {
        self.cache.quick_commands = cmds;
    }

    pub fn wsl_profiles(&self) -> &[WslProfile] {
        &self.cache.wsl_profiles
    }

    pub fn add_wsl_profile(&mut self, name: String, distribution: String, directory: String) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        self.cache.wsl_profiles.push(WslProfile {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.to_string(),
            distribution: distribution.trim().to_string(),
            directory: match directory.trim() {
                "" => "~".to_string(),
                value => value.to_string(),
            },
        });
    }

    pub fn remove_wsl_profile(&mut self, id: &str) {
        self.cache.wsl_profiles.retain(|profile| profile.id != id);
    }

    pub fn custom_agents(&self) -> &[CustomAgent] {
        &self.cache.custom_agents
    }

    /// Add a user-defined agent launcher (#427). Returns false (and adds
    /// nothing) when the name or command is blank.
    pub fn add_custom_agent(&mut self, name: &str, command: &str, directory: &str) -> bool {
        let (name, command) = (name.trim(), command.trim());
        if name.is_empty() || command.is_empty() {
            return false;
        }
        self.cache.custom_agents.push(CustomAgent {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.to_string(),
            command: command.to_string(),
            directory: directory.trim().to_string(),
        });
        true
    }

    pub fn remove_custom_agent(&mut self, id: &str) {
        self.cache.custom_agents.retain(|agent| agent.id != id);
    }

    pub fn quick_panel_open(&self) -> bool {
        self.cache.quick_panel_open
    }

    pub fn quick_commands_as_sidebar(&self) -> bool {
        self.cache.quick_commands_as_sidebar
    }

    pub fn set_quick_commands_as_sidebar(&mut self, enabled: bool) {
        self.cache.quick_commands_as_sidebar = enabled;
        if !enabled {
            self.cache.quick_panel_open = false;
        }
    }

    pub fn set_quick_panel_open(&mut self, open: bool) {
        self.cache.quick_panel_open = open;
    }

    pub fn quick_panel_collapsed(&self) -> bool {
        self.cache.quick_panel_collapsed
    }

    pub fn set_quick_panel_collapsed(&mut self, collapsed: bool) {
        self.cache.quick_panel_collapsed = collapsed;
    }

    pub fn quick_panel_width(&self) -> f32 {
        let width = self.cache.quick_panel_width;
        if width <= 0.0 {
            default_quick_panel_width()
        } else {
            width
        }
    }

    pub fn set_quick_panel_width(&mut self, width: f32) {
        self.cache.quick_panel_width = width;
    }

    pub fn quick_panel_height(&self) -> f32 {
        let height = self.cache.quick_panel_height;
        if height <= 0.0 {
            default_quick_panel_height()
        } else {
            height
        }
    }

    pub fn set_quick_panel_height(&mut self, height: f32) {
        self.cache.quick_panel_height = height;
    }

    pub fn quick_panel_dock(&self) -> String {
        match self.cache.quick_panel_dock.trim() {
            "left" | "right" | "top" | "bottom" => self.cache.quick_panel_dock.clone(),
            _ => "right".into(),
        }
    }

    pub fn set_quick_panel_dock(&mut self, dock: String) {
        self.cache.quick_panel_dock = dock;
    }

    /// Explicit quick-command groups (#55) — parallels [`groups`](Self::groups).
    pub fn quick_groups(&self) -> &[String] {
        &self.cache.quick_groups
    }

    /// Create an empty quick-command group. Ignores blank, "default", duplicates.
    pub fn add_quick_group(&mut self, name: String) {
        let n = name.trim().to_string();
        if n.is_empty() || n.eq_ignore_ascii_case("default") {
            return;
        }
        if !self.cache.quick_groups.iter().any(|g| g == &n) {
            self.cache.quick_groups.push(n);
        }
    }

    /// Delete a quick-command group; any command still in it falls back to
    /// ungrouped (the UI only offers delete on empty groups, but clear defensively).
    pub fn remove_quick_group(&mut self, name: &str) {
        self.cache.quick_groups.retain(|g| g != name);
        for c in &mut self.cache.quick_commands {
            if c.group == name {
                c.group.clear();
            }
        }
    }

    /// Rename a quick-command group, moving its commands along. No-op for
    /// blank / "default".
    pub fn rename_quick_group(&mut self, old: &str, new: String) {
        let n = new.trim().to_string();
        if n.is_empty() || n.eq_ignore_ascii_case("default") || n == old {
            return;
        }
        for g in &mut self.cache.quick_groups {
            if g == old {
                *g = n.clone();
            }
        }
        for c in &mut self.cache.quick_commands {
            if c.group == old {
                c.group = n.clone();
            }
        }
        self.cache.quick_groups.sort();
        self.cache.quick_groups.dedup();
    }

    /// Update one quick command in place by index (#55).
    pub fn update_quick_command(&mut self, index: usize, cmd: QuickCommand) {
        if let Some(slot) = self.cache.quick_commands.get_mut(index) {
            *slot = cmd;
        }
    }

    /// Recent command-box history, oldest first (#55).
    pub fn command_history(&self) -> &[String] {
        &self.cache.command_history
    }

    /// Append a command to the history: skips blanks, de-duplicates globally so
    /// each command appears once, and re-appends at the end so the most-recently
    /// used command is always last. Capped so it can't grow without bound (#113).
    pub fn push_command_history(&mut self, cmd: String) {
        if cmd.trim().is_empty() {
            return;
        }
        // Drop any earlier occurrence, then push → no duplicates and "last used"
        // moves to the end (bash `HISTCONTROL=erasedups` semantics).
        self.cache.command_history.retain(|c| c != &cmd);
        const CAP: usize = 200;
        self.cache.command_history.push(cmd);
        let len = self.cache.command_history.len();
        if len > CAP {
            self.cache.command_history.drain(0..len - CAP);
        }
    }

    /// Remove a single command-history entry by storage index (#96).
    pub fn remove_command_history(&mut self, index: usize) {
        if index < self.cache.command_history.len() {
            self.cache.command_history.remove(index);
        }
    }

    /// Collapse the resource sidebar on startup (default false) (#78).
    pub fn collapse_sidebar_default(&self) -> bool {
        self.cache.collapse_sidebar_default
    }

    pub fn set_collapse_sidebar_default(&mut self, v: bool) {
        self.cache.collapse_sidebar_default = v;
    }

    /// Persisted sidebar width in logical px. Falls back to the default when the
    /// stored value is unset/zero (e.g. a config created via `Default`).
    pub fn sidebar_width(&self) -> f32 {
        let w = self.cache.sidebar_width;
        if w <= 0.0 {
            default_sidebar_width()
        } else {
            w
        }
    }

    pub fn set_sidebar_width(&mut self, v: f32) {
        self.cache.sidebar_width = v;
    }

    /// Resource / SFTP panel docking geometry, persisted across restarts (#dock).
    /// Sizes fall back to their defaults when unset/zero; docks fall back to a
    /// sensible edge when the stored string is empty.
    pub fn sidebar_height(&self) -> f32 {
        let h = self.cache.sidebar_height;
        if h <= 0.0 {
            default_sidebar_height()
        } else {
            h
        }
    }
    pub fn set_sidebar_height(&mut self, v: f32) {
        self.cache.sidebar_height = v;
    }
    pub fn sidebar_dock(&self) -> String {
        let d = self.cache.sidebar_dock.trim();
        if d.is_empty() {
            "left".into()
        } else {
            d.to_string()
        }
    }
    pub fn set_sidebar_dock(&mut self, v: String) {
        self.cache.sidebar_dock = v;
    }
    pub fn sidebar_collapsed(&self) -> Option<bool> {
        self.cache.sidebar_collapsed
    }
    pub fn set_sidebar_collapsed(&mut self, v: bool) {
        self.cache.sidebar_collapsed = Some(v);
    }
    pub fn welcome_as_sidebar(&self) -> bool {
        self.cache.welcome_as_sidebar
    }
    pub fn set_welcome_as_sidebar(&mut self, v: bool) {
        self.cache.welcome_as_sidebar = v;
    }
    pub fn welcome_sidebar_width(&self) -> f32 {
        let w = self.cache.welcome_sidebar_width;
        if w <= 0.0 {
            240.0
        } else {
            w
        }
    }
    pub fn set_welcome_sidebar_width(&mut self, v: f32) {
        self.cache.welcome_sidebar_width = v;
    }
    pub fn welcome_sidebar_dock(&self) -> String {
        let d = self.cache.welcome_sidebar_dock.trim();
        if d.is_empty() {
            "left".into()
        } else {
            d.to_string()
        }
    }
    pub fn set_welcome_sidebar_dock(&mut self, v: String) {
        self.cache.welcome_sidebar_dock = v;
    }
    pub fn welcome_collapsed(&self) -> Option<bool> {
        self.cache.welcome_collapsed
    }
    pub fn set_welcome_collapsed(&mut self, v: bool) {
        self.cache.welcome_collapsed = Some(v);
    }
    /// Whether the startup new-version check is enabled (#184).
    pub fn update_check_enabled(&self) -> bool {
        !self.cache.update_check_disabled
    }
    pub fn set_update_check_enabled(&mut self, enabled: bool) {
        self.cache.update_check_disabled = !enabled;
    }
    pub fn mcp_enabled(&self) -> bool {
        self.cache.mcp_enabled
    }
    pub fn set_mcp_enabled(&mut self, enabled: bool) {
        self.cache.mcp_enabled = enabled;
    }
    pub fn mcp_use_saved_credentials(&self) -> bool {
        self.cache.mcp_use_saved_credentials
    }
    pub fn set_mcp_use_saved_credentials(&mut self, enabled: bool) {
        self.cache.mcp_use_saved_credentials = enabled;
    }
    pub fn mcp_allow_commands(&self) -> bool {
        self.cache.mcp_allow_commands
    }
    pub fn set_mcp_allow_commands(&mut self, enabled: bool) {
        self.cache.mcp_allow_commands = enabled;
    }
    pub fn mcp_allow_file_transfers(&self) -> bool {
        self.cache.mcp_allow_file_transfers
    }
    pub fn set_mcp_allow_file_transfers(&mut self, enabled: bool) {
        self.cache.mcp_allow_file_transfers = enabled;
    }
    pub fn wallpaper_overlay(&self) -> f32 {
        let a = self.cache.wallpaper_overlay;
        // Floor lowered 0.40 -> 0.30 so more see-through panels are reachable.
        if a <= 0.0 {
            DEFAULT_WALLPAPER_OVERLAY
        } else {
            a.clamp(0.30, 1.0)
        }
    }
    pub fn set_wallpaper_overlay(&mut self, v: f32) {
        self.cache.wallpaper_overlay = v.clamp(0.30, 1.0);
    }
    pub fn panel_font(&self) -> u32 {
        if self.cache.panel_font == 0 {
            100
        } else {
            self.cache.panel_font
        }
    }
    pub fn set_panel_font(&mut self, percent: u32) {
        self.cache.panel_font = percent.clamp(80, 160);
    }
    pub fn sftp_panel_width(&self) -> f32 {
        let w = self.cache.sftp_panel_width;
        if w <= 0.0 {
            default_sftp_width()
        } else {
            w
        }
    }
    pub fn set_sftp_panel_width(&mut self, v: f32) {
        self.cache.sftp_panel_width = v;
    }
    pub fn sftp_panel_height(&self) -> f32 {
        let h = self.cache.sftp_panel_height;
        if h <= 0.0 {
            default_sftp_height()
        } else {
            h
        }
    }
    pub fn set_sftp_panel_height(&mut self, v: f32) {
        self.cache.sftp_panel_height = v;
    }
    pub fn sftp_tree_width(&self) -> f32 {
        let width = self.cache.sftp_tree_width;
        if width <= 0.0 {
            default_sftp_tree_width()
        } else {
            width.clamp(120.0, 420.0)
        }
    }
    pub fn set_sftp_tree_width(&mut self, width: f32) {
        self.cache.sftp_tree_width = width.clamp(120.0, 420.0);
    }
    pub fn sftp_visible_columns(&self) -> Vec<String> {
        const COLUMNS: &[&str] = &[
            "name",
            "type",
            "size",
            "modified",
            "permissions",
            "owner",
            "group",
        ];
        if self.cache.sftp_visible_columns.is_empty() {
            return COLUMNS.iter().map(|column| (*column).to_string()).collect();
        }
        let mut columns: Vec<String> = self
            .cache
            .sftp_visible_columns
            .iter()
            .filter(|column| COLUMNS.contains(&column.as_str()))
            .cloned()
            .collect();
        if !columns.iter().any(|column| column == "name") {
            columns.insert(0, "name".to_string());
        }
        columns
    }
    pub fn set_sftp_visible_columns(&mut self, columns: Vec<String>) {
        let allowed = [
            "name",
            "type",
            "size",
            "modified",
            "permissions",
            "owner",
            "group",
        ];
        let mut normalized: Vec<String> = columns
            .into_iter()
            .filter(|column| allowed.contains(&column.as_str()))
            .collect();
        normalized.dedup();
        if !normalized.iter().any(|column| column == "name") {
            normalized.insert(0, "name".to_string());
        }
        self.cache.sftp_visible_columns = normalized;
    }
    pub fn sftp_dock(&self) -> String {
        let d = self.cache.sftp_dock.trim();
        if d.is_empty() {
            "bottom".into()
        } else {
            d.to_string()
        }
    }
    pub fn set_sftp_dock(&mut self, v: String) {
        self.cache.sftp_dock = v;
    }
    /// Last window size in logical px; `(0,0)` means unset (use the default).
    pub fn window_size(&self) -> (f32, f32) {
        (self.cache.window_width, self.cache.window_height)
    }
    pub fn set_window_size(&mut self, w: f32, h: f32) {
        self.cache.window_width = w;
        self.cache.window_height = h;
    }

    /// Collapse the SFTP panel on startup (default false) (#78).
    pub fn collapse_sftp_default(&self) -> bool {
        self.cache.collapse_sftp_default
    }

    pub fn set_collapse_sftp_default(&mut self, v: bool) {
        self.cache.collapse_sftp_default = v;
    }

    /// Mirror SFTP uploads to other sessions while session-sync is on (default
    /// false). Only has effect when the session-sync toggle is on.
    pub fn sync_upload(&self) -> bool {
        self.cache.sync_upload
    }

    pub fn set_sync_upload(&mut self, v: bool) {
        self.cache.sync_upload = v;
    }

    pub fn webdav_enabled(&self) -> bool {
        self.cache.webdav_enabled
    }

    pub fn webdav_url(&self) -> &str {
        &self.cache.webdav_url
    }

    pub fn webdav_username(&self) -> &str {
        &self.cache.webdav_username
    }

    pub fn webdav_password(&self) -> &str {
        self.cache.webdav_password.as_str()
    }

    pub fn webdav_remote_path(&self) -> &str {
        if self.cache.webdav_remote_path.trim().is_empty() {
            "fengheshell-connections.json"
        } else {
            &self.cache.webdav_remote_path
        }
    }

    pub fn webdav_accept_invalid_certs(&self) -> bool {
        self.cache.webdav_accept_invalid_certs
    }

    // --- AI Copilot drawer settings (FengheShell x rssh) ---

    /// 缺省 OpenAI 兼容协议：LLM 交互客户端按此字符串选择 transport。
    pub fn ai_protocol(&self) -> &str {
        if self.cache.ai_protocol.trim().is_empty() {
            "openai-completions"
        } else {
            self.cache.ai_protocol.trim()
        }
    }

    pub fn ai_endpoint(&self) -> &str {
        &self.cache.ai_endpoint
    }

    pub fn ai_model(&self) -> &str {
        &self.cache.ai_model
    }

    /// LLM API Key；配置加载时已由 decrypt_local_secrets 还原为明文。
    pub fn ai_api_key(&self) -> &str {
        self.cache.ai_api_key.as_str()
    }

    pub fn ai_redaction_enabled(&self) -> bool {
        !self.cache.ai_no_redaction
    }

    pub fn ai_auto_run_readonly(&self) -> bool {
        self.cache.ai_auto_run_readonly
    }

    /// Agent 模式自动执行：Agent 下只读/有副作用命令免确认，破坏性仍需审批。
    pub fn ai_agent_auto_run(&self) -> bool {
        self.cache.ai_agent_auto_run
    }

    pub fn set_ai_agent_auto_run(&mut self, enabled: bool) {
        self.cache.ai_agent_auto_run = enabled;
    }

    /// YOLO 模式（完全信任）：脱敏关闭 + 所有命令免审批直接执行。
    pub fn ai_yolo_mode(&self) -> bool {
        self.cache.ai_yolo_mode
    }

    pub fn set_ai_yolo_mode(&mut self, enabled: bool) {
        self.cache.ai_yolo_mode = enabled;
    }

    /// AI 工作方式（Ask / Agent）。未知值一律按更保守的 Ask 处理。
    pub fn ai_mode(&self) -> ai_copilot::triage::CopilotMode {
        ai_copilot::triage::CopilotMode::parse(&self.cache.ai_mode)
    }

    pub fn set_ai_mode(&mut self, mode: ai_copilot::triage::CopilotMode) {
        self.cache.ai_mode = mode.as_str().to_string();
    }

    /// 补全层（命令栏幽灵文本）是否启用。
    pub fn ai_completion_enabled(&self) -> bool {
        !self.cache.ai_no_completion
    }

    pub fn set_ai_completion_enabled(&mut self, enabled: bool) {
        self.cache.ai_no_completion = !enabled;
    }

    /// 用户自定义 Skill（`load_skill` 工具用；内置 `general` 不在这里 —— 它
    /// 已经在 system prompt 里展开）。空 id / 空内容 / 占用内置 id 的条目直接
    /// 丢掉：坏的 skill 条目不该让整个目录消失。
    pub fn ai_skills(&self) -> Vec<ai_copilot::skills::SkillRecord> {
        self.cache
            .ai_skills
            .iter()
            .filter(|s| {
                !s.id.trim().is_empty()
                    && !s.content.trim().is_empty()
                    && s.id.trim() != ai_copilot::skills::GENERAL_ID
            })
            .map(|s| ai_copilot::skills::SkillRecord {
                id: s.id.trim().to_string(),
                name: if s.name.trim().is_empty() {
                    s.id.trim().to_string()
                } else {
                    s.name.trim().to_string()
                },
                description: s.description.trim().to_string(),
                content: s.content.clone(),
                builtin: false,
            })
            .collect()
    }

    // --- 模型配置（F2）---------------------------------------------------

    /// 全部模型配置。空表表示「还没建过多配置」，此时调用方应回落到单份
    /// `ai_protocol / ai_endpoint / ai_model / ai_api_key`。
    pub fn ai_model_profiles(&self) -> Vec<AiModelProfileSpec> {
        self.cache.ai_model_profiles.clone()
    }

    /// 默认模型配置：显式标了 `default` 的第一份；没有标记就取第一份；
    /// 一份都没有时回落到单份设置（名字固定为 `DEFAULT_PROFILE_NAME`）。
    pub fn ai_default_profile(&self) -> AiModelProfileSpec {
        let profiles = &self.cache.ai_model_profiles;
        if let Some(p) = profiles.iter().find(|p| p.default) {
            return p.clone();
        }
        if let Some(p) = profiles.first() {
            return p.clone();
        }
        AiModelProfileSpec {
            name: DEFAULT_PROFILE_NAME.to_string(),
            protocol: self.ai_protocol().to_string(),
            endpoint: self.ai_endpoint().to_string(),
            model: self.ai_model().to_string(),
            api_key: self.cache.ai_api_key.clone(),
            default: true,
        }
    }

    /// 按名字取一份模型配置（会话按创建时的 `model_ref` 解析）。
    /// 找不到就回落到默认 —— 配置被删了不该让会话彻底没法提问，
    /// 但调用方可以先用 [`Self::ai_model_profile`] 判断是否回落。
    pub fn ai_profile_by_name(&self, name: &str) -> Option<AiModelProfileSpec> {
        self.cache
            .ai_model_profiles
            .iter()
            .find(|p| p.name == name)
            .cloned()
    }

    /// 新增或替换一份模型配置（按 `name` 去重；`default` 唯一）。
    /// 名字为空直接拒；`api_key` 为空串表示沿用旧密钥。
    pub fn upsert_ai_model_profile(&mut self, mut spec: AiModelProfileSpec) -> Result<()> {
        spec.name = spec.name.trim().to_string();
        if spec.name.is_empty() {
            anyhow::bail!("model profile name must not be empty");
        }
        spec.protocol = if spec.protocol.trim().is_empty() {
            "openai-completions".to_string()
        } else {
            spec.protocol.trim().to_string()
        };
        spec.endpoint = spec.endpoint.trim().to_string();
        spec.model = spec.model.trim().to_string();
        let keep_key = spec.api_key.is_empty();
        match self
            .cache
            .ai_model_profiles
            .iter_mut()
            .find(|p| p.name == spec.name)
        {
            Some(existing) => {
                if keep_key {
                    spec.api_key = existing.api_key.clone();
                }
                *existing = spec.clone();
            }
            None => self.cache.ai_model_profiles.push(spec.clone()),
        }
        if spec.default {
            for p in self.cache.ai_model_profiles.iter_mut() {
                if p.name != spec.name {
                    p.default = false;
                }
            }
        }
        // 至少留一份默认：用户把唯一的默认取消勾选时，第一份顶上。
        if !self.cache.ai_model_profiles.iter().any(|p| p.default) {
            if let Some(first) = self.cache.ai_model_profiles.first_mut() {
                first.default = true;
            }
        }
        Ok(())
    }

    /// 删除一份模型配置。默认项被删后由第一份接任默认。
    pub fn remove_ai_model_profile(&mut self, name: &str) -> bool {
        let before = self.cache.ai_model_profiles.len();
        self.cache.ai_model_profiles.retain(|p| p.name != name);
        if self.cache.ai_model_profiles.len() == before {
            return false;
        }
        if !self.cache.ai_model_profiles.iter().any(|p| p.default) {
            if let Some(first) = self.cache.ai_model_profiles.first_mut() {
                first.default = true;
            }
        }
        true
    }

    // --- 记忆（F7）---------------------------------------------------------

    /// 全部记忆（含停用的）。内容不做任何过滤 —— UI 要能把坏的展示出来。
    pub fn ai_memory(&self) -> Vec<ai_copilot::memory::MemoryRecord> {
        self.cache
            .ai_memory
            .iter()
            .filter(|m| !m.content.trim().is_empty())
            .map(|m| ai_copilot::memory::MemoryRecord {
                id: m.id.clone(),
                content: m.content.clone(),
                source: ai_copilot::memory::MemorySource::parse(&m.source),
                enabled: m.enabled,
                created_at: m.created_at.clone(),
            })
            .collect()
    }

    /// 只有开着的那部分，按注入顺序返回（宿主直接塞进 `CopilotConfig`）。
    pub fn ai_active_memory(&self) -> Vec<ai_copilot::memory::MemoryRecord> {
        self.ai_memory().into_iter().filter(|m| m.enabled).collect()
    }

    /// 新增或更新一条记忆。内容要过 [`ai_copilot::memory::validate_content`]
    /// （非空、不重复、单条上限）。id 为空视为新增。
    pub fn upsert_ai_memory(
        &mut self,
        id: &str,
        content: &str,
        source: &str,
        enabled: bool,
    ) -> Result<String> {
        let existing = self.ai_memory();
        let editing = (!id.trim().is_empty()).then(|| id.trim().to_string());
        let content = ai_copilot::memory::validate_content(content, &existing, editing.as_deref())
            .map_err(anyhow::Error::msg)?;
        if existing.len() >= ai_copilot::memory::MAX_MEMORIES && editing.is_none() {
            anyhow::bail!(
                "memory limit reached ({} entries)",
                ai_copilot::memory::MAX_MEMORIES
            );
        }
        let target = match editing {
            Some(id) => id,
            None => uuid::Uuid::new_v4().simple().to_string(),
        };
        let record = AiMemorySpec {
            id: target.clone(),
            content,
            source: ai_copilot::memory::MemorySource::parse(source)
                .as_str()
                .to_string(),
            enabled,
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        match self.cache.ai_memory.iter_mut().find(|m| m.id == target) {
            Some(slot) => {
                // 编辑不改写入时间，只改内容与开关。
                record.created_at.clone_into(&mut slot.created_at);
                *slot = record;
            }
            None => self.cache.ai_memory.push(record),
        }
        Ok(target)
    }

    pub fn remove_ai_memory(&mut self, id: &str) -> bool {
        let before = self.cache.ai_memory.len();
        self.cache.ai_memory.retain(|m| m.id != id);
        self.cache.ai_memory.len() != before
    }

    pub fn clear_ai_memory(&mut self) {
        self.cache.ai_memory.clear();
    }

    /// 覆盖用户自定义 Skill 清单（F8 设置页的保存入口）。
    ///
    /// 校验规则与读取时一致：id 非空、不占用内置 `general`、内容非空、id 不重复。
    /// 返回真正写进去的条数；重复 id 保留第一条。
    pub fn set_ai_skills(&mut self, skills: Vec<(String, String, String, String)>) -> usize {
        let mut seen = std::collections::HashSet::new();
        let mut kept = Vec::new();
        for (id, name, description, content) in skills {
            let id = id.trim().to_string();
            if id.is_empty()
                || id == ai_copilot::skills::GENERAL_ID
                || content.trim().is_empty()
                || !seen.insert(id.clone())
            {
                continue;
            }
            kept.push(AiSkillSpec {
                id: id.clone(),
                name: if name.trim().is_empty() {
                    id
                } else {
                    name.trim().to_string()
                },
                description: description.trim().to_string(),
                content,
            });
        }
        let count = kept.len();
        self.cache.ai_skills = kept;
        count
    }

    /// 同时运行的 AI 会话上限（默认 3，钳制在 1..=5）。
    pub fn ai_max_parallel(&self) -> usize {
        match self.cache.ai_max_parallel {
            0 => crate::app::ai_store::DEFAULT_MAX_PARALLEL,
            n => (n as usize).clamp(1, 5),
        }
    }

    /// 设置并发上限（1–5）；设置页的入口留到 M2，这里先给测试与后续 UI 用。
    #[allow(dead_code)]
    pub fn set_ai_max_parallel(&mut self, n: usize) {
        self.cache.ai_max_parallel = n.clamp(1, 5) as u8;
    }

    /// AI 面板宽度档位：360 或 520，其它值一律按 360。
    pub fn ai_panel_width(&self) -> u16 {
        match self.cache.ai_panel_width {
            520 => 520,
            _ => 360,
        }
    }

    pub fn set_ai_panel_width(&mut self, width: u16) {
        self.cache.ai_panel_width = if width >= 520 { 520 } else { 360 };
    }

    pub fn set_ai_settings(
        &mut self,
        protocol: String,
        endpoint: String,
        model: String,
        api_key: String,
        redaction_enabled: bool,
        auto_run_readonly: bool,
    ) {
        self.cache.ai_protocol = protocol.trim().to_string();
        self.cache.ai_endpoint = endpoint.trim().to_string();
        self.cache.ai_model = model.trim().to_string();
        // 空串表示「不修改已有 Key」，方便用户只改模型不动凭据。
        if !api_key.is_empty() {
            self.cache.ai_api_key = Secret::new(api_key);
        }
        self.cache.ai_no_redaction = !redaction_enabled;
        self.cache.ai_auto_run_readonly = auto_run_readonly;
    }

    pub fn set_webdav_settings(
        &mut self,
        enabled: bool,
        url: String,
        username: String,
        password: String,
        remote_path: String,
        accept_invalid_certs: bool,
    ) {
        self.cache.webdav_enabled = enabled;
        self.cache.webdav_url = url.trim().trim_end_matches('/').to_string();
        self.cache.webdav_username = username.trim().to_string();
        self.cache.webdav_password = Secret::new(password);
        self.cache.webdav_remote_path = if remote_path.trim().is_empty() {
            "fengheshell-connections.json".to_string()
        } else {
            remote_path.trim().trim_start_matches('/').to_string()
        };
        self.cache.webdav_accept_invalid_certs = accept_invalid_certs;
    }

    /// Per-edge stacks of simultaneously-expanded docked panels (#dock-stack).
    /// The stored value is sanitised (unknown kinds dropped, repeated kinds
    /// collapsed, ratios renormalised to sum to 1) before it is handed out.
    pub fn dock_stacks(&self) -> Vec<DockEdgeSer> {
        let mut out: Vec<DockEdgeSer> = Vec::new();
        // A panel can only occupy one edge: the first edge a kind appears in
        // wins across the whole store, so a corrupt config with the same panel
        // on two edges cannot hide it from both.
        let mut seen: std::collections::HashSet<String> = Default::default();
        for e in self
            .cache
            .dock_stacks
            .iter()
            .cloned()
            .filter_map(sanitize_edge)
        {
            let mut edge = e;
            edge.slots.retain(|s| seen.insert(s.kind.clone()));
            if edge.slots.len() >= 2 {
                out.push(edge);
            }
        }
        out
    }

    pub fn set_dock_stacks(&mut self, stacks: Vec<DockEdgeSer>) {
        self.cache.dock_stacks = stacks.into_iter().filter_map(sanitize_edge).collect();
    }

    /// Whether each download prompts for a save location (default false) (#87).
    pub fn download_always_ask(&self) -> bool {
        self.cache.download_always_ask
    }

    pub fn set_download_always_ask(&mut self, ask: bool) {
        self.cache.download_always_ask = ask;
    }

    // ── Session groups / folders (#41) ────────────────────────────────────

    /// Explicit groups (empty folders included). "default" is implicit.
    pub fn groups(&self) -> &[String] {
        &self.cache.groups
    }

    pub fn collapsed_session_groups(&self) -> Option<&[String]> {
        self.cache.collapsed_session_groups.as_deref()
    }

    /// Remember a Quick Connect folder's open/closed state. On the first
    /// interaction, materialise the default-collapsed state for every existing
    /// folder so expanding one folder does not accidentally expand the rest.
    pub fn set_session_group_collapsed(&mut self, name: &str, collapsed: bool) {
        if self.cache.collapsed_session_groups.is_none() {
            // Built-in groups: local shells, and the detected agent CLIs (#427).
            let mut groups = vec!["system".to_string(), "agents".to_string()];
            if self
                .cache
                .sessions
                .iter()
                .any(|session| session.group.is_empty())
            {
                groups.push("default".to_string());
            }
            groups.extend(self.cache.groups.iter().cloned());
            groups.extend(
                self.cache
                    .sessions
                    .iter()
                    .filter(|session| !session.group.is_empty())
                    .map(|session| session.group.clone()),
            );
            groups.sort();
            groups.dedup();
            self.cache.collapsed_session_groups = Some(groups);
        }

        let groups = self.cache.collapsed_session_groups.as_mut().unwrap();
        groups.retain(|group| group != name);
        if collapsed {
            groups.push(name.to_string());
            groups.sort();
            groups.dedup();
        }
    }

    /// Whether a user group already exists, including groups inferred from
    /// sessions that were created before explicit group records were added.
    pub fn session_group_exists(&self, name: &str) -> bool {
        let target = name.trim();
        if target.is_empty() {
            return false;
        }
        self.cache
            .groups
            .iter()
            .any(|group| group.trim().eq_ignore_ascii_case(target))
            || self.cache.sessions.iter().any(|session| {
                !session.group.trim().is_empty()
                    && session.group.trim().eq_ignore_ascii_case(target)
            })
    }

    /// Create an empty group. Ignores blank/reserved names and duplicates.
    pub fn add_group(&mut self, name: String) {
        let n = name.trim().to_string();
        if n.is_empty() || is_reserved_session_group(&n) || self.session_group_exists(&n) {
            return;
        }
        self.cache.groups.push(n.clone());
        if let Some(groups) = &mut self.cache.collapsed_session_groups {
            groups.push(n);
            groups.sort();
            groups.dedup();
        }
    }

    /// Delete a group. Any session still in it falls back to ungrouped — the UI
    /// only offers delete on empty groups, but we clear sessions defensively.
    pub fn remove_group(&mut self, name: &str) {
        if is_reserved_session_group(name.trim()) {
            return;
        }
        self.cache.groups.retain(|g| g != name);
        if let Some(groups) = &mut self.cache.collapsed_session_groups {
            groups.retain(|group| group != name);
        }
        for s in &mut self.cache.sessions {
            if s.group == name {
                s.group.clear();
            }
        }
    }

    /// Rename a group, moving its sessions along. No-op for reserved names.
    pub fn rename_group(&mut self, old: &str, new: String) {
        let n = new.trim().to_string();
        if n.is_empty()
            || is_reserved_session_group(old.trim())
            || is_reserved_session_group(&n)
            || n == old
            || (!n.eq_ignore_ascii_case(old) && self.session_group_exists(&n))
        {
            return;
        }
        for g in &mut self.cache.groups {
            if g == old {
                *g = n.clone();
            }
        }
        for s in &mut self.cache.sessions {
            if s.group == old {
                s.group = n.clone();
            }
        }
        if let Some(groups) = &mut self.cache.collapsed_session_groups {
            for group in groups.iter_mut() {
                if group == old {
                    *group = n.clone();
                }
            }
            groups.sort();
            groups.dedup();
        }
        self.cache.groups.sort();
        self.cache.groups.dedup();
    }

    pub fn save(&self) -> Result<()> {
        let _lock = lock_config(&self.path)?;
        if read_config_snapshot(&self.path)? != *self.disk_snapshot.borrow() {
            anyhow::bail!("Configuration changed in another process; reload before saving. Existing connections were preserved.");
        }
        // Build a disk copy where every non-empty password is encrypted.
        let mut disk = self.cache.clone();
        for session in &mut disk.sessions {
            if !session.password.is_empty() && !session.password.is_local_ciphertext() {
                let enc = Self::encrypt(&self.key, session.password.as_str())?;
                session.password = Secret::new(enc);
            }
            if !session.private_key_inline.is_empty()
                && !session.private_key_inline.is_local_ciphertext()
            {
                let enc = Self::encrypt(&self.key, session.private_key_inline.as_str())?;
                session.private_key_inline = Secret::new(enc);
            }
            for trigger in &mut session.triggers {
                if !trigger.response.is_empty() && !trigger.response.is_local_ciphertext() {
                    let enc = Self::encrypt(&self.key, trigger.response.as_str())?;
                    trigger.response = Secret::new(enc);
                }
            }
        }
        if !disk.webdav_password.is_empty() && !disk.webdav_password.is_local_ciphertext() {
            let enc = Self::encrypt(&self.key, disk.webdav_password.as_str())?;
            disk.webdav_password = Secret::new(enc);
        }
        if !disk.ai_api_key.is_empty() && !disk.ai_api_key.is_local_ciphertext() {
            let enc = Self::encrypt(&self.key, disk.ai_api_key.as_str())?;
            disk.ai_api_key = Secret::new(enc);
        }
        for profile in &mut disk.ai_model_profiles {
            if !profile.api_key.is_empty() && !profile.api_key.is_local_ciphertext() {
                let enc = Self::encrypt(&self.key, profile.api_key.as_str())?;
                profile.api_key = Secret::new(enc);
            }
        }
        let raw = serde_json::to_string_pretty(&disk)?;
        // Write to a sibling temp file then rename — cheap atomicity.
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, &raw).with_context(|| format!("failed to write {}", tmp.display()))?;
        // Restrict to owner-only before publishing (#34): sessions.json holds
        // (encrypted) credentials, so it shouldn't be world-readable. Set 0600
        // on the temp file so the permission is already in place at rename.
        // Windows %APPDATA% is owner-restricted by default ACLs — no-op there.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
                .with_context(|| format!("failed to set permissions on {}", tmp.display()))?;
        }
        fs::rename(&tmp, &self.path)
            .with_context(|| format!("failed to finalise {}", self.path.display()))?;
        *self.disk_snapshot.borrow_mut() = Some(raw.clone());
        self.sync_backup(&raw);
        Ok(())
    }

    fn sync_backup(&self, raw: &str) {
        let Some(backup_dir) = &self.backup_dir else {
            return;
        };
        if let Err(e) = fs::create_dir_all(backup_dir) {
            tracing::warn!(
                "failed to create user config backup dir {}: {e}",
                backup_dir.display()
            );
            return;
        }

        let backup_sessions = backup_dir.join("sessions.json");
        let tmp = backup_sessions.with_extension("json.tmp");
        if let Err(e) = fs::write(&tmp, raw) {
            tracing::warn!("failed to write {}: {e}", tmp.display());
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        if let Err(e) = fs::rename(&tmp, &backup_sessions) {
            tracing::warn!("failed to finalise {}: {e}", backup_sessions.display());
        }

        if let Some(config_dir) = self.path.parent() {
            for name in ["secret.key", "known_hosts"] {
                let src = config_dir.join(name);
                let dst = backup_dir.join(name);
                if src.exists() {
                    if let Err(e) = fs::copy(&src, &dst) {
                        tracing::warn!(
                            "failed to sync {} to user config backup {}: {e}",
                            src.display(),
                            dst.display()
                        );
                    }
                    #[cfg(unix)]
                    if name == "secret.key" {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o600));
                    }
                }
            }
        }
    }

    // ── Portable export / import (issue #46) ──────────────────────────────

    /// Encrypt a password with the portable export key → `"enc:exp:v1:<b64>"`.
    fn encrypt_export(plaintext: &str) -> Result<String> {
        let cipher = ChaCha20Poly1305::new((&Self::EXPORT_KEY).into());
        let nonce = ChaCha20Poly1305::generate_nonce(&mut OsRng);
        let ciphertext = cipher
            .encrypt(&nonce, plaintext.as_bytes())
            .map_err(|e| anyhow::anyhow!("export encrypt error: {e}"))?;
        let mut blob = nonce.to_vec();
        blob.extend_from_slice(&ciphertext);
        Ok(format!(
            "{}{}",
            Self::EXPORT_PREFIX,
            URL_SAFE_NO_PAD.encode(&blob)
        ))
    }

    /// Decrypt a value produced by [`Self::encrypt_export`]; `None` if it isn't one.
    /// Files exported before the FengheShell rebrand carry the legacy key, so
    /// that one is tried as a fallback.
    fn decrypt_export(s: &str) -> Option<String> {
        Self::decrypt_with_export_key(s, &Self::EXPORT_KEY)
            .or_else(|| Self::decrypt_with_export_key(s, &Self::LEGACY_EXPORT_KEY))
    }

    fn decrypt_with_export_key(s: &str, key: &[u8; 32]) -> Option<String> {
        let b64 = s.strip_prefix(Self::EXPORT_PREFIX)?;
        let blob = URL_SAFE_NO_PAD.decode(b64).ok()?;
        if blob.len() < 12 {
            return None;
        }
        let (nonce_bytes, ciphertext) = blob.split_at(12);
        let cipher = ChaCha20Poly1305::new(key.into());
        let nonce = chacha20poly1305::Nonce::from_slice(nonce_bytes);
        let plain = cipher.decrypt(nonce, ciphertext).ok()?;
        String::from_utf8(plain).ok()
    }

    /// Export all sessions to a portable JSON file. Passwords are re-encrypted
    /// with the built-in export key; everything else stays plaintext so the
    /// file is human-readable and editable. Returns the number of sessions.
    pub fn export_json(&self) -> Result<(String, usize)> {
        let mut out = ExportFile {
            fengheshell_export: 1,
            sessions: self.cache.sessions.clone(),
        };
        for s in &mut out.sessions {
            // `cache` holds plaintext passwords; obfuscate with the export key.
            if !s.password.is_empty() {
                let enc = Self::encrypt_export(s.password.as_str())?;
                s.password = Secret::new(enc);
            }
            if !s.private_key_inline.is_empty() {
                let enc = Self::encrypt_export(s.private_key_inline.as_str())?;
                s.private_key_inline = Secret::new(enc);
            }
            for trigger in &mut s.triggers {
                if !trigger.response.is_empty() {
                    let enc = Self::encrypt_export(trigger.response.as_str())?;
                    trigger.response = Secret::new(enc);
                }
            }
            // `last_used` is machine-local noise — don't carry it across.
            s.last_used = None;
        }
        Ok((serde_json::to_string_pretty(&out)?, out.sessions.len()))
    }

    /// Export all sessions to a portable JSON file. Passwords are re-encrypted
    /// with the built-in export key; everything else stays plaintext so the
    /// file is human-readable and editable. Returns the number of sessions.
    pub fn export_to(&self, path: &Path) -> Result<usize> {
        let (raw, count) = self.export_json()?;
        fs::write(path, raw).with_context(|| format!("failed to write {}", path.display()))?;
        Ok(count)
    }
}

/// Isolated fixture for controller tests; never resolves the user's profile.
#[cfg(test)]
#[cfg_attr(not(windows), allow(dead_code))] // only the Windows reveal test uses it
pub(crate) fn fixture_store(path: PathBuf, sessions: Vec<Session>) -> ConfigStore {
    let mut store = tests::temp_store();
    store.path = path;
    store.cache.sessions = sessions;
    store
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn temp_store() -> ConfigStore {
        let path = std::env::temp_dir().join(format!("ms-test-{}.json", Uuid::new_v4()));
        ConfigStore {
            path,
            backup_dir: None,
            disk_snapshot: std::cell::RefCell::new(None),
            cache: ConfigFile::default(),
            key: [7u8; 32],
        }
    }

    #[test]
    fn data_dir_is_absolute_so_the_ui_can_show_it() {
        // 设置页会把这个路径直接显示给用户（MCP 配置位置那一行），
        // 相对路径在便携模式下会变成一句猜谜。
        let dir = data_dir();
        assert!(dir.is_absolute(), "data dir must be absolute: {dir:?}");
        assert!(!dir.as_os_str().is_empty());
    }

    #[test]
    fn completion_toggle_round_trips_and_defaults_to_on() {
        let mut store = temp_store();
        // 默认开启。
        assert!(store.ai_completion_enabled());
        store.set_ai_completion_enabled(false);
        assert!(!store.ai_completion_enabled());
        store.set_ai_completion_enabled(true);
        assert!(store.ai_completion_enabled());
        // 旧配置文件没有这个字段时同样按「开启」处理。
        let mut legacy = temp_store();
        legacy.cache = serde_json::from_str("{}").expect("legacy config must deserialize");
        assert!(legacy.ai_completion_enabled());
    }

    #[test]
    fn ai_settings_round_trip_and_the_api_key_stays_encrypted_on_disk() {
        let mut store = temp_store();
        let path = store.path.clone();
        store.set_ai_settings(
            "ollama".into(),
            "http://localhost:11434/v1".into(),
            "qwen2.5-coder:7b".into(),
            "sk-secret".into(),
            true,
            true,
        );
        assert_eq!(store.ai_protocol(), "ollama");
        assert_eq!(store.ai_endpoint(), "http://localhost:11434/v1");
        assert_eq!(store.ai_model(), "qwen2.5-coder:7b");
        assert_eq!(store.ai_api_key(), "sk-secret");
        assert!(store.ai_redaction_enabled());
        assert!(store.ai_auto_run_readonly());

        store.save().expect("save must succeed");
        let raw = std::fs::read_to_string(&path).expect("config file must exist");
        assert!(raw.contains("enc:v1:"), "API key must be encrypted on disk");
        assert!(
            !raw.contains("sk-secret"),
            "plaintext key must never be written"
        );

        // 空 Key = 保留已保存的密钥，方便只改模型不动凭据。
        store.set_ai_settings(
            "openai-completions".into(),
            "https://api.openai.com/v1".into(),
            "gpt-4o-mini".into(),
            "".into(),
            false,
            false,
        );
        assert_eq!(store.ai_api_key(), "sk-secret");
        assert!(!store.ai_redaction_enabled());
        assert!(!store.ai_auto_run_readonly());
    }

    #[test]
    fn model_profiles_keep_one_default_and_encrypt_their_keys() {
        let mut store = temp_store();
        let path = store.path.clone();
        // 空表时回落到单份设置，名字固定。
        store.set_ai_settings(
            "openai-completions".into(),
            "https://api.openai.com/v1".into(),
            "gpt-4o-mini".into(),
            "sk-legacy".into(),
            true,
            false,
        );
        let fallback = store.ai_default_profile();
        assert_eq!(fallback.name, DEFAULT_PROFILE_NAME);
        assert_eq!(fallback.api_key.as_str(), "sk-legacy");

        store
            .upsert_ai_model_profile(AiModelProfileSpec {
                name: "deepseek".into(),
                protocol: "deepseek-thinking".into(),
                endpoint: "https://api.deepseek.com".into(),
                model: "deepseek-chat".into(),
                api_key: Secret::new("sk-deepseek"),
                default: true,
            })
            .unwrap();
        store
            .upsert_ai_model_profile(AiModelProfileSpec {
                name: "local".into(),
                protocol: "ollama".into(),
                endpoint: "http://localhost:11434/v1".into(),
                model: "qwen2.5-coder:7b".into(),
                api_key: Secret::new(String::new()),
                default: false,
            })
            .unwrap();
        assert_eq!(store.ai_default_profile().name, "deepseek");
        assert_eq!(
            store.ai_profile_by_name("local").unwrap().model,
            "qwen2.5-coder:7b"
        );

        // 切默认必须唯一。
        store
            .upsert_ai_model_profile(AiModelProfileSpec {
                name: "local".into(),
                protocol: "ollama".into(),
                endpoint: "http://localhost:11434/v1".into(),
                model: "qwen2.5-coder:7b".into(),
                api_key: Secret::new(String::new()),
                default: true,
            })
            .unwrap();
        let profiles = store.ai_model_profiles();
        assert_eq!(profiles.iter().filter(|p| p.default).count(), 1);
        assert_eq!(store.ai_default_profile().name, "local");
        // 空 Key 的二次保存不会清掉已存的密钥。
        assert_eq!(
            store
                .ai_profile_by_name("deepseek")
                .unwrap()
                .api_key
                .as_str(),
            "sk-deepseek"
        );

        store.save().expect("save");
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            !raw.contains("sk-deepseek"),
            "profile key must be encrypted"
        );
        assert!(raw.contains("ai_model_profiles"));

        // 删掉默认项：剩下的第一份顶上。
        assert!(store.remove_ai_model_profile("local"));
        assert_eq!(store.ai_default_profile().name, "deepseek");
        assert!(store.remove_ai_model_profile("deepseek"));
        assert_eq!(store.ai_default_profile().name, DEFAULT_PROFILE_NAME);
        assert!(!store.remove_ai_model_profile("nope"));
    }

    #[test]
    fn memory_entries_are_validated_and_toggleable() {
        let mut store = temp_store();
        let id = store
            .upsert_ai_memory("", "生产集群禁执行 kubectl delete", "manual", true)
            .expect("first memory");
        assert_eq!(store.ai_active_memory().len(), 1);
        // 重复内容被拒。
        assert!(store
            .upsert_ai_memory("", "生产集群禁执行 kubectl delete", "manual", true)
            .is_err());
        // 空内容被拒。
        assert!(store.upsert_ai_memory("", "   ", "manual", true).is_err());
        // 停用后不进注入列表，但列表里还在。
        assert!(store
            .upsert_ai_memory(&id, "生产集群禁执行 kubectl delete", "manual", false)
            .is_ok());
        assert!(store.ai_active_memory().is_empty());
        assert_eq!(store.ai_memory().len(), 1);
        // AI 提议来源。
        let proposed = store
            .upsert_ai_memory("", "日志默认在 /var/log/nginx", "ai-proposed", true)
            .unwrap();
        assert_eq!(
            store
                .ai_memory()
                .into_iter()
                .find(|m| m.id == proposed)
                .unwrap()
                .source,
            ai_copilot::memory::MemorySource::AiProposed
        );
        assert!(store.remove_ai_memory(&id));
        store.clear_ai_memory();
        assert!(store.ai_memory().is_empty());
    }

    #[test]
    fn skills_save_rejects_builtin_and_duplicate_ids() {
        let mut store = temp_store();
        let kept = store.set_ai_skills(vec![
            (
                "user-mysql".into(),
                "MySQL".into(),
                "慢查询".into(),
                "show full processlist".into(),
            ),
            // 内置 id、空内容、重复 id 都要被丢掉。
            ("general".into(), "General".into(), "".into(), "nope".into()),
            ("empty".into(), "Empty".into(), "".into(), "".into()),
            (
                "user-mysql".into(),
                "dupe".into(),
                "".into(),
                "dup content".into(),
            ),
        ]);
        assert_eq!(kept, 1);
        let skills = store.ai_skills();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].id, "user-mysql");
        assert_eq!(skills[0].description, "慢查询");
    }

    #[test]
    fn ai_yolo_mode_defaults_off_and_toggles() {
        let mut store = temp_store();
        // 完全信任模式必须默认关闭，只能由用户显式开启。
        assert!(!store.ai_yolo_mode());
        store.set_ai_yolo_mode(true);
        assert!(store.ai_yolo_mode());
        store.set_ai_yolo_mode(false);
        assert!(!store.ai_yolo_mode());
        // 旧配置文件没有这个字段时按「关闭」处理。
        let mut legacy = temp_store();
        legacy.cache = serde_json::from_str("{}").expect("legacy config must deserialize");
        assert!(!legacy.ai_yolo_mode());
    }

    #[test]
    fn terminal_cursor_style_defaults_and_validates() {
        let mut store = temp_store();
        assert_eq!(store.terminal_cursor_style(), "block");

        store.set_terminal_cursor_style("bar".into());
        assert_eq!(store.terminal_cursor_style(), "bar");
        store.set_terminal_cursor_style("underline".into());
        assert_eq!(store.terminal_cursor_style(), "underline");
        store.set_terminal_cursor_style("unexpected".into());
        assert_eq!(store.terminal_cursor_style(), "block");

        store.cache = serde_json::from_str("{}").expect("legacy config must deserialize");
        assert_eq!(store.terminal_cursor_style(), "block");
    }

    #[test]
    fn sftp_visible_columns_keep_name_and_ignore_unknown_values() {
        let mut store = temp_store();
        store.set_sftp_visible_columns(vec!["owner".into(), "unknown".into(), "owner".into()]);
        assert_eq!(
            store.sftp_visible_columns(),
            vec!["name".to_string(), "owner".to_string()]
        );
    }

    #[test]
    fn missing_sftp_columns_use_the_current_default() {
        let store = temp_store();
        assert_eq!(store.sftp_visible_columns().len(), 7);
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn renderer_mode_preserves_compatibility_default_and_validates() {
        let mut store = temp_store();
        assert_eq!(store.renderer_mode(), "software");

        store.set_renderer_mode("auto".into());
        assert_eq!(store.renderer_mode(), "auto");
        store.set_renderer_mode("gpu".into());
        assert_eq!(store.renderer_mode(), "gpu");
        store.set_renderer_mode("unexpected".into());
        assert_eq!(store.renderer_mode(), "software");

        store.cache = serde_json::from_str("{}").expect("legacy config must deserialize");
        assert_eq!(store.renderer_mode(), "software");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn renderer_mode_preserves_linux_automatic_default_and_validates() {
        let mut store = temp_store();
        assert_eq!(store.renderer_mode(), "auto");

        store.set_renderer_mode("gpu".into());
        assert_eq!(store.renderer_mode(), "gpu");
        store.set_renderer_mode("software".into());
        assert_eq!(store.renderer_mode(), "software");
        store.set_renderer_mode("unexpected".into());
        assert_eq!(store.renderer_mode(), "auto");

        store.cache = serde_json::from_str("{}").expect("legacy config must deserialize");
        assert_eq!(store.renderer_mode(), "auto");
    }

    #[test]
    fn quick_connect_groups_default_collapsed_and_remember_expansion() {
        let mut store = temp_store();
        store.cache.groups = vec!["production".into(), "staging".into()];
        store.cache.sessions.push(Session {
            group: "production".into(),
            ..sample_session("server")
        });

        assert!(store.collapsed_session_groups().is_none());
        store.set_session_group_collapsed("production", false);

        let collapsed = store.collapsed_session_groups().unwrap();
        assert!(!collapsed.iter().any(|group| group == "production"));
        assert!(collapsed.iter().any(|group| group == "staging"));
        assert!(collapsed.iter().any(|group| group == "system"));

        store.set_session_group_collapsed("production", true);
        assert!(store
            .collapsed_session_groups()
            .unwrap()
            .iter()
            .any(|group| group == "production"));
    }

    /// Display order for these tests: default(d1, d2), alpha(a1), beta(b1, b2)
    /// — "default" first, named groups alphabetically, stored Vec order
    /// matching display order.
    fn reorder_store() -> ConfigStore {
        let mut store = temp_store();
        store.cache.sessions = vec![
            sample_session("d1"),
            sample_session("d2"),
            Session {
                group: "alpha".into(),
                ..sample_session("a1")
            },
            Session {
                group: "beta".into(),
                ..sample_session("b1")
            },
            Session {
                group: "beta".into(),
                ..sample_session("b2")
            },
        ];
        // Empty collapse list = every group expanded.
        store.cache.collapsed_session_groups = Some(Vec::new());
        store
    }

    fn id_of(store: &ConfigStore, name: &str) -> String {
        store
            .sessions()
            .iter()
            .find(|s| s.name == name)
            .expect("session present")
            .id
            .clone()
    }

    fn order_of(store: &ConfigStore) -> Vec<(String, String)> {
        store
            .sessions()
            .iter()
            .map(|s| (s.name.clone(), s.group.clone()))
            .collect()
    }

    #[test]
    fn reorder_session_swaps_same_group_neighbours() {
        let mut store = reorder_store();
        assert!(store.reorder_session(&id_of(&store, "d1"), 1));
        assert_eq!(
            order_of(&store)[..2],
            [("d2".into(), "".into()), ("d1".into(), "".into())]
        );
    }

    #[test]
    fn reorder_session_hops_down_into_next_group_at_its_top() {
        let mut store = reorder_store();
        assert!(store.reorder_session(&id_of(&store, "d2"), 1));
        assert_eq!(
            order_of(&store)[1..4],
            [
                ("d2".into(), "alpha".into()),
                ("a1".into(), "alpha".into()),
                ("b1".into(), "beta".into()),
            ]
        );
    }

    #[test]
    fn reorder_session_hops_up_into_previous_group_at_its_bottom() {
        let mut store = reorder_store();
        assert!(store.reorder_session(&id_of(&store, "a1"), -1));
        assert_eq!(
            order_of(&store)[..3],
            [
                ("d1".into(), "".into()),
                ("d2".into(), "".into()),
                ("a1".into(), "".into()),
            ]
        );
    }

    #[test]
    fn reorder_session_skips_collapsed_groups() {
        let mut store = reorder_store();
        store.set_session_group_collapsed("alpha", true);
        assert!(store.reorder_session(&id_of(&store, "d2"), 1));
        assert_eq!(
            order_of(&store)[1..4],
            [
                ("a1".into(), "alpha".into()),
                ("d2".into(), "beta".into()),
                ("b1".into(), "beta".into()),
            ]
        );
    }

    #[test]
    fn reorder_session_lands_in_empty_explicit_folder() {
        let mut store = reorder_store();
        store.cache.groups.push("gamma".into());
        assert!(store.reorder_session(&id_of(&store, "b2"), 1));
        let last = store.sessions().iter().find(|s| s.name == "b2").unwrap();
        assert_eq!(last.group, "gamma");
    }

    #[test]
    fn reorder_session_keeps_emptied_implicit_group_as_folder() {
        let mut store = reorder_store();
        assert!(store.reorder_session(&id_of(&store, "a1"), 1));
        assert_eq!(
            store
                .sessions()
                .iter()
                .find(|s| s.name == "a1")
                .unwrap()
                .group,
            "beta"
        );
        assert!(store.groups().iter().any(|g| g == "alpha"));
    }

    #[test]
    fn reorder_session_no_op_at_list_edges() {
        let mut store = reorder_store();
        assert!(!store.reorder_session(&id_of(&store, "d1"), -1));
        assert!(!store.reorder_session(&id_of(&store, "b2"), 1));
        assert_eq!(order_of(&store).len(), 5);
    }

    #[test]
    fn reorder_session_cross_group_needs_a_collapse_list() {
        let mut store = reorder_store();
        store.cache.collapsed_session_groups = None;
        // Same-group hops still work ...
        assert!(store.reorder_session(&id_of(&store, "d1"), 1));
        // ... but crossing a boundary does not: no list means every group
        // renders collapsed (mirrors build_session_rows).
        assert!(!store.reorder_session(&id_of(&store, "b2"), 1));
    }

    #[test]
    fn issue_316_reserved_system_groups_are_repaired_and_rejected() {
        let mut system_session = sample_session("misfiled");
        system_session.group = "system".into();
        system_session.password = Secret::default();
        let mut default_session = sample_session("legacy-default");
        default_session.group = "Default".into();
        let mut cfg = ConfigFile {
            sessions: vec![system_session, default_session],
            groups: vec![
                "system".into(),
                "System".into(),
                "default".into(),
                "prod".into(),
            ],
            collapsed_session_groups: Some(vec!["system".into(), "prod".into()]),
            ..ConfigFile::default()
        };

        assert!(normalize_reserved_session_groups(&mut cfg));
        assert_eq!(cfg.groups, ["prod"]);
        assert!(cfg.sessions.iter().all(|session| session.group.is_empty()));
        assert!(cfg.sessions[0].password.is_empty());
        // The built-in system folder's collapse preference is display state,
        // not a user-created group, so normalization must preserve it.
        assert_eq!(
            cfg.collapsed_session_groups.as_deref(),
            Some(["system".to_string(), "prod".to_string()].as_slice())
        );

        let mut store = temp_store();
        store.add_group("system".into());
        store.add_group("DEFAULT".into());
        store.add_group("prod".into());
        store.rename_group("prod", "System".into());
        assert_eq!(store.groups(), ["prod"]);

        let mut session = sample_session("server");
        session.group = "SYSTEM".into();
        let id = session.id.clone();
        store.upsert(session);
        assert_eq!(store.get(&id).unwrap().group, "");
    }

    #[test]
    fn session_group_names_are_unique_case_insensitively() {
        let mut store = temp_store();
        store.add_group("Production".into());
        store.add_group("production".into());
        assert_eq!(store.groups(), ["Production"]);
        assert!(store.session_group_exists(" PRODUCTION "));

        let mut session = sample_session("staging-server");
        session.group = "Staging".into();
        store.upsert(session);
        assert!(store.session_group_exists("staging"));

        store.rename_group("Production", "STAGING".into());
        assert_eq!(store.groups(), ["Production"]);

        // Changing only the spelling/case of the same group remains valid.
        store.rename_group("Production", "production".into());
        assert_eq!(store.groups(), ["production"]);
    }

    #[test]
    fn macos_renderer_mode_defaults_to_cpu_and_preserves_gpu_choices() {
        assert_eq!(normalize_macos_renderer_mode(""), "software");
        assert_eq!(normalize_macos_renderer_mode("software"), "software");
        assert_eq!(normalize_macos_renderer_mode("femtovg"), "femtovg");
        assert_eq!(normalize_macos_renderer_mode("skia"), "skia");
        assert_eq!(normalize_macos_renderer_mode("unexpected"), "software");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn renderer_mode_uses_macos_backends_and_validates() {
        let mut store = temp_store();
        assert_eq!(store.renderer_mode(), "software");

        store.set_renderer_mode("skia".into());
        assert_eq!(store.renderer_mode(), "skia");
        store.set_renderer_mode("femtovg".into());
        assert_eq!(store.renderer_mode(), "femtovg");
        store.set_renderer_mode("software".into());
        assert_eq!(store.renderer_mode(), "software");
        store.set_renderer_mode("unexpected".into());
        assert_eq!(store.renderer_mode(), "software");

        store.cache = serde_json::from_str("{}").expect("legacy config must deserialize");
        assert_eq!(store.renderer_mode(), "software");
    }

    #[test]
    fn terminal_cursor_color_normalizes_and_rejects_invalid_values() {
        let mut store = temp_store();
        assert_eq!(store.terminal_cursor_color(), "");

        assert!(store.set_terminal_cursor_color("#1a2B3c"));
        assert_eq!(store.terminal_cursor_color(), "#1A2B3C");
        assert!(store.set_terminal_cursor_color("abcdef"));
        assert_eq!(store.terminal_cursor_color(), "#ABCDEF");

        assert!(!store.set_terminal_cursor_color("#12345"));
        assert_eq!(store.terminal_cursor_color(), "#ABCDEF");
        assert!(!store.set_terminal_cursor_color("#GG0000"));
        assert_eq!(store.terminal_cursor_color(), "#ABCDEF");
    }

    fn sample_session(name: &str) -> Session {
        Session {
            name: name.into(),
            host: "192.168.100.2".into(),
            port: 22,
            user: "root".into(),
            ..Session::new_empty()
        }
    }

    #[test]
    fn restores_and_syncs_user_config_backup() {
        let base = std::env::temp_dir().join(format!("ms-backup-{}", Uuid::new_v4()));
        let primary = base.join("portable");
        let backup = base.join("user");
        std::fs::create_dir_all(&primary).unwrap();
        std::fs::create_dir_all(&backup).unwrap();

        let backup_cfg = ConfigFile {
            sessions: vec![sample_session("saved")],
            ..ConfigFile::default()
        };
        std::fs::write(
            backup.join("sessions.json"),
            serde_json::to_string_pretty(&backup_cfg).unwrap(),
        )
        .unwrap();
        std::fs::write(backup.join("secret.key"), [9u8; 32]).unwrap();

        restore_user_backup_if_needed(&primary, &backup);
        assert!(sessions_file_has_connections(
            &primary.join("sessions.json")
        ));
        assert_eq!(
            std::fs::read(primary.join("secret.key")).unwrap(),
            [9u8; 32]
        );

        let store = ConfigStore {
            path: primary.join("sessions.json"),
            backup_dir: Some(backup.clone()),
            disk_snapshot: std::cell::RefCell::new(
                read_config_snapshot(&primary.join("sessions.json")).unwrap(),
            ),
            cache: ConfigFile {
                sessions: vec![sample_session("new")],
                ..ConfigFile::default()
            },
            key: [7u8; 32],
        };
        std::fs::write(primary.join("secret.key"), [7u8; 32]).unwrap();
        store.save().unwrap();

        let raw = std::fs::read_to_string(backup.join("sessions.json")).unwrap();
        let cfg: ConfigFile = serde_json::from_str(&raw).unwrap();
        assert_eq!(cfg.sessions.len(), 1);
        assert_eq!(cfg.sessions[0].name, "new");
        assert_eq!(std::fs::read(backup.join("secret.key")).unwrap(), [7u8; 32]);

        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn wallpaper_defaults_to_ms_but_keeps_explicit_choice() {
        // Fresh install (no file).
        let fresh = fresh_config();
        assert_eq!(fresh.wallpaper, "builtin:ms");
        assert!((fresh.wallpaper_overlay - 0.85).abs() < f32::EPSILON);
        // User upgrading from before the feature: JSON without the key.
        let cfg: ConfigFile = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.wallpaper, "builtin:tech");
        // An explicit "无"/none (stored as "") is preserved, not re-defaulted.
        let cfg: ConfigFile = serde_json::from_str(r#"{"wallpaper":""}"#).unwrap();
        assert_eq!(cfg.wallpaper, "");
        // A custom choice is preserved.
        let cfg: ConfigFile = serde_json::from_str(r#"{"wallpaper":"builtin:light"}"#).unwrap();
        assert_eq!(cfg.wallpaper, "builtin:light");

        let mut cfg = ConfigFile {
            wallpaper: "builtin:miku".to_string(),
            defaults_rev: DEFAULTS_REV,
            ..ConfigFile::default()
        };
        assert!(!migrate_defaults(&mut cfg));
        assert_eq!(cfg.wallpaper, "builtin:miku");
    }

    #[test]
    fn wallpaper_transparency_default_migrates_without_overwriting_custom_value() {
        let mut old_default = ConfigFile {
            wallpaper_overlay: PREVIOUS_DEFAULT_WALLPAPER_OVERLAY,
            defaults_rev: 2,
            ..ConfigFile::default()
        };
        assert!(migrate_defaults(&mut old_default));
        assert!((old_default.wallpaper_overlay - 0.85).abs() < f32::EPSILON);

        let mut custom = ConfigFile {
            wallpaper_overlay: 0.70,
            defaults_rev: 2,
            ..ConfigFile::default()
        };
        assert!(migrate_defaults(&mut custom));
        assert!((custom.wallpaper_overlay - 0.70).abs() < f32::EPSILON);
    }

    #[test]
    fn output_highlight_defaults_and_preset_validation() {
        let mut store = temp_store();
        assert!(store.output_highlight_enabled());
        assert!(store.json_format_output());
        assert_eq!(store.output_highlight_preset(), "log");

        store.set_output_highlight_enabled(false);
        store.set_output_highlight_preset("devops".to_string());
        assert!(!store.output_highlight_enabled());
        store.set_json_format_output(false);
        assert!(!store.json_format_output());
        assert_eq!(store.output_highlight_preset(), "devops");

        store.set_output_highlight_preset("future-preset".to_string());
        assert_eq!(store.output_highlight_preset(), "log");

        store.add_output_highlight_rule(OutputHighlightRule {
            pattern: "  connection refused  ".to_string(),
            regex: false,
            case_sensitive: false,
            whole_line: true,
            color: "unknown".to_string(),
            enabled: true,
        });
        assert_eq!(store.output_highlight_rules().len(), 1);
        assert_eq!(
            store.output_highlight_rules()[0].pattern,
            "connection refused"
        );
        assert_eq!(store.output_highlight_rules()[0].color, "red");
        store.set_output_highlight_rule_enabled(0, false);
        assert!(!store.output_highlight_rules()[0].enabled);
        store.remove_output_highlight_rule(0);
        assert!(store.output_highlight_rules().is_empty());

        // An older settings file without either field retains the feature that
        // shipped in the previous version: enabled with the log preset.
        let legacy: ConfigFile = serde_json::from_str("{}").unwrap();
        store.cache = legacy;
        assert!(store.output_highlight_enabled());
        assert_eq!(store.output_highlight_preset(), "log");
    }

    #[test]
    fn saved_password_encrypts_and_decrypts_without_changes() {
        let mut store = temp_store();
        let password = "p@ss word!^&*中文";
        store.cache.sessions.push(Session {
            name: "windows-password".into(),
            host: "192.168.100.2".into(),
            port: 22,
            user: "root".into(),
            password: Secret::new(password),
            ..Session::new_empty()
        });

        store.save().unwrap();
        let raw = std::fs::read_to_string(&store.path).unwrap();
        assert!(!raw.contains(password));
        let disk: ConfigFile = serde_json::from_str(&raw).unwrap();
        let encrypted = disk.sessions[0].password.as_str();
        assert!(encrypted.starts_with(ConfigStore::ENC_PREFIX));
        assert_eq!(
            ConfigStore::try_decrypt(&store.key, encrypted).as_deref(),
            Some(password)
        );

        let _ = std::fs::remove_file(&store.path);
    }

    #[test]
    fn export_import_roundtrip_preserves_password() {
        let mut a = temp_store();
        a.cache.sessions.push(Session {
            name: "pve".into(),
            host: "192.168.100.2".into(),
            port: 22,
            user: "root".into(),
            password: Secret::new("s3cr3t"),
            ..Session::new_empty()
        });

        let export_path = std::env::temp_dir().join(format!("ms-exp-{}.json", Uuid::new_v4()));
        assert_eq!(a.export_to(&export_path).unwrap(), 1);

        // The file keeps host/user plaintext but the password is obfuscated.
        let raw = std::fs::read_to_string(&export_path).unwrap();
        assert!(raw.contains("192.168.100.2"));
        assert!(raw.contains(ConfigStore::EXPORT_PREFIX));
        assert!(!raw.contains("s3cr3t"));

        // Importing into a fresh store recovers the plaintext password.
        let mut b = temp_store();
        assert_eq!(b.import_from(&export_path).unwrap(), (1, 0));
        assert_eq!(b.cache.sessions.len(), 1);
        assert_eq!(b.cache.sessions[0].password.as_str(), "s3cr3t");
        assert_eq!(b.cache.sessions[0].host, "192.168.100.2");

        // Re-importing the same file skips the duplicate.
        assert_eq!(b.import_from(&export_path).unwrap(), (0, 1));

        let _ = std::fs::remove_file(&export_path);
        let _ = std::fs::remove_file(&a.path);
        let _ = std::fs::remove_file(&b.path);
    }

    #[test]
    fn imports_finalshell_export_and_reencrypts_password_at_rest() {
        let mut store = temp_store();
        let raw = r#"{
            "conection_type": 100,
            "name": "FinalShell host",
            "host": "192.0.2.20",
            "port": 22,
            "user_name": "operator",
            "password": "AwcLDRETFx1OXQgZJNatCplesw+x/P04",
            "authentication_type": 1,
            "terminal_encoding": "UTF-8"
        }"#;

        assert_eq!(store.import_json(raw).unwrap(), (1, 0));
        let session = &store.cache.sessions[0];
        assert_eq!(session.host, "192.0.2.20");
        assert_eq!(session.user, "operator");
        assert_eq!(session.password.as_str(), "meatshell-test");

        let saved = std::fs::read_to_string(&store.path).unwrap();
        assert!(!saved.contains("meatshell-test"));
        let disk: ConfigFile = serde_json::from_str(&saved).unwrap();
        assert!(disk.sessions[0]
            .password
            .as_str()
            .starts_with(ConfigStore::ENC_PREFIX));

        let _ = std::fs::remove_file(&store.path);
    }

    #[test]
    fn issue_300_interface_defaults_and_ranges_are_safe() {
        let mut store = temp_store();

        // Legacy configs keep the safe confirmation and familiar paste aliases.
        store.cache = serde_json::from_str("{}").unwrap();
        assert!(store.paste_confirm_enabled());
        assert!(store.extra_paste_shortcuts_enabled());
        assert!(!store.zen_mode());
        assert_eq!(store.terminal_line_spacing(), 1.0);

        store.set_terminal_line_spacing(0.1);
        assert_eq!(store.terminal_line_spacing(), 0.8);
        store.set_terminal_line_spacing(9.0);
        assert_eq!(store.terminal_line_spacing(), 1.5);

        store.set_paste_confirm_enabled(false);
        store.set_extra_paste_shortcuts_enabled(false);
        store.set_zen_mode(true);
        assert!(!store.paste_confirm_enabled());
        assert!(!store.extra_paste_shortcuts_enabled());
        assert!(store.zen_mode());
    }

    #[test]
    fn issue_494_editor_embedded_defaults_off_and_round_trips() {
        let mut store = temp_store();
        // Existing configs keep the detached editor window.
        store.cache = serde_json::from_str("{}").unwrap();
        assert!(!store.editor_embedded());

        store.set_editor_embedded(true);
        let json = serde_json::to_string(&store.cache).unwrap();
        store.cache = serde_json::from_str(&json).unwrap();
        assert!(store.editor_embedded());
    }

    #[test]
    fn reorder_session_swaps_same_group_siblings_only() {
        let mut store = temp_store();
        let mk = |id: &str, group: &str| Session {
            id: id.into(),
            name: id.into(),
            group: group.into(),
            ..Session::new_empty()
        };
        store.cache.sessions = vec![mk("a", ""), mk("x", "ops"), mk("b", ""), mk("c", "")];

        // Moving "c" up swaps it with the nearest ungrouped sibling ("b"),
        // leaving the grouped session in between untouched.
        assert!(store.reorder_session("c", -1));
        assert_eq!(
            store
                .sessions()
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "x", "c", "b"]
        );
        // "a" is already the first ungrouped session; "x" is alone in its
        // group; unknown ids are no-ops.
        assert!(!store.reorder_session("a", -1));
        assert!(!store.reorder_session("x", 1));
        assert!(!store.reorder_session("nope", 1));
    }
}

#[cfg(test)]
mod log_path_tests {
    use super::*;

    #[test]
    fn windows_user_logs_are_outside_config() {
        let base = Path::new("profile").join("fengheshell").join("fengheshell");
        assert_eq!(
            user_log_dir_from_config(&base.join("config"), true),
            base.join("log").join("log")
        );
    }

    #[test]
    fn unix_user_log_path_is_unchanged() {
        let config = Path::new("home/.config/fengheshell");
        assert_eq!(user_log_dir_from_config(config, false), config.join("log"));
    }
}

/// Explicit profile selection must happen before logging resolves its paths.
/// CLI overrides the environment, then a managed installation's sidecar.
pub fn configure_profile(args: &mut Vec<String>) -> Result<()> {
    let mut selected = None;
    while let Some(index) = args.iter().position(|arg| arg == "--data-dir") {
        if selected.is_some() || index + 1 >= args.len() {
            anyhow::bail!("--data-dir requires exactly one absolute directory");
        }
        args.remove(index);
        selected = Some(PathBuf::from(args.remove(index)));
    }
    if selected.is_none() {
        selected = std::env::var_os("FENGHESHELL_DATA_DIR").map(PathBuf::from);
    }
    if selected.is_none() {
        let exe = std::env::current_exe()?;
        let marker = exe
            .parent()
            .context("executable has no parent")?
            .join("data-dir.txt");
        match fs::read_to_string(&marker) {
            Ok(path) => selected = Some(PathBuf::from(path.trim())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).context("cannot read profile sidecar"),
        }
    }
    if let Some(path) = selected {
        if !path.is_absolute() {
            anyhow::bail!("profile directory must be absolute");
        }
        fs::create_dir_all(&path).context("cannot create selected profile directory")?;
        let path = path
            .canonicalize()
            .context("cannot resolve selected profile")?;
        PINNED_DATA_DIR
            .set(path)
            .map_err(|_| anyhow::anyhow!("profile already selected"))?;
    }
    Ok(())
}

/// The OS releases this lock even after a crash. Keep the file on disk so
/// concurrent processes always lock the same inode/file object.
fn lock_config(path: &Path) -> Result<fs::File> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("json.lock"))?;
    fs2::FileExt::lock_exclusive(&file).context("cannot lock configuration")?;
    Ok(file)
}

fn read_config_snapshot(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(raw) => Ok(Some(raw)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).context("cannot read configuration revision"),
    }
}

#[cfg(test)]
mod profile_safety_tests {
    use super::*;

    #[test]
    fn stale_writer_cannot_erase_new_connections() {
        let dir = std::env::temp_dir().join(format!("ms-stale-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let mut current = ConfigStore {
            path: dir.join("sessions.json"),
            backup_dir: None,
            cache: ConfigFile::default(),
            key: [1; 32],
            disk_snapshot: std::cell::RefCell::new(None),
        };
        current.cache.sessions.push(Session::new_empty());
        current.save().unwrap();
        let stale = ConfigStore {
            path: current.path.clone(),
            backup_dir: None,
            cache: current.cache.clone(),
            key: current.key,
            disk_snapshot: std::cell::RefCell::new(current.disk_snapshot.borrow().clone()),
        };
        current.cache.sessions.push(Session::new_empty());
        current.save().unwrap();
        let newest = fs::read_to_string(&current.path).unwrap();
        assert!(stale
            .save()
            .unwrap_err()
            .to_string()
            .contains("another process"));
        assert_eq!(fs::read_to_string(&current.path).unwrap(), newest);
        current.save().unwrap();
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_or_invalid_key_is_never_replaced_for_encrypted_data() {
        let dir = std::env::temp_dir().join(format!("ms-key-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("sessions.json"),
            r#"{"password":"enc:v1:fixture"}"#,
        )
        .unwrap();
        assert!(ConfigStore::load_or_create_key(&dir).is_err());
        assert!(!dir.join("secret.key").exists());
        fs::write(dir.join("secret.key"), b"broken").unwrap();
        assert!(ConfigStore::load_or_create_key(&dir).is_err());
        assert_eq!(fs::read(dir.join("secret.key")).unwrap(), b"broken");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn explicit_empty_or_corrupt_profile_does_not_restore_unrelated_backup() {
        let dir = std::env::temp_dir().join(format!("ms-restore-{}", Uuid::new_v4()));
        let backup = dir.join("backup");
        fs::create_dir_all(&backup).unwrap();
        let cfg = ConfigFile {
            sessions: vec![Session::new_empty()],
            ..ConfigFile::default()
        };
        fs::write(
            backup.join("sessions.json"),
            serde_json::to_string(&cfg).unwrap(),
        )
        .unwrap();
        for raw in [r#"{"sessions":[]}"#, "{invalid"] {
            fs::write(dir.join("sessions.json"), raw).unwrap();
            restore_user_backup_if_needed(&dir, &backup);
            assert_eq!(fs::read_to_string(dir.join("sessions.json")).unwrap(), raw);
        }
        let _ = fs::remove_dir_all(dir);
    }
}
