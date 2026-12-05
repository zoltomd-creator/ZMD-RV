//! Save profiles: isolated `XGameSave` directories per named profile, with
//! `"Default"` permanently backed by the existing `<data>/<TitleId>/saves`
//! directory so current players' saves are never moved, migrated, or altered.
//!
//! Custom profiles live under `<data>/<TitleId>/save-profiles/<Name>/` and
//! keep the exact same inner `0009000000000001/<scid>` layout as `saves/`,
//! making profile duplication a lossless folder copy.

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::modules::xuser;
use crate::runtime::Title;

/// Display name of the built-in default profile (backed by `<title>/saves`).
pub const DEFAULT_NAME: &str = "Default";

/// Default Xbox gamertag shown in-game for the `"Default"` profile.
pub const DEFAULT_GAMERTAG: &str = "Player";

/// Folder under `<data>/<TitleId>/` holding custom save profiles.
pub const PROFILES_SUBDIR: &str = "save-profiles";

/// Maximum allowed profile name length (fits cleanly on GTA VI's title bar).
pub const MAX_NAME_LEN: usize = 24;

/// Metadata for a save profile on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileInfo {
    /// Profile name (`"Default"` or custom folder name).
    pub name: String,
    /// In-game gamertag (`"Player"` for Default, or `name` for custom profiles).
    pub gamertag: String,
    /// True for the built-in `"Default"` profile.
    pub is_default: bool,
    /// Root saves directory passed to `xgamesave`.
    pub saves_dir: PathBuf,
    /// Total bytes of save files in `saves_dir`.
    pub bytes: u64,
    /// Number of save files in `saves_dir`.
    pub files: usize,
    /// Latest file modification timestamp (Unix epoch seconds), if any files exist.
    pub modified_secs: Option<u64>,
}

/// True when `name` refers to the built-in `"Default"` profile (empty or `"Default"`).
pub fn is_default_name(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.is_empty() || trimmed.eq_ignore_ascii_case(DEFAULT_NAME)
}

/// Canonical display name (`"Default"` when empty/default, otherwise trimmed).
pub fn display_name(name: &str) -> String {
    if is_default_name(name) {
        DEFAULT_NAME.to_owned()
    } else {
        name.trim().to_owned()
    }
}

/// Gamertag reported to the title via `XUserGetGamertag` for `name`.
pub fn gamertag_for(name: &str) -> String {
    if is_default_name(name) {
        DEFAULT_GAMERTAG.to_owned()
    } else {
        name.trim().to_owned()
    }
}

/// Deterministic XUID for `name`: the legacy `xuser::XUID` (`0x0009000000000001`)
/// for `"Default"`, and a distinct deterministic offline XUID for each custom
/// profile so `XUserGetId` / `XUserCompare` distinguish accounts when switching
/// via the in-game Account Picker.
pub fn xuid_for(name: &str) -> u64 {
    if is_default_name(name) {
        return xuser::XUID;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.trim().to_ascii_lowercase().bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let low = (hash & 0x0000_ffff_ffff_ffff).max(2);
    0x0009_0000_0000_0000 | low
}

/// Validates and trims a new custom profile name.
pub fn validate_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("Profile name cannot be empty.".to_owned());
    }
    if name.len() > MAX_NAME_LEN {
        return Err(format!("Profile name must be at most {MAX_NAME_LEN} characters."));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_'))
    {
        return Err("Use only letters, numbers, spaces, hyphens (-), or underscores (_).".to_owned());
    }
    if name.eq_ignore_ascii_case(DEFAULT_NAME) || name.eq_ignore_ascii_case(DEFAULT_GAMERTAG) {
        return Err(format!("\"{name}\" is reserved for the default profile."));
    }
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
        "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.iter().any(|r| name.eq_ignore_ascii_case(r)) {
        return Err(format!("\"{name}\" is a reserved Windows name."));
    }
    Ok(name.to_owned())
}

/// Root data folder for a specific Xbox TitleId (`<data_dir>/<TitleId:08X>`).
pub fn title_data_dir(data_dir: &Path, title_id: u32) -> PathBuf {
    data_dir.join(format!("{title_id:08X}"))
}

/// Resolves the title's data folder (`<data_dir>/<TitleId:08X>`) from the game
/// executable's adjacent `MicrosoftGame.config`, falling back to scanning
/// `data_dir` for an existing 8-hex-character title directory.
pub fn resolve_title_data_dir(data_dir: &Path, game_exe: Option<&Path>) -> Option<PathBuf> {
    if let Some(exe) = game_exe
        && let Some(dir) = exe.parent()
        && let Ok(manifest) = std::fs::read_to_string(dir.join("MicrosoftGame.config"))
    {
        let title = Title::from_manifest(&manifest);
        if title.id != 0 {
            return Some(title_data_dir(data_dir, title.id));
        }
    }
    let entries = std::fs::read_dir(data_dir).ok()?;
    let mut fallback = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.len() != 8 || !name.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        if path.join("saves").is_dir() || path.join(PROFILES_SUBDIR).is_dir() {
            return Some(path);
        }
        if fallback.is_none() && path.join("storage").is_dir() {
            fallback = Some(path);
        }
    }
    fallback
}

/// Returns the root saves folder for `profile` under `title_data_dir`.
///
/// `"Default"` (or empty, or invalid) always maps directly to
/// `<title_data_dir>/saves`, keeping legacy saves untouched.
pub fn saves_dir_for(title_data_dir: &Path, profile: &str) -> PathBuf {
    if is_default_name(profile) {
        return title_data_dir.join("saves");
    }
    match validate_name(profile) {
        Ok(clean) => title_data_dir.join(PROFILES_SUBDIR).join(clean),
        Err(_) => title_data_dir.join("saves"),
    }
}

/// Lists all save profiles under `title_data_dir`, with `"Default"` always
/// first followed by custom profiles sorted case-insensitively.
pub fn list(title_data_dir: &Path) -> Vec<ProfileInfo> {
    let mut out = vec![inspect(DEFAULT_NAME, true, title_data_dir.join("saves"))];
    let profiles_root = title_data_dir.join(PROFILES_SUBDIR);
    if let Ok(entries) = std::fs::read_dir(&profiles_root) {
        let mut custom = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
                continue;
            };
            if validate_name(&name).is_err() {
                continue;
            }
            custom.push(inspect(&name, false, path));
        }
        custom.sort_by_key(|p| p.name.to_ascii_lowercase());
        out.extend(custom);
    }
    out
}

/// Creates a new custom save profile under `title_data_dir`.
///
/// When `copy_from` is `Some(src)`, all files inside `src`'s saves directory
/// are copied into the new profile (leaving `src` completely untouched).
pub fn create(
    title_data_dir: &Path,
    raw_name: &str,
    copy_from: Option<&str>,
) -> Result<ProfileInfo, String> {
    let name = validate_name(raw_name)?;
    let existing = list(title_data_dir);
    if existing.iter().any(|p| p.name.eq_ignore_ascii_case(&name)) {
        return Err(format!("A profile named \"{name}\" already exists."));
    }
    let dst = title_data_dir.join(PROFILES_SUBDIR).join(&name);
    std::fs::create_dir_all(&dst)
        .map_err(|e| format!("Could not create profile folder {}: {e}", dst.display()))?;
    if let Some(src_name) = copy_from {
        let src = saves_dir_for(title_data_dir, src_name);
        if src.is_dir()
            && let Err(e) = copy_dir_recursive(&src, &dst)
        {
            let _ = std::fs::remove_dir_all(&dst);
            return Err(format!("Could not copy saves from \"{src_name}\": {e}"));
        }
    }
    Ok(inspect(&name, false, dst))
}

/// Renames an existing custom save profile without losing its saves.
/// Refuses to rename `"Default"`.
pub fn rename(
    title_data_dir: &Path,
    old_name: &str,
    new_raw_name: &str,
) -> Result<ProfileInfo, String> {
    if is_default_name(old_name) {
        return Err("The Default profile cannot be renamed.".to_owned());
    }
    let old_clean = validate_name(old_name)?;
    let new_clean = validate_name(new_raw_name)?;

    let existing = list(title_data_dir);
    let Some(current) = existing
        .iter()
        .find(|p| !p.is_default && p.name.eq_ignore_ascii_case(&old_clean))
    else {
        return Err(format!("Profile \"{old_clean}\" does not exist."));
    };

    let profiles_root = title_data_dir.join(PROFILES_SUBDIR);
    let src = profiles_root.join(&current.name);
    let dst = profiles_root.join(&new_clean);

    if current.name == new_clean {
        return Ok(inspect(&new_clean, false, src));
    }

    if current.name.eq_ignore_ascii_case(&new_clean) {
        // Case-only rename on case-insensitive filesystems (NTFS): bounce through
        // a temporary sibling name so the directory casing updates cleanly.
        let stamp = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let tmp = profiles_root.join(format!(".rename-tmp-{}-{stamp}", std::process::id()));
        std::fs::rename(&src, &tmp)
            .map_err(|e| format!("Could not rename profile \"{}\": {e}", current.name))?;
        if let Err(e) = std::fs::rename(&tmp, &dst) {
            let _ = std::fs::rename(&tmp, &src);
            return Err(format!("Could not rename profile \"{}\" to \"{new_clean}\": {e}", current.name));
        }
        return Ok(inspect(&new_clean, false, dst));
    }

    if existing.iter().any(|p| p.name.eq_ignore_ascii_case(&new_clean)) {
        return Err(format!("A profile named \"{new_clean}\" already exists."));
    }

    std::fs::rename(&src, &dst)
        .map_err(|e| format!("Could not rename profile \"{}\" to \"{new_clean}\": {e}", current.name))?;
    Ok(inspect(&new_clean, false, dst))
}

/// Deletes a custom save profile. Refuses to delete `"Default"`.
pub fn delete(title_data_dir: &Path, name: &str) -> Result<(), String> {
    if is_default_name(name) {
        return Err("The Default profile cannot be deleted.".to_owned());
    }
    let clean = validate_name(name)?;
    let dir = title_data_dir.join(PROFILES_SUBDIR).join(&clean);
    if !dir.is_dir() {
        return Err(format!("Profile \"{clean}\" does not exist."));
    }
    std::fs::remove_dir_all(&dir)
        .map_err(|e| format!("Could not delete profile \"{clean}\": {e}"))
}

/// Human-friendly byte size for save data display.
pub fn format_size(bytes: u64) -> String {
    if bytes == 0 {
        return "Empty".to_owned();
    }
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MIB {
        format!("{:.0} KB", bytes as f64 / KIB)
    } else {
        format!("{:.1} MB", bytes as f64 / MIB)
    }
}

/// Persists the active profile name back to `%LOCALAPPDATA%\revictory\launcher.txt`
/// so profile switches made in-game via the Account Picker stay synced with the
/// launcher on the next launch.
pub fn persist_active_to_launcher(name: &str) {
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        return;
    };
    let path = PathBuf::from(local).join("revictory").join("launcher.txt");
    let value = if is_default_name(name) { "" } else { name.trim() };
    let old = std::fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<String> = old
        .lines()
        .filter(|l| l.split_once('=').is_none_or(|(k, _)| k.trim() != "save_profile"))
        .map(str::to_owned)
        .collect();
    lines.push(format!("save_profile={value}"));
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, lines.join("\n") + "\n");
}

fn inspect(name: &str, is_default: bool, saves_dir: PathBuf) -> ProfileInfo {
    let (bytes, files, modified_secs) = scan_dir(&saves_dir);
    ProfileInfo {
        name: name.to_owned(),
        gamertag: gamertag_for(name),
        is_default,
        saves_dir,
        bytes,
        files,
        modified_secs,
    }
}

fn scan_dir(dir: &Path) -> (u64, usize, Option<u64>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0, None);
    };
    let mut bytes = 0u64;
    let mut files = 0usize;
    let mut latest: Option<u64> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            let (b, f, m) = scan_dir(&path);
            bytes = bytes.saturating_add(b);
            files += f;
            latest = match (latest, m) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
        } else if meta.is_file() {
            bytes = bytes.saturating_add(meta.len());
            files += 1;
            if let Ok(m) = meta.modified()
                && let Ok(dur) = m.duration_since(UNIX_EPOCH)
            {
                let secs = dur.as_secs();
                latest = Some(latest.map_or(secs, |prev| prev.max(secs)));
            }
        }
    }
    (bytes, files, latest)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if ty.is_file() {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_profile_maps_directly_to_legacy_saves_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let title_dir = tmp.path().join("7952987A");
        let legacy_file = title_dir.join("saves/0009000000000001/scid/slot1/save.dat");
        std::fs::create_dir_all(legacy_file.parent().unwrap()).unwrap();
        std::fs::write(&legacy_file, b"existing-save-data").unwrap();

        assert_eq!(saves_dir_for(&title_dir, ""), title_dir.join("saves"));
        assert_eq!(saves_dir_for(&title_dir, "Default"), title_dir.join("saves"));
        assert_eq!(saves_dir_for(&title_dir, "default"), title_dir.join("saves"));

        let listed = list(&title_dir);
        assert_eq!(listed.len(), 1);
        assert!(listed[0].is_default);
        assert_eq!(listed[0].name, "Default");
        assert_eq!(listed[0].gamertag, "Player");
        assert_eq!(listed[0].files, 1);
        assert_eq!(listed[0].bytes, 18);
        assert!(legacy_file.is_file());
    }

    #[test]
    fn create_duplicate_list_and_delete_profiles_without_touching_default() {
        let tmp = tempfile::tempdir().unwrap();
        let title_dir = tmp.path().join("7952987A");
        let legacy_file = title_dir.join("saves/0009000000000001/scid/slot1/save.dat");
        std::fs::create_dir_all(legacy_file.parent().unwrap()).unwrap();
        std::fs::write(&legacy_file, b"main-progress").unwrap();

        // Empty profile
        let testing = create(&title_dir, "Testing", None).unwrap();
        assert!(!testing.is_default);
        assert_eq!(testing.name, "Testing");
        assert_eq!(testing.gamertag, "Testing");
        assert_eq!(testing.files, 0);
        assert_eq!(testing.saves_dir, title_dir.join("save-profiles/Testing"));

        // Duplicated profile from Default
        let backup = create(&title_dir, "Story Copy", Some("Default")).unwrap();
        assert_eq!(backup.files, 1);
        assert_eq!(backup.bytes, 13);
        assert_eq!(
            std::fs::read(backup.saves_dir.join("0009000000000001/scid/slot1/save.dat")).unwrap(),
            b"main-progress"
        );

        // Case-insensitive duplicate rejected
        assert!(create(&title_dir, "testing", None).is_err());

        // Listed in order: Default first, then alphabetical
        let all = list(&title_dir);
        let names: Vec<&str> = all.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["Default", "Story Copy", "Testing"]);

        // Cannot delete Default
        assert!(delete(&title_dir, "Default").is_err());
        assert!(delete(&title_dir, "").is_err());

        // Delete custom profile leaves Default untouched
        delete(&title_dir, "Testing").unwrap();
        assert_eq!(std::fs::read(&legacy_file).unwrap(), b"main-progress");
        let remaining: Vec<String> = list(&title_dir).into_iter().map(|p| p.name).collect();
        assert_eq!(remaining, vec!["Default", "Story Copy"]);
    }

    #[test]
    fn rename_profile_preserves_saves_and_supports_case_only_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let title_dir = tmp.path().join("7952987A");
        let save_file = title_dir.join("saves/0009000000000001/scid/slot1/save.dat");
        std::fs::create_dir_all(save_file.parent().unwrap()).unwrap();
        std::fs::write(&save_file, b"story-data").unwrap();

        create(&title_dir, "testing", Some("Default")).unwrap();
        create(&title_dir, "Other", None).unwrap();

        // Cannot rename Default or collide with another profile
        assert!(rename(&title_dir, "Default", "Main").is_err());
        assert!(rename(&title_dir, "", "Main").is_err());
        assert!(rename(&title_dir, "testing", "other").is_err());
        assert!(rename(&title_dir, "testing", "Player").is_err());

        // Case-only rename updates casing and preserves save data
        let cased = rename(&title_dir, "testing", "Testing").unwrap();
        assert_eq!(cased.name, "Testing");
        assert_eq!(cased.files, 1);
        assert_eq!(
            std::fs::read(cased.saves_dir.join("0009000000000001/scid/slot1/save.dat")).unwrap(),
            b"story-data"
        );

        // Full rename moves folder cleanly and preserves save data
        let moved = rename(&title_dir, "Testing", "Main Playthrough").unwrap();
        assert_eq!(moved.name, "Main Playthrough");
        assert_eq!(moved.gamertag, "Main Playthrough");
        assert_eq!(moved.files, 1);
        assert_eq!(
            std::fs::read(moved.saves_dir.join("0009000000000001/scid/slot1/save.dat")).unwrap(),
            b"story-data"
        );
        let names: Vec<String> = list(&title_dir).into_iter().map(|p| p.name).collect();
        assert_eq!(names, vec!["Default", "Main Playthrough", "Other"]);
    }

    #[test]
    fn validates_names_and_generates_distinct_xuids() {
        assert!(validate_name("").is_err());
        assert!(validate_name("   ").is_err());
        assert!(validate_name("Default").is_err());
        assert!(validate_name("player").is_err());
        assert!(validate_name("../escape").is_err());
        assert!(validate_name("a/b").is_err());
        assert!(validate_name("CON").is_err());
        assert!(validate_name("1234567890123456789012345").is_err());
        assert_eq!(validate_name("  My Run_1-2  ").unwrap(), "My Run_1-2");

        assert_eq!(xuid_for(""), xuser::XUID);
        assert_eq!(xuid_for("Default"), xuser::XUID);
        let a = xuid_for("Testing");
        let b = xuid_for("Story");
        assert_ne!(a, xuser::XUID);
        assert_ne!(b, xuser::XUID);
        assert_ne!(a, b);
        assert_eq!(xuid_for("testing"), a);
    }

    #[test]
    fn resolves_title_data_dir_from_manifest_or_existing_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let game = tmp.path().join("game");
        std::fs::create_dir_all(&game).unwrap();
        std::fs::write(
            game.join("MicrosoftGame.config"),
            "<Game><TitleId>7952987A</TitleId></Game>",
        )
        .unwrap();
        let exe = game.join("game_scarlett_master.exe");
        assert_eq!(
            resolve_title_data_dir(&data, Some(&exe)),
            Some(data.join("7952987A"))
        );

        // Fallback scan when no game exe is provided
        std::fs::create_dir_all(data.join("7952987A/saves")).unwrap();
        assert_eq!(resolve_title_data_dir(&data, None), Some(data.join("7952987A")));
    }
}
