use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::{Manifest, digest_of, safe_key, safe_rel};
use crate::sync::fingerprint::hash_bytes;

pub(crate) type FileHashes = BTreeMap<String, BTreeMap<String, String>>;

/// 核对已解包清单及实际文件，保留每个存档位置的哈希供调用方进一步比较。
pub(crate) fn verify_unpacked(
    root: &Path,
    manifest: &Manifest,
    expected: &str,
) -> Result<FileHashes, String> {
    if manifest.digest.as_deref() != Some(expected) {
        return Err("清单声明的内容值与索引对不上".into());
    }
    let mut files: FileHashes = manifest
        .locations()
        .into_iter()
        .map(|key| (key.to_owned(), BTreeMap::new()))
        .collect();
    for entry in &manifest.entries {
        if !safe_key(&entry.key) || !safe_rel(&entry.path) {
            return Err(format!("包内路径不安全：{}", entry.name()));
        }
        let path = unpacked_file_path(root, &entry.name())?;
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| format!("无法检查 {}：{error}", entry.name()))?;
        if !meta.is_file() || meta.len() != entry.size {
            return Err(format!("云版本缺少完整文件：{}", entry.name()));
        }
        let bytes =
            fs::read(&path).map_err(|error| format!("无法读取 {}：{error}", entry.name()))?;
        let location = files
            .get_mut(&entry.key)
            .ok_or("文件所在位置未列入云版本清单")?;
        if location
            .insert(entry.path.clone(), hash_bytes(&bytes))
            .is_some()
        {
            return Err(format!("云版本有重复文件：{}", entry.name()));
        }
    }
    let digest = digest_of(files.values().flat_map(|location| {
        location
            .iter()
            .map(|(path, hash)| (path.as_str(), hash.as_str()))
    }));
    if digest != expected {
        return Err("根据解包文件重新计算的内容值与索引对不上".into());
    }
    Ok(files)
}

/// Locate a regular file inside the private unpacked tree, without following links.
pub(crate) fn unpacked_file_path(root: &Path, relative: &str) -> Result<PathBuf, String> {
    if !safe_rel(relative) {
        return Err(format!("包内路径不安全：{relative}"));
    }
    let root_meta = fs::symlink_metadata(root)
        .map_err(|error| format!("无法检查 {}：{error}", root.display()))?;
    if !root_meta.is_dir() || crate::sync::root_whitelist::is_link(&root_meta) {
        return Err(format!("解包位置不是普通目录：{}", root.display()));
    }
    let mut path = root.to_owned();
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| format!("无法检查 {}：{error}", path.display()))?;
        if crate::sync::root_whitelist::is_link(&meta)
            || if parts.peek().is_some() {
                !meta.is_dir()
            } else {
                !meta.is_file()
            }
        {
            return Err(format!("包内路径不是普通文件路径：{}", path.display()));
        }
    }
    Ok(path)
}
