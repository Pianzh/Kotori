use std::collections::BTreeSet;
use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use crate::config::{RootSaveRule, split_name, valid_root_file_path};

#[cfg(test)]
#[path = "root_whitelist/tests.rs"]
mod tests;
#[cfg(unix)]
#[path = "root_whitelist/unix.rs"]
mod unix;

/// Enumerate the existing regular files selected by one rule, for preview as
/// well as packaging. Returned paths are relative to `root`, with `/` separators.
pub fn enumerate_root_save_rule(root: &Path, rule: &RootSaveRule) -> Result<Vec<String>, String> {
    let rule = rule.normalized()?;
    let mut files = BTreeSet::new();
    collect_rule(root, &rule, &mut files)?;
    Ok(files.into_iter().collect())
}

/// Check the rule's literal path components without enumerating any directory.
/// Missing paths are valid: the game or a restore may create them later.
/// The preview and transfers also verify exact Windows names by listing parents.
pub(crate) fn check_root_save_rule_path(root: &Path, rule: &RootSaveRule) -> Result<(), String> {
    let (relative, directory) = rule_target(rule);
    checked_child(root, relative, directory, false).map(|_| ())
}

fn rule_target(rule: &RootSaveRule) -> (&str, bool) {
    match rule {
        RootSaveRule::File { path } => (path, false),
        RootSaveRule::Folder { path } => (path, true),
        RootSaveRule::Numbered { path } => (split_name(path).0, true),
    }
}

pub(super) struct Selection {
    pub files: Vec<String>,
    pub missing_required: bool,
}

pub(super) fn collect(root: &Path, rules: &[RootSaveRule]) -> Result<Selection, String> {
    let rules = crate::config::normalize_root_save_rules(rules)?;
    let mut files = BTreeSet::new();
    let mut missing_required = false;
    for rule in &rules {
        missing_required |= !collect_rule(root, rule, &mut files)?;
    }
    Ok(Selection {
        files: files.into_iter().collect(),
        missing_required,
    })
}

/// `false` denotes an absent required file or folder. A numbered rule can
/// legitimately match nothing until the game creates its first numbered file.
fn collect_rule(
    root: &Path,
    rule: &RootSaveRule,
    files: &mut BTreeSet<String>,
) -> Result<bool, String> {
    let (relative, directory) = rule_target(rule);
    let (path, meta) = checked_child(root, relative, directory, true)?;
    if meta.is_none() {
        return Ok(matches!(rule, RootSaveRule::Numbered { .. }));
    }
    match rule {
        RootSaveRule::File { .. } => {
            files.insert(relative.to_owned());
        }
        RootSaveRule::Folder { .. } => walk(&path, relative, None, files)?,
        RootSaveRule::Numbered { .. } => walk(&path, relative, Some(rule), files)?,
    }
    Ok(true)
}

fn walk(
    dir: &Path,
    prefix: &str,
    numbered: Option<&RootSaveRule>,
    files: &mut BTreeSet<String>,
) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|error| path_error(dir, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| path_error(dir, error))?;
        let name = entry.file_name();
        let name = match name.to_str().filter(|name| valid_root_file_path(name)) {
            Some(name) => name,
            None if numbered.is_some() => continue,
            None => {
                let path = entry.path();
                let meta = fs::symlink_metadata(&path).map_err(|error| path_error(&path, error))?;
                if !is_link(&meta) && (meta.is_file() || meta.is_dir()) {
                    return Err(format!(
                        "存档目录包含无法跨平台使用的路径：{}",
                        path.display()
                    ));
                }
                continue;
            }
        };
        let relative = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        if numbered.is_some_and(|rule| !rule.matches_file(&relative)) {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|error| path_error(&path, error))?;
        if is_link(&meta) {
            continue;
        }
        if meta.is_file() {
            files.insert(relative);
        } else if meta.is_dir() && numbered.is_none() {
            walk(&path, &relative, None, files)?;
        }
    }
    Ok(())
}

pub(crate) fn checked_file(root: &Path, relative: &str) -> Result<PathBuf, String> {
    checked_child(root, relative, false, true).map(|(path, _)| path)
}

pub(crate) fn check_directory(path: &Path) -> Result<(), String> {
    if checked_directory(path)?.1.is_some() {
        Ok(())
    } else {
        Err(format!("存档目录不存在：{}", path.display()))
    }
}

pub(crate) fn create_directories(path: &Path) -> Result<(), String> {
    let (path, meta) = checked_directory(path)?;
    if meta.is_none() {
        let parent = path.parent().ok_or("存档目录没有父目录")?;
        create_directories(parent)?;
        if let Err(error) = fs::create_dir(&path)
            && error.kind() != ErrorKind::AlreadyExists
        {
            return Err(path_error(&path, error));
        }
        check_directory(&path)?;
    }
    Ok(())
}

pub(super) fn read_file(root: &Path, relative: &str) -> Result<Vec<u8>, String> {
    use std::io::Read;

    let path = checked_file(root, relative)?;
    #[cfg(unix)]
    let file = unix::open_file(&path);
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)
    };
    let mut file = file.map_err(|error| path_error(&path, error))?;
    let meta = file.metadata().map_err(|error| path_error(&path, error))?;
    if !meta.is_file() || is_link(&meta) {
        return Err(format!("存档路径不是普通文件：{}", path.display()));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| path_error(&path, error))?;
    Ok(bytes)
}

/// Inspect parents from the outside in; missing directories and files are
/// allowed so that a restore can create save paths never used on this machine.
fn checked_child(
    root: &Path,
    relative: &str,
    directory: bool,
    _verify_exact_name: bool,
) -> Result<(PathBuf, Option<Metadata>), String> {
    if !(directory && relative.is_empty()) && !valid_root_file_path(relative) {
        return Err(format!("根目录规则不允许使用该路径：{relative}"));
    }
    let (mut current, mut meta) = checked_directory(root)?;
    if !relative.is_empty() {
        let parts = relative.split('/');
        let last = parts.clone().count() - 1;
        for (index, part) in parts.enumerate() {
            current.push(part);
            if meta.is_some() {
                meta = checked_metadata(&current, directory || index != last)?;
                #[cfg(windows)]
                if _verify_exact_name && meta.is_some() {
                    check_actual_name(&current, part)?;
                }
            }
        }
    }
    Ok((current, meta))
}

fn checked_directory(path: &Path) -> Result<(PathBuf, Option<Metadata>), String> {
    if path.as_os_str().is_empty() {
        return Err("游戏目录为空".into());
    }
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else if path.has_root() || matches!(path.components().next(), Some(Component::Prefix(_))) {
        return Err(format!("游戏目录的根路径不明确：{}", path.display()));
    } else {
        std::env::current_dir()
            .map_err(|error| path_error(path, error))?
            .join(path)
    };
    let mut current = PathBuf::new();
    let mut meta = None;
    for part in absolute.components() {
        match part {
            Component::ParentDir => return Err(format!("游戏目录不能含有 ..：{}", path.display())),
            Component::Normal(name) => {
                current.push(name);
                if meta.is_some() {
                    meta = checked_metadata(&current, true)?;
                }
            }
            Component::RootDir => {
                current.push(part);
                meta = checked_metadata(&current, true)?;
            }
            Component::Prefix(_) => current.push(part),
            Component::CurDir => {}
        }
    }
    Ok((current, meta))
}

fn checked_metadata(path: &Path, directory: bool) -> Result<Option<Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(meta)
            if !is_link(&meta)
                && if directory {
                    meta.is_dir()
                } else {
                    meta.is_file()
                } =>
        {
            Ok(Some(meta))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(path_error(path, error)),
        Ok(_) => Err(format!(
            "存档路径不是可用的普通{}：{}",
            if directory { "目录" } else { "文件" },
            path.display()
        )),
    }
}

pub(crate) fn is_link(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    meta.is_symlink()
}

#[cfg(windows)]
fn check_actual_name(path: &Path, name: &str) -> Result<(), String> {
    // Case aliases and DOS short names must not expand a literal rule.
    for entry in fs::read_dir(path.parent().expect("relative path has a parent"))
        .map_err(|error| path_error(path, error))?
    {
        if entry.map_err(|error| path_error(path, error))?.file_name() == name {
            return Ok(());
        }
    }
    Err(format!(
        "存档路径的名称与磁盘上的实际名称不一致：{}",
        path.display()
    ))
}

fn path_error(path: &Path, error: std::io::Error) -> String {
    format!("无法检查存档路径 {}：{error}", path.display())
}
