use std::fs;
use std::io::ErrorKind;

use super::gather::gather;
use crate::sync::{SaveTarget, root_whitelist};

#[derive(Debug)]
pub(crate) struct LocalSaves {
    pub mtime_ms: i64,
    pub empty: bool,
}

/// Check locations separately from file count. A not-yet-created save directory can
/// count as empty if its known game/runtime root or its immediate parent is readable.
pub(crate) fn probe_local(targets: &[SaveTarget]) -> Result<LocalSaves, String> {
    let mut absent = Vec::new();
    for target in targets {
        match fs::symlink_metadata(&target.local) {
            Ok(meta) if meta.is_dir() && !root_whitelist::is_link(&meta) => {}
            Ok(meta) if target.root_rules.is_none() && root_whitelist::is_link(&meta) => {
                let actual =
                    fs::metadata(&target.local).map_err(|error| unavailable(target, error))?;
                if !actual.is_dir() {
                    return Err(unavailable(target, "路径没有指向可用目录"));
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound && target.root_rules.is_none() => {
                confirm_absence(target)?;
                absent.push(target);
            }
            Ok(_) => return Err(unavailable(target, "路径不是普通目录")),
            Err(error) => return Err(unavailable(target, error)),
        }
    }
    let gathered = gather(targets)?;
    if let Some(target) = absent.first()
        && !gathered.entries.is_empty()
    {
        return Err(unavailable(target, "只有部分存档目录缺失"));
    }
    if let Some(target) = targets.iter().find(|target| {
        target.root_rules.is_none()
            && gathered.missing.contains(&target.key)
            && !absent.contains(target)
    }) {
        return Err(unavailable(target, "检查时目录已变化"));
    }
    let empty = gathered.entries.is_empty();
    if empty {
        for target in targets.iter().filter(|target| !absent.contains(target)) {
            root_whitelist::check_directory(&target.local)?;
            if target.root_rules.is_some() {
                let _ = fs::read_dir(&target.local)
                    .and_then(|mut entries| entries.next().transpose())
                    .map_err(|error| unavailable(target, error))?;
            }
        }
    }
    Ok(LocalSaves {
        mtime_ms: gathered
            .entries
            .iter()
            .map(|entry| entry.mtime_ms)
            .max()
            .unwrap_or(0)
            .max(0),
        empty,
    })
}

fn confirm_absence(target: &SaveTarget) -> Result<(), String> {
    let parent = target.local.parent().ok_or("存档目录没有父目录")?;
    let root = target.presence_root.as_deref().unwrap_or(parent);
    root_whitelist::check_directory(root)?;
    // 从可信根向下检查：中间路径如果是悬空链接，不能当成尚未创建的目录。
    let relative = target
        .local
        .strip_prefix(root)
        .map_err(|error| unavailable(target, error))?;
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(unavailable(target, "路径含有无法验证的组成部分"));
    }
    let mut directory = root.to_path_buf();
    for part in relative.components() {
        let entries = fs::read_dir(&directory).map_err(|error| unavailable(target, error))?;
        for entry in entries {
            entry.map_err(|error| unavailable(target, error))?;
        }
        directory.push(part.as_os_str());
        match fs::symlink_metadata(&directory) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Ok(meta) if meta.is_dir() && !root_whitelist::is_link(&meta) => {}
            Ok(_) => return Err(unavailable(target, "路径不是普通目录")),
            Err(error) => return Err(unavailable(target, error)),
        }
    }
    Err(unavailable(target, "检查时目录已变化"))
}

fn unavailable(target: &SaveTarget, detail: impl std::fmt::Display) -> String {
    format!(
        "无法确认存档目录「{}」({})：{detail}",
        target.configured,
        target.local.display()
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::config::RootSaveRule;
    use crate::sync::runner::testing::{FakeRclone, target};

    #[test]
    fn counts_regular_files_even_when_their_contents_are_empty() {
        let fake = FakeRclone::new("local-saves-count");
        let a = fake.dir.join("a");
        let b = fake.dir.join("b");
        fs::create_dir_all(a.join("nested")).unwrap();
        fs::create_dir(&b).unwrap();
        let targets = [target(&a, "a", "rel-a"), target(&b, "b", "rel-b")];
        assert!(probe_local(&targets).unwrap().empty);
        fs::write(a.join("nested/save.dat"), []).unwrap();
        assert!(!probe_local(&targets).unwrap().empty);
        fs::remove_dir(&b).unwrap();
        assert!(probe_local(&targets).unwrap_err().contains("部分"));
        fs::remove_file(a.join("nested/save.dat")).unwrap();
        assert!(probe_local(&targets).unwrap().empty);
        fs::remove_dir_all(&a).unwrap();
        assert!(probe_local(&targets).unwrap().empty);
        fs::write(&a, "unexpected file").unwrap();
        assert!(probe_local(&targets).is_err());
    }

    #[test]
    fn missing_parent_and_dangling_link_are_not_empty_directories() {
        let fake = FakeRclone::new("local-saves-unavailable");
        let unavailable = fake.dir.join("unavailable");
        let saves = unavailable.join("savedata");
        let targets = [target(&saves, "savedata", "rel-savedata")];
        assert!(probe_local(&targets).is_err());
        fs::create_dir(&unavailable).unwrap();
        std::os::unix::fs::symlink(fake.dir.join("unmounted"), &saves).unwrap();
        assert!(probe_local(&targets).is_err());
    }

    #[test]
    fn a_readable_runtime_root_can_confirm_a_nested_save_never_existed() {
        let fake = FakeRclone::new("local-saves-runtime");
        let root = fake.dir.join("prefix");
        fs::create_dir(&root).unwrap();
        let saves = root.join("drive_c/users/user/AppData/Local/Game/savedata");
        let mut target = target(&saves, "savedata", "win-savedata");
        target.presence_root = Some(root.clone());
        let targets = [target];
        assert!(probe_local(&targets).unwrap().empty);
        fs::remove_dir(root).unwrap();
        assert!(probe_local(&targets).is_err());
    }

    #[test]
    fn root_whitelist_examines_only_registered_saves() {
        let fake = FakeRclone::new("local-saves-whitelist");
        let root = fake.dir.join("game");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("game.exe"), b"program").unwrap();
        let mut target = target(&root, ".", "rel-save");
        target.root_rules = Some(vec![RootSaveRule::File {
            path: "save.dat".into(),
        }]);
        let targets = [target];
        assert!(probe_local(&targets).unwrap().empty);
        fs::write(root.join("save.dat"), []).unwrap();
        assert!(!probe_local(&targets).unwrap().empty);
        fs::remove_file(root.join("save.dat")).unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(probe_local(&targets).is_err());
    }
}
