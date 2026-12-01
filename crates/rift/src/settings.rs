//! JSON-persisted app settings: playback volume, Discord Rich Presence,
//! crossfade overlap, and update notifications.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::util::DurableWriter;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Playback volume in 0.0..=1.0.
    pub volume: f32,
    /// Whether to advertise the current track as a Discord Rich Presence.
    pub discord_rpc: bool,
    /// Crossfade overlap between tracks, in seconds. 0 disables it (hard cut).
    #[serde(default)]
    pub crossfade: f32,
    /// Whether to check for a newer release on launch and notify the user.
    #[serde(default = "default_true")]
    pub update_notifications: bool,
}

fn default_true() -> bool {
    true
}

/// Largest crossfade overlap the UI offers and the backend accepts.
pub const MAX_CROSSFADE: f32 = 12.0;

/// Clamp a numeric setting into `0.0..=max`, mapping NaN to the low end.
///
/// `f32::clamp` propagates NaN, and a NaN would be written to `settings.json` as
/// JSON `null` (that is how `serde_json` represents non-finite floats), which
/// cannot be read back as a number: the next launch would fail to parse the
/// whole file, move it aside as `settings.json.bad` and silently reset every
/// other setting too. NaN is meaningless for both numeric settings, so the low
/// end — muted volume, crossfade disabled — is the safe, non-destructive answer.
fn clamp_setting(value: f32, max: f32) -> f32 {
    if value.is_nan() {
        0.0
    } else {
        value.clamp(0.0, max)
    }
}

/// Whether the app was launched in preview mode (a dev build with
/// `RIFT_PREVIEW=1`): the UI renders placeholder data and settings run as
/// in-memory defaults that are never written to disk. Always false in
/// release builds so the mode can't ship.
pub fn preview_mode() -> bool {
    cfg!(debug_assertions) && std::env::var("RIFT_PREVIEW").is_ok_and(|v| !v.is_empty() && v != "0")
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            volume: 1.0,
            discord_rpc: true,
            crossfade: 0.0,
            update_notifications: true,
        }
    }
}

/// The fields of `settings.json` this version reads.
const SETTINGS_FIELDS: [&str; 4] = ["volume", "discord_rpc", "crossfade", "update_notifications"];

pub struct SettingsStore {
    path: PathBuf,
    pub data: Settings,
    /// Fields of `settings.json` this version does not know (a newer version's
    /// settings, or a retired key such as `yt_dlp_path`); every save writes
    /// them back instead of dropping them.
    unknown: crate::util::UnknownFields,
    /// Preview mode: settings live in memory only; nothing touches disk, and
    /// the user's real settings.json is neither read nor overwritten.
    ephemeral: bool,
    /// Set when `settings.json` existed but could not be read **and** could not
    /// be moved aside: writing the in-memory defaults would destroy the user's
    /// only copy, so [`save`](Self::save) refuses to write for this session.
    read_only: bool,
    /// The startup toast for a load that could not read the file, held until the
    /// backend's event bus exists — this store is constructed before it.
    load_warning: Option<String>,
    /// The backend's durable writer. Every save is queued to it, so the UI-thread
    /// setters below (slider release, toggles) return without waiting for disk.
    writer: Arc<DurableWriter>,
}

impl SettingsStore {
    /// Load settings at startup. Synchronous on purpose: the backend needs the
    /// persisted volume/discord/crossfade before it starts any threads.
    pub fn load(dir: &Path, writer: &Arc<DurableWriter>) -> Self {
        let path = dir.join("settings.json");
        if preview_mode() {
            warn!("preview mode: settings run in memory only and will not be saved");
            return Self {
                path,
                data: Settings::default(),
                unknown: crate::util::UnknownFields::new(),
                ephemeral: true,
                read_only: false,
                load_warning: None,
                writer: Arc::clone(writer),
            };
        }
        let (mut data, status) = crate::util::load_json_with_status::<Settings>(&path);
        // Only a document that loaded has anything worth carrying: after a
        // quarantine the file is gone, and a file that could not be read at all
        // is never written to.
        let unknown = if matches!(status, crate::util::LoadStatus::Loaded) {
            std::fs::read(&path)
                .map(|bytes| crate::util::unknown_fields(&bytes, &SETTINGS_FIELDS))
                .unwrap_or_default()
        } else {
            crate::util::UnknownFields::new()
        };
        let read_only = !status.may_overwrite();
        let load_warning = status.warning(&path);
        // A hand-edited settings.json can carry out-of-range values; clamp here
        // so the volume slider and crossfade logic see sane bounds every launch.
        data.volume = clamp_setting(data.volume, 1.0);
        data.crossfade = clamp_setting(data.crossfade, MAX_CROSSFADE);
        Self {
            path,
            data,
            unknown,
            ephemeral: false,
            read_only,
            load_warning,
            writer: Arc::clone(writer),
        }
    }

    /// Queue the current settings to be written to disk.
    ///
    /// Non-blocking: the setter that triggered it normally runs on the UI thread,
    /// and the durable writer serializes + atomically writes the snapshot in
    /// queue order. `DurableWriter::flush` is the barrier tests use; the backend
    /// flushes on shutdown so the last change survives a quit.
    ///
    /// Refuses to write when the load could neither read nor preserve
    /// `settings.json`: the defaults in memory are not the user's settings, and
    /// saving them would overwrite the one copy that is still on disk.
    fn save(&self) {
        if self.ephemeral || self.read_only {
            return;
        }
        self.writer.write(
            self.path.clone(),
            "settings",
            (self.data.clone(), self.unknown.clone()),
            |(data, unknown)| crate::util::to_json_keeping_unknown(data, unknown),
        );
    }

    /// The warning for a load that could not read `settings.json`, or `None`
    /// when the load was clean.
    ///
    /// The backend emits this once its event bus exists; it is empty here
    /// because loading runs during construction, before the bus.
    pub(crate) fn load_warning(&self) -> Option<&str> {
        self.load_warning.as_deref()
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.data.volume = clamp_setting(volume, 1.0);
        self.save();
    }

    pub fn set_discord_rpc(&mut self, on: bool) {
        self.data.discord_rpc = on;
        self.save();
    }

    /// Persist the crossfade overlap, returning the clamped value actually stored.
    pub fn set_crossfade(&mut self, secs: f32) -> f32 {
        self.data.crossfade = clamp_setting(secs, MAX_CROSSFADE);
        self.save();
        self.data.crossfade
    }

    pub fn set_update_notifications(&mut self, on: bool) {
        self.data.update_notifications = on;
        self.save();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::testing::TempDir;

    /// A store plus the durable writer it saves through.
    ///
    /// Tests hold the writer so they can `flush()` — the deterministic barrier —
    /// rather than sleeping and hoping the background write finished.
    fn temp_store(dir: &TempDir) -> (SettingsStore, Arc<DurableWriter>) {
        let writer = Arc::new(DurableWriter::spawn());
        (SettingsStore::load(dir.path(), &writer), writer)
    }

    /// A first launch: no file, in-memory defaults, and the first change writes
    /// the file. Missing is not an error.
    #[test]
    fn a_missing_settings_file_loads_defaults_and_stays_writable() {
        let dir = TempDir::new("settings-missing");
        let (mut store, writer) = temp_store(&dir);
        assert_eq!(store.data.volume, 1.0);
        assert!(!dir.join("settings.json").exists());

        store.set_volume(0.5);
        assert!(writer.flush(), "the save must reach disk");
        assert!(dir.join("settings.json").is_file());
        let restored = SettingsStore::load(dir.path(), &writer).data;
        assert!((restored.volume - 0.5).abs() < 1e-6);
    }

    /// A readable-but-corrupt file keeps its historical path: quarantine it,
    /// start from defaults, and let the next change write a fresh file.
    #[test]
    fn a_corrupt_settings_file_is_quarantined_and_stays_writable() {
        let dir = TempDir::new("settings-corrupt");
        let path = dir.join("settings.json");
        std::fs::write(&path, b"{ not json").expect("seed corrupt file");

        let (mut store, writer) = temp_store(&dir);
        store.set_volume(0.25);
        assert!(writer.flush(), "the fresh settings must be written");

        assert_eq!(
            std::fs::read(path.with_extension("json.bad")).expect("the corrupt original"),
            b"{ not json"
        );
        let restored = SettingsStore::load(dir.path(), &writer).data;
        assert!((restored.volume - 0.25).abs() < 1e-6, "writable as before");
    }

    /// The bug: an existing-but-unreadable file is not "no file". When even the
    /// quarantine rename fails, the store is read-only and a change + save must
    /// leave the original bytes untouched.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_settings_file_that_cannot_be_quarantined_is_never_overwritten() {
        let dir = TempDir::new("settings-unreadable");
        if crate::util::testing::running_as_root(&dir) {
            return; // permission bits do not stop root
        }
        let path = dir.join("settings.json");
        let stored = Settings {
            volume: 0.25,
            ..Settings::default()
        };
        crate::util::save_json(&path, &stored, "settings");
        let original = std::fs::read(&path).expect("seed bytes");

        let guard = crate::util::testing::UnreadableFile::apply(dir.path(), &path);
        guard.lock_parent_dir();

        let (mut store, writer) = temp_store(&dir);
        assert!(
            store.read_only,
            "the load must put the store in read-only mode"
        );
        assert!(
            store
                .load_warning()
                .is_some_and(|w| w.contains("changes will not be saved")),
            "the backend needs a startup warning: {:?}",
            store.load_warning()
        );
        store.set_volume(0.75);
        assert!(
            writer.flush(),
            "nothing is queued, so this drains instantly"
        );

        guard.make_file_readable();
        assert_eq!(
            std::fs::read(&path).expect("the original must still be there"),
            original,
            "an unreadable settings file that could not be quarantined must not be overwritten"
        );
        assert!(
            !path.with_extension("json.bad").exists(),
            "the failed quarantine must not leave a bogus backup"
        );
        // And the stored value is still the one the file held, not the default.
        let restored = SettingsStore::load(dir.path(), &writer).data;
        assert!((restored.volume - 0.25).abs() < 1e-6);
    }

    #[test]
    fn volume_survives_a_reload() {
        let dir = TempDir::new("settings-volume");

        // A fresh store defaults to full volume.
        let (store, writer) = temp_store(&dir);
        assert_eq!(store.data.volume, 1.0);
        drop(store);

        // Saving and reloading round-trips the value (as a relaunch would).
        let mut store = SettingsStore::load(dir.path(), &writer);
        store.set_volume(0.42);
        assert!(
            writer.flush(),
            "the volume save must reach disk before the reload"
        );
        let restored = SettingsStore::load(dir.path(), &writer).data.volume;
        assert!((restored - 0.42).abs() < 1e-6, "got {restored}");
    }

    #[test]
    fn out_of_range_values_are_clamped_on_load() {
        let dir = TempDir::new("settings-clamp");
        std::fs::write(
            dir.join("settings.json"),
            r#"{"volume": 5.0, "crossfade": 999.0}"#,
        )
        .unwrap();

        let s = temp_store(&dir).0.data;
        assert_eq!(s.volume, 1.0);
        assert_eq!(s.crossfade, MAX_CROSSFADE);
    }

    /// The UI-thread contract: a slider release or toggle queues a save and
    /// returns. Several rapid changes are several queued snapshots, applied FIFO,
    /// so the *last* change is what a relaunch reads — not an intermediate one.
    #[test]
    fn rapid_settings_changes_are_written_in_order_and_the_last_one_wins() {
        let dir = TempDir::new("settings-rapid-writes");
        let (mut store, writer) = temp_store(&dir);

        store.set_volume(0.25);
        store.set_volume(0.75);
        store.set_crossfade(3.5);
        store.set_discord_rpc(false);

        assert!(writer.flush(), "every queued save must be drained");
        let restored = SettingsStore::load(dir.path(), &writer).data;
        assert!(
            (restored.volume - 0.75).abs() < 1e-6,
            "the last volume must win, got {}",
            restored.volume
        );
        assert!((restored.crossfade - 3.5).abs() < 1e-6);
        assert!(!restored.discord_rpc, "the last toggle must win");
    }

    /// A NaN volume/crossfade must be sanitized, not stored: `serde_json` would
    /// write it as `null`, which fails to deserialize as a number on the next
    /// launch — the whole settings file is then moved aside and every setting
    /// resets. Reachable through the public `save_volume`/`set_crossfade` API.
    #[test]
    fn a_nan_setting_cannot_poison_the_settings_file() {
        let dir = TempDir::new("settings-nan");
        let (mut store, writer) = temp_store(&dir);

        store.set_volume(f32::NAN);
        assert_eq!(store.data.volume, 0.0, "NaN volume mutes");
        assert_eq!(store.set_crossfade(f32::NAN), 0.0, "NaN crossfade disables");

        assert!(writer.flush(), "the sanitized values must reach disk");
        let restored = SettingsStore::load(dir.path(), &writer).data;
        assert_eq!(restored.volume, 0.0);
        assert_eq!(restored.crossfade, 0.0);
        assert!(
            !dir.join("settings.json.bad").exists(),
            "a valid file must not be moved aside as corrupt"
        );
    }

    /// Phase 5 removed the external downloader, and with it the persisted
    /// binary-path setting. An old install's `settings.json` still carries that
    /// key: `Settings` is `#[serde(default)]` and does not deny unknown fields,
    /// so the key must simply be ignored — the load must not fail, be treated as
    /// corruption, or reset the settings that still exist.
    #[test]
    fn a_legacy_settings_file_with_a_removed_yt_dlp_path_still_loads() {
        let dir = TempDir::new("settings-legacy");
        std::fs::write(
            dir.join("settings.json"),
            r#"{
                "volume": 0.5,
                "discord_rpc": false,
                "crossfade": 2.5,
                "yt_dlp_path": "C:\\tools\\yt-dlp.exe",
                "update_notifications": false
            }"#,
        )
        .unwrap();

        let s = temp_store(&dir).0.data;
        assert!((s.volume - 0.5).abs() < 1e-6, "got {}", s.volume);
        assert!(!s.discord_rpc);
        assert!((s.crossfade - 2.5).abs() < 1e-6, "got {}", s.crossfade);
        assert!(!s.update_notifications);
        assert!(
            !dir.join("settings.json.bad").exists(),
            "an unknown legacy key must not make the file look corrupt"
        );
    }

    /// A setting this version does not know — one a newer version added — is
    /// still in the file after this version changes a setting and saves.
    /// Before, any save (releasing the volume slider is enough) rewrote the
    /// file from the four fields this version knows and dropped the rest.
    #[test]
    fn settings_from_a_newer_version_survive_a_save() {
        let dir = TempDir::new("settings-unknown-fields");
        std::fs::write(
            dir.join("settings.json"),
            r#"{
                "volume": 0.5,
                "discord_rpc": true,
                "crossfade": 0.0,
                "update_notifications": true,
                "equalizer": {"preset": "flat", "bands": [0, 0, 0]},
                "language": "fr"
            }"#,
        )
        .unwrap();

        let (mut store, writer) = temp_store(&dir);
        store.set_volume(0.25);
        assert!(writer.flush(), "the save must reach disk");

        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("settings.json")).unwrap())
                .expect("valid JSON");
        assert_eq!(on_disk["equalizer"]["preset"], "flat");
        assert_eq!(on_disk["language"], "fr");
        assert_eq!(on_disk["volume"], 0.25, "and the change itself is saved");

        // The rewritten file loads cleanly: no duplicated key, no quarantine.
        let reloaded = temp_store(&dir).0;
        assert!((reloaded.data.volume - 0.25).abs() < 1e-6);
        assert!(reloaded.load_warning().is_none());
        assert!(!dir.join("settings.json.bad").exists());
    }

    /// A file without unknown fields is written exactly as it always was.
    #[test]
    fn a_settings_file_without_unknown_fields_is_written_as_before() {
        let dir = TempDir::new("settings-plain-format");
        let (mut store, writer) = temp_store(&dir);
        store.set_volume(0.75);
        assert!(writer.flush());
        assert_eq!(
            std::fs::read(dir.join("settings.json")).unwrap(),
            serde_json::to_vec_pretty(&store.data).unwrap()
        );
    }
}
