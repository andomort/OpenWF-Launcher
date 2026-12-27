//! Idle startup cleanup for temporary scratch left behind by a crashed
//! launcher process. Only known scratch locations are touched. Valid caches,
//! installed builds, player data, backups, and mods are never swept.

use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

use crate::jobs::JobManager;
use crate::layout::LauncherLayout;
use crate::session_service::{AppPaths, SessionManager};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OrphanSweepReport {
    pub removed: usize,
    pub skipped_unsafe: usize,
}

fn is_safe_regular_directory(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            metadata.is_dir() && !crate::file_ops::is_forbidden_link_reparse(path, &metadata)
        }
        Err(_) => false,
    }
}

fn is_forbidden(path: &Path, metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_symlink() || crate::file_ops::is_forbidden_link_reparse(path, metadata)
}

fn tree_contains_forbidden(path: &Path) -> io::Result<bool> {
    let metadata = fs::symlink_metadata(path)?;
    if is_forbidden(path, &metadata) {
        return Ok(true);
    }
    if !metadata.is_dir() {
        return Ok(false);
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if tree_contains_forbidden(&entry.path())? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn remove_scratch_entry(path: &Path, report: &mut OrphanSweepReport) {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(_) => return,
    };
    if is_forbidden(path, &metadata) {
        report.skipped_unsafe += 1;
        return;
    }
    if metadata.is_dir() {
        match tree_contains_forbidden(path) {
            Ok(true) => {
                report.skipped_unsafe += 1;
                return;
            }
            Ok(false) => {}
            Err(_) => {
                report.skipped_unsafe += 1;
                return;
            }
        }
        if fs::remove_dir_all(path).is_ok() {
            report.removed += 1;
        }
    } else if metadata.file_type().is_file() {
        if fs::remove_file(path).is_ok() {
            report.removed += 1;
        }
    } else {
        report.skipped_unsafe += 1;
    }
}

fn sweep_children(parent: &Path, report: &mut OrphanSweepReport) {
    if !is_safe_regular_directory(parent) {
        return;
    }
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        remove_scratch_entry(&entry.path(), report);
    }
}

/// Remove known crash-leftover scratch. Every child is checked for
/// symlinks/reparse points before deletion, and empty `Launcher\work`
/// directories are removed afterwards.
pub fn sweep_idle_orphans(root: &Path) -> OrphanSweepReport {
    let mut report = OrphanSweepReport::default();
    let layout = LauncherLayout::new(root);
    if crate::paths::validate_root_path(root).is_err() {
        return report;
    }
    let launcher_dir_safe = match fs::symlink_metadata(layout.launcher_dir()) {
        Ok(metadata) => {
            metadata.file_type().is_dir()
                && !crate::file_ops::is_forbidden_link_reparse(&layout.launcher_dir(), &metadata)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return report,
        Err(_) => false,
    };
    if !launcher_dir_safe {
        return report;
    }
    match fs::symlink_metadata(layout.cache_dir()) {
        Ok(metadata) => {
            if !metadata.file_type().is_dir()
                || crate::file_ops::is_forbidden_link_reparse(&layout.cache_dir(), &metadata)
            {
                return report;
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return report,
    }
    sweep_children(&layout.generic_inspect_cache_dir(), &mut report);
    sweep_children(&layout.work_dir(), &mut report);
    let _ = layout.cleanup_empty_work();

    let fixes = layout.fixes_cache_dir();
    if is_safe_regular_directory(&fixes)
        && let Ok(entries) = fs::read_dir(&fixes)
    {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(".tools-mega-") && name.ends_with(".7z") {
                let path = entry.path();
                if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_file())
                {
                    remove_scratch_entry(&path, &mut report);
                }
            }
        }
    }
    let patches = layout.patches_dir();
    if is_safe_regular_directory(&patches)
        && let Ok(entries) = fs::read_dir(&patches)
    {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".mega.part") {
                let path = entry.path();
                if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_file())
                {
                    remove_scratch_entry(&path, &mut report);
                }
            }
        }
    }
    report
}

/// Run the sweep on a blocking worker only once at startup when the launcher
/// is configured and no job or game session is active.
pub async fn sweep_startup_orphans_if_idle(
    paths: &Arc<AppPaths>,
    jobs: &Arc<JobManager>,
    sessions: &Arc<SessionManager>,
) -> OrphanSweepReport {
    if paths.needs_setup() || jobs.has_active() || sessions.is_occupied().await {
        return OrphanSweepReport::default();
    }
    let Ok(_maintenance) = crate::update_service::MAINTENANCE_LOCK.try_lock() else {
        return OrphanSweepReport::default();
    };
    if paths.needs_setup() || jobs.has_active() || sessions.is_occupied().await {
        return OrphanSweepReport::default();
    }
    let root = paths.root();
    match tokio::task::spawn_blocking(move || sweep_idle_orphans(&root)).await {
        Ok(report) => report,
        Err(error) => {
            let detail = error.to_string();
            crate::launcher_log::record_process(
                "WARN",
                "startup.orphan_cleanup_failed",
                &[("error", detail.as_str())],
            );
            OrphanSweepReport::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{sweep_idle_orphans, sweep_startup_orphans_if_idle};
    use crate::jobs::JobManager;
    use crate::layout::LauncherLayout;
    use crate::session_service::{AppPaths, SessionManager};
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;
    use tempfile::tempdir;

    fn seed(root: &Path, relative: &str, bytes: &[u8]) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    #[cfg(windows)]
    fn make_junction(link: &Path, target: &Path) {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .status()
            .unwrap();
        assert!(status.success(), "create junction fixture");
    }

    #[test]
    fn idle_sweep_removes_only_known_scratch_and_preserves_valid_data() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        for scratch in [
            "Launcher/cache/generic-inspect/old-inspection/payload.bin",
            "Launcher/cache/fixes/.tools-mega-1234-9.7z",
            "Launcher/cache/patches/patch.7z.mega.part",
            "Launcher/work/runtime/old-runtime-staging/file",
            "Launcher/work/updater/old-updater-staging/file",
            "Launcher/work/installs/operation-123/staging/file",
        ] {
            seed(root, scratch, b"scratch");
        }
        for protected in [
            "Launcher/cache/bases/base-1/Warframe.x64.exe",
            "Launcher/cache/mango-work/chunk.bin",
            "Launcher/cache/patches/patch.7z",
            "Launcher/cache/patches/patch.7z.part",
            "Launcher/cache/patches/patch.7z.parts.json",
            "Launcher/cache/patches/keep.mega.part.other",
            "Launcher/cache/wim-cache/payload.wim",
            "Launcher/cache/fixes/keep.bin",
            "Launcher/cache/fixes/.tools-mega-keep.zip",
            "Games/44.1.4.1/Warframe.x64.exe",
            "OpenWF-Core/ServerData/database/collection.wt",
            "OpenWF-Core/ServerData/backups/player-data/snapshot/data/file",
            "Mods/items/mod-1/file.txt",
        ] {
            seed(root, protected, b"protected");
        }
        let report = sweep_idle_orphans(root);
        assert_eq!(report.removed, 6);
        assert_eq!(report.skipped_unsafe, 0);
        for scratch in [
            "Launcher/cache/generic-inspect/old-inspection",
            "Launcher/cache/fixes/.tools-mega-1234-9.7z",
            "Launcher/cache/patches/patch.7z.mega.part",
            "Launcher/work/runtime",
            "Launcher/work/updater",
            "Launcher/work/installs",
        ] {
            assert!(!root.join(scratch).exists(), "{scratch} should be removed");
        }
        for protected in [
            "Launcher/cache/bases/base-1/Warframe.x64.exe",
            "Launcher/cache/mango-work/chunk.bin",
            "Launcher/cache/patches/patch.7z",
            "Launcher/cache/patches/patch.7z.part",
            "Launcher/cache/patches/patch.7z.parts.json",
            "Launcher/cache/patches/keep.mega.part.other",
            "Launcher/cache/wim-cache/payload.wim",
            "Launcher/cache/fixes/keep.bin",
            "Launcher/cache/fixes/.tools-mega-keep.zip",
            "Games/44.1.4.1/Warframe.x64.exe",
            "OpenWF-Core/ServerData/database/collection.wt",
            "OpenWF-Core/ServerData/backups/player-data/snapshot/data/file",
            "Mods/items/mod-1/file.txt",
        ] {
            assert!(root.join(protected).is_file(), "{protected} must remain");
        }
        assert!(!root.join("Launcher/work").exists());
        assert!(!root.join("trash").exists());
    }

    #[cfg(windows)]
    #[test]
    fn idle_sweep_refuses_junctions_and_symlinks_without_following_them() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let layout = crate::layout::LauncherLayout::new(root);
        let protected = layout.cache_dir().join("bases").join("keep-base");
        fs::create_dir_all(&protected).unwrap();
        fs::write(protected.join("Warframe.x64.exe"), b"base").unwrap();
        let inspect = layout.generic_inspect_cache_dir();
        fs::create_dir_all(&inspect).unwrap();
        let junction = inspect.join("linked-scratch");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&protected)
            .status()
            .unwrap();
        assert!(status.success(), "create junction fixture");
        let report = sweep_idle_orphans(root);
        assert_eq!(report.removed, 0);
        assert_eq!(report.skipped_unsafe, 1);
        assert!(junction.exists());
        assert_eq!(
            fs::read(protected.join("Warframe.x64.exe")).unwrap(),
            b"base"
        );
    }

    #[tokio::test]
    async fn startup_sweep_skips_active_jobs_and_unconfigured_roots() {
        let temp = tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let scratch = root.join("Launcher/work/installs/old-job/staging/file");
        fs::create_dir_all(scratch.parent().unwrap()).unwrap();
        fs::write(&scratch, b"scratch").unwrap();

        let unconfigured = Arc::new(AppPaths::new(root.clone(), true));
        let jobs = Arc::new(JobManager::new());
        let sessions = Arc::new(SessionManager::new());
        assert_eq!(
            sweep_startup_orphans_if_idle(&unconfigured, &jobs, &sessions)
                .await
                .removed,
            0
        );
        assert!(scratch.is_file());

        let configured = Arc::new(AppPaths::new(root.clone(), false));
        let active_job = jobs.create("install", "44.1.4.1");
        assert_eq!(
            sweep_startup_orphans_if_idle(&configured, &jobs, &sessions)
                .await
                .removed,
            0
        );
        assert!(scratch.is_file());
        active_job.succeed(serde_json::Value::Null, "done");
        let report = sweep_startup_orphans_if_idle(&configured, &jobs, &sessions).await;
        assert_eq!(report.removed, 1);
        assert!(!scratch.exists());
    }

    #[cfg(windows)]
    #[test]
    fn idle_sweep_rejects_intermediate_ancestor_and_launcher_reparse_points() {
        let temp = tempdir().unwrap();

        let real_parent = temp.path().join("real-parent");
        let rooted = real_parent.join("launcher-root");
        seed(&rooted, "Launcher/work/runtime/old/file", b"work");
        seed(&rooted, "Launcher/cache/generic-inspect/old/file", b"cache");
        let linked_parent = temp.path().join("linked-parent");
        make_junction(&linked_parent, &real_parent);
        let report = sweep_idle_orphans(&linked_parent.join("launcher-root"));
        assert_eq!(report.removed, 0);
        assert!(rooted.join("Launcher/work/runtime/old/file").is_file());
        assert!(
            rooted
                .join("Launcher/cache/generic-inspect/old/file")
                .is_file()
        );
        fs::remove_dir(&linked_parent).unwrap();

        let cache_root = temp.path().join("cache-root");
        let cache_layout = LauncherLayout::new(&cache_root);
        seed(&cache_root, "Launcher/work/runtime/old/file", b"work");
        let outside_cache = temp.path().join("outside-cache");
        fs::create_dir_all(outside_cache.join("generic-inspect").join("victim")).unwrap();
        fs::write(outside_cache.join("generic-inspect/victim/file"), b"victim").unwrap();
        fs::create_dir_all(outside_cache.join("patches")).unwrap();
        fs::write(outside_cache.join("patches/patch.7z.mega.part"), b"victim").unwrap();
        fs::create_dir_all(cache_layout.launcher_dir()).unwrap();
        let cache_link = cache_layout.cache_dir();
        make_junction(&cache_link, &outside_cache);
        let report = sweep_idle_orphans(&cache_root);
        assert_eq!(report.removed, 0);
        assert!(outside_cache.join("generic-inspect/victim/file").is_file());
        assert!(outside_cache.join("patches/patch.7z.mega.part").is_file());
        assert!(
            cache_root.join("Launcher/work/runtime/old/file").is_file(),
            "cache validation must happen before work is swept"
        );
        fs::remove_dir(&cache_link).unwrap();

        let launcher_root = temp.path().join("launcher-root");
        let outside_launcher = temp.path().join("outside-launcher");
        fs::create_dir_all(outside_launcher.join("cache/generic-inspect/victim")).unwrap();
        fs::write(
            outside_launcher.join("cache/generic-inspect/victim/file"),
            b"victim",
        )
        .unwrap();
        fs::create_dir_all(outside_launcher.join("work/runtime/old")).unwrap();
        fs::write(outside_launcher.join("work/runtime/old/file"), b"work").unwrap();
        fs::create_dir_all(&launcher_root).unwrap();
        let launcher_link = LauncherLayout::new(&launcher_root).launcher_dir();
        make_junction(&launcher_link, &outside_launcher);
        let report = sweep_idle_orphans(&launcher_root);
        assert_eq!(report.removed, 0);
        assert!(
            outside_launcher
                .join("cache/generic-inspect/victim/file")
                .is_file()
        );
        assert!(outside_launcher.join("work/runtime/old/file").is_file());
        fs::remove_dir(&launcher_link).unwrap();
    }
}
