use super::*;
use crate::sync::archive::{
    FileHashes, Manifest, Merge, MergePlan, verify_unpacked as verify_files,
};
use crate::sync::engine::Backend;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

mod install;
use install::install_new;

pub(super) struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self, Problem> {
        let root = sync::runner::default_work_dir();
        fs::create_dir_all(&root).map_err(|error| failed(error.to_string()))?;
        let path = root.join(format!("stage-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir(&path).map_err(|error| failed(error.to_string()))?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) struct VerifiedVersion {
    scratch: Scratch,
    manifest: Manifest,
    files: FileHashes,
}

pub(super) async fn read_version(
    backend: &Backend,
    key: &str,
    id: &str,
    stamp: &str,
    digest: &str,
) -> Result<VerifiedVersion, Problem> {
    let scratch = Scratch::new()?;
    let manifest = tokio::time::timeout(
        CHECK_TIMEOUT,
        backend.fetch(key, stamp, &scratch.0, CHECK_TIMEOUT),
    )
    .await
    .map_err(|_| failed(format!("读取云版本 {stamp} 超时")))?
    .map_err(|error| failed(format!("读取云版本 {stamp} 失败：{error}")))?;
    if let Some(error) = sync::cloud::identity_match(Some(id), manifest.identity.as_ref()).refusal()
    {
        return Err(uncertain(error));
    }
    tokio::task::spawn_blocking({
        let digest = digest.to_owned();
        move || {
            let files = verify_files(&scratch.0, &manifest, &digest).map_err(uncertain)?;
            Ok(VerifiedVersion {
                scratch,
                manifest,
                files,
            })
        }
    })
    .await
    .map_err(|error| failed(format!("校验云版本失败：{error}")))?
}

impl VerifiedVersion {
    pub(super) fn matches_scope(
        &self,
        scope: Option<&crate::sync::root_scope::RootScope>,
    ) -> Result<(), String> {
        if self.manifest.save_paths.as_ref() != scope {
            return Err("云版本的白名单与索引不一致".into());
        }
        Ok(())
    }

    pub(super) fn matches_locations(&self, targets: &[SaveTarget]) -> Result<(), String> {
        if self.files.len() != targets.len()
            || targets
                .iter()
                .any(|target| !self.files.contains_key(&target.key))
        {
            return Err("本机与云版本的存档位置配置不同".into());
        }
        Ok(())
    }

    pub(super) fn matches_local(&self, targets: &[SaveTarget]) -> Result<(), String> {
        self.matches_locations(targets)?;
        check_directories(targets).map_err(|(_, detail)| detail)?;
        for target in targets {
            let files: BTreeMap<_, _> = archive::file_hashes(std::slice::from_ref(target))?
                .into_iter()
                .collect();
            if !scoped_files(target, &self.files[&target.key]).eq(files.iter()) {
                return Err(format!(
                    "本机与已校验版本在「{}」的内容不同",
                    target.configured
                ));
            }
        }
        Ok(())
    }

    pub(super) fn matches_version(
        &self,
        other: &Self,
        targets: &[SaveTarget],
    ) -> Result<(), String> {
        self.matches_locations(targets)?;
        other.matches_locations(targets)?;
        for target in targets {
            if !scoped_files(target, &self.files[&target.key])
                .eq(scoped_files(target, &other.files[&target.key]))
            {
                return Err("云端实际内容与共同基线不一致".into());
            }
        }
        Ok(())
    }

    fn plan(&self, targets: &[SaveTarget]) -> Result<MergePlan, String> {
        self.matches_locations(targets)?;
        for target in targets.iter().filter(|target| !target.exclude.is_empty()) {
            let unpacked = SaveTarget {
                local: self.scratch.0.join(&target.key),
                ..target.clone()
            };
            let included: BTreeMap<_, _> = archive::file_hashes(&[unpacked])?.into_iter().collect();
            if included != self.files[&target.key] {
                return Err(format!("云版本与「{}」的排除规则不一致", target.configured));
            }
        }
        let plan = archive::plan(&self.manifest, targets, Merge::Replace)?;
        if plan.take.is_empty() && targets.iter().any(|target| target.root_rules.is_some()) {
            return Err("云版本中没有匹配根目录白名单的文件".into());
        }
        if !plan.extras.is_empty() {
            return Err("云版本缺少本机仍有的文件，后台不会删除本机文件".into());
        }
        for entry in &plan.take {
            let target = targets
                .iter()
                .find(|target| target.key == entry.key)
                .expect("存档位置已核对");
            checked_destination(target, &entry.path)?;
        }
        Ok(plan)
    }

    pub(super) fn check_can_apply(&self, targets: &[SaveTarget]) -> Result<(), String> {
        self.plan(targets).map(|_| ())
    }

    pub(super) fn stage_apply(
        &self,
        targets: &[SaveTarget],
        baseline: &Self,
    ) -> Result<StagedPull, String> {
        self.stage(targets, Some(baseline))
    }

    pub(super) fn restore_empty(&self, targets: &[SaveTarget]) -> Result<(), String> {
        self.matches_locations(targets)?;
        for (index, target) in targets.iter().enumerate() {
            if targets[..index].iter().any(|other| {
                target.local.starts_with(&other.local) || other.local.starts_with(&target.local)
            }) {
                return Err("本机存档目录互相重叠，未恢复云端存档".into());
            }
            for rule in target.root_rules.iter().flatten() {
                if let crate::config::RootSaveRule::File { path } = rule
                    && !self.files[&target.key].contains_key(path)
                {
                    return Err(format!("云端版本缺少白名单内必需的文件：{path}"));
                }
            }
        }
        let staged = self.stage(targets, None)?;
        for target in targets {
            sync::root_whitelist::create_directories(&target.local)?;
            for rule in target.root_rules.iter().flatten() {
                if let crate::config::RootSaveRule::Folder { path } = rule {
                    sync::root_whitelist::create_directories(&target.local.join(path))?;
                }
            }
        }
        staged.apply()?;
        self.matches_local(targets)
    }

    fn stage(&self, targets: &[SaveTarget], baseline: Option<&Self>) -> Result<StagedPull, String> {
        let plan = self.plan(targets)?;
        let mut staged = Vec::new();
        // 先把所有替换文件放到目标卷上，校验和复制失败都不会动旧文件。
        for entry in &plan.take {
            let target = targets
                .iter()
                .find(|target| target.key == entry.key)
                .expect("存档位置已核对");
            let destination = checked_destination(target, &entry.path)?;
            let mut file = StagedFile::new(
                destination,
                &archive::unpacked_file_path(&self.scratch.0, &entry.name())?,
                entry.mtime_ms,
                baseline.and_then(|old| old.files[&entry.key].get(&entry.path).cloned()),
                target.root_rules.is_some() || baseline.is_none(),
                self.files[&entry.key][&entry.path].clone(),
            )?;
            file.only_create = baseline.is_none();
            staged.push(file);
        }
        Ok(StagedPull(staged))
    }
}

fn scoped_files<'a>(
    target: &'a SaveTarget,
    files: &'a BTreeMap<String, String>,
) -> impl Iterator<Item = (&'a String, &'a String)> {
    files
        .iter()
        .filter(|(path, _)| target.root_rules.is_none() || target.includes_root_file(path))
}

fn checked_destination(target: &SaveTarget, relative: &str) -> Result<PathBuf, String> {
    if target.root_rules.is_some() {
        return target
            .restore_destination(relative)?
            .ok_or_else(|| format!("路径不在根目录白名单：{relative}"));
    }
    checked_path(&target.local, Path::new(relative), true)
}

pub(super) struct StagedPull(Vec<StagedFile>);

impl StagedPull {
    pub(super) fn apply(self) -> Result<(), String> {
        let mut staged = self.0;
        for index in 0..staged.len() {
            if let Err(error) = staged[index].commit() {
                let mut failures = Vec::new();
                for file in staged[..=index].iter_mut().rev() {
                    if let Err(rollback_error) = file.rollback() {
                        failures.push(rollback_error);
                    }
                }
                return Err(if failures.is_empty() {
                    error
                } else {
                    format!("{error}；恢复原文件时出错：{}", failures.join("、"))
                });
            }
        }
        Ok(())
    }
}

// 临时文件与备份放在目标旁，rename 才不会跨卷。恢复失败时保留原文件备份。
struct StagedFile {
    destination: PathBuf,
    temp: PathBuf,
    backup: PathBuf,
    has_backup: bool,
    has_temp: bool,
    installed: bool,
    keep_backup: bool,
    expected_hash: Option<String>,
    root_whitelist: bool,
    only_create: bool,
    new_hash: String,
}

impl StagedFile {
    fn new(
        destination: PathBuf,
        source: &Path,
        mtime: i64,
        expected_hash: Option<String>,
        root_whitelist: bool,
        new_hash: String,
    ) -> Result<Self, String> {
        let parent = destination
            .parent()
            .ok_or_else(|| "存档文件没有父目录".to_string())?;
        if root_whitelist {
            sync::root_whitelist::create_directories(parent)?;
        } else {
            fs::create_dir_all(parent)
                .map_err(|error| format!("无法创建 {}：{error}", parent.display()))?;
        }
        let unique = uuid::Uuid::new_v4().simple();
        let mut file = Self {
            temp: parent.join(format!(".kotori-new-{unique}")),
            backup: parent.join(format!(".kotori-old-{unique}")),
            destination,
            has_backup: false,
            has_temp: false,
            installed: false,
            keep_backup: false,
            expected_hash,
            root_whitelist,
            only_create: false,
            new_hash,
        };
        file.check_parent()?;
        let mut source = fs::File::open(source)
            .map_err(|error| format!("无法读取 {}：{error}", source.display()))?;
        let mut temp = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file.temp)
            .map_err(|error| format!("无法创建 {}：{error}", file.temp.display()))?;
        file.has_temp = true;
        std::io::copy(&mut source, &mut temp)
            .map_err(|error| format!("无法准备 {}：{error}", file.destination.display()))?;
        archive::set_mtime(&temp, mtime)?;
        Ok(file)
    }

    fn commit(&mut self) -> Result<(), String> {
        self.check_parent()?;
        if self.root_whitelist {
            self.check_file(&self.temp, &self.new_hash)?;
        }
        match fs::symlink_metadata(&self.destination) {
            Ok(meta)
                if meta.is_file()
                    && !sync::root_whitelist::is_link(&meta)
                    && self.expected_hash.is_some() =>
            {
                let original = fs::read(&self.destination)
                    .map_err(|error| format!("无法核对 {}：{error}", self.destination.display()))?;
                if self.expected_hash.as_deref()
                    != Some(sync::fingerprint::hash_bytes(&original).as_str())
                {
                    return Err(format!("本机存档已变化：{}", self.destination.display()));
                }
                fs::rename(&self.destination, &self.backup)
                    .map_err(|error| format!("无法备份 {}：{error}", self.destination.display()))?;
                self.has_backup = true;
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound && self.expected_hash.is_none() => {
            }
            _ => return Err(format!("存档位置已变化：{}", self.destination.display())),
        }
        if self.only_create {
            // 安装期间新写入的存档也不能被覆盖。暂存文件和目标在同一目录。
            self.has_temp = install_new(&self.temp, &self.destination)
                .map_err(|error| format!("无法恢复 {}：{error}", self.destination.display()))?;
        } else {
            fs::rename(&self.temp, &self.destination)
                .map_err(|error| format!("无法更新 {}：{error}", self.destination.display()))?;
            self.has_temp = false;
        }
        self.installed = true;
        Ok(())
    }

    fn rollback(&mut self) -> Result<(), String> {
        self.keep_backup = self.has_backup;
        if self.installed || self.has_backup {
            self.check_parent()?;
        }
        if self.installed {
            if self.root_whitelist {
                self.check_file(&self.destination, &self.new_hash)?;
            }
            fs::remove_file(&self.destination)
                .map_err(|error| format!("{}：{error}", self.destination.display()))?;
        }
        if self.has_backup {
            if self.root_whitelist && fs::symlink_metadata(&self.destination).is_ok() {
                return Err(format!("存档位置已变化：{}", self.destination.display()));
            }
            fs::rename(&self.backup, &self.destination)
                .map_err(|error| format!("{}：{error}", self.backup.display()))?;
            self.keep_backup = false;
        }
        Ok(())
    }

    fn check_parent(&self) -> Result<(), String> {
        if self.root_whitelist {
            let parent = self.destination.parent().ok_or("存档文件没有父目录")?;
            sync::root_whitelist::check_directory(parent)?;
        }
        Ok(())
    }

    fn check_file(&self, path: &Path, hash: &str) -> Result<(), String> {
        if fs::symlink_metadata(path)
            .is_ok_and(|meta| meta.is_file() && !sync::root_whitelist::is_link(&meta))
            && fs::read(path).is_ok_and(|bytes| sync::fingerprint::hash_bytes(&bytes) == hash)
        {
            return Ok(());
        }
        Err(format!("本机存档已变化：{}", path.display()))
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if self.check_parent().is_err() {
            return;
        }
        if self.has_temp {
            let _ = fs::remove_file(&self.temp);
        }
        if !self.keep_backup && self.has_backup {
            let _ = fs::remove_file(&self.backup);
        }
    }
}

fn checked_path(root: &Path, relative: &Path, missing_ok: bool) -> Result<PathBuf, String> {
    let mut current = root.to_owned();
    let mut parts = relative.components().peekable();
    while let Some(std::path::Component::Normal(component)) = parts.next() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(meta)
                if if parts.peek().is_some() {
                    meta.is_dir()
                } else {
                    meta.is_file()
                } => {}
            Err(error) if missing_ok && error.kind() == std::io::ErrorKind::NotFound => {}
            _ => {
                return Err(format!(
                    "存档路径不是可用的普通文件路径：{}",
                    current.display()
                ));
            }
        }
    }
    if current == root.join(relative) {
        Ok(current)
    } else {
        Err(format!("存档包路径不安全：{}", relative.display()))
    }
}

pub(super) struct UploadStaging {
    scratch: Scratch,
    targets: Vec<SaveTarget>,
}

pub(super) fn prepare_upload(
    targets: &[SaveTarget],
    expected: &str,
) -> Result<UploadStaging, Problem> {
    check_directories(targets)?;
    let scratch = Scratch::new()?;
    let source = scratch.0.join("upload-source");
    fs::create_dir(&source).map_err(|error| failed(error.to_string()))?;
    let report =
        archive::materialize(&source, targets, chrono::Utc::now(), None).map_err(failed)?;
    report.require_complete(targets).map_err(uncertain)?;
    if report.locations.len() != targets.len() || report.digest != expected {
        return Err(uncertain("打包时存档位置或内容发生变化，已跳过上传"));
    }
    for entry in &report.entries {
        archive::apply_mtime(&source.join(entry.name()), entry.mtime_ms).map_err(failed)?;
    }
    let mut staged = Vec::with_capacity(targets.len());
    for target in targets {
        let local = source.join(&target.key);
        fs::create_dir_all(&local).map_err(|error| failed(error.to_string()))?;
        for rule in target.root_rules.iter().flatten() {
            if let crate::config::RootSaveRule::Folder { path } =
                rule.normalized().map_err(failed)?
            {
                fs::create_dir_all(local.join(path)).map_err(|error| failed(error.to_string()))?;
            }
        }
        let staged_target = SaveTarget {
            local,
            exclude: Vec::new(),
            ..target.clone()
        };
        staged.push(staged_target);
    }
    let prepared = UploadStaging {
        scratch,
        targets: staged,
    };
    prepared.matches_local(targets)?;
    Ok(prepared)
}

impl UploadStaging {
    pub(super) fn matches_local(&self, targets: &[SaveTarget]) -> Result<(), Problem> {
        check_directories(targets)?;
        for (target, staged) in targets.iter().zip(&self.targets) {
            let current =
                archive::backup_digest(std::slice::from_ref(target)).map_err(uncertain)?;
            let saved = archive::backup_digest(std::slice::from_ref(staged)).map_err(uncertain)?;
            if current != saved {
                return Err(uncertain(format!(
                    "打包期间「{}」发生变化，已跳过上传",
                    target.configured
                )));
            }
        }
        Ok(())
    }

    pub(super) async fn send(
        self,
        backend: &Backend,
        key: &str,
        stamp: &str,
        identity: &PackIdentity,
        expected: &str,
    ) -> Result<(), Problem> {
        use sync::runner::COMMAND_TIMEOUT;
        let output = self.scratch.0.join("upload-artifact");
        fs::create_dir(&output).map_err(|error| failed(error.to_string()))?;
        let sent = backend
            .send(
                key,
                stamp,
                &self.targets,
                Some(identity),
                &output,
                COMMAND_TIMEOUT,
            )
            .await
            .map_err(|error| failed(format!("上传存档包失败：{error}")))?;
        if sent.digest != expected
            || !sent.missing.is_empty()
            || sent.locations.len() != self.targets.len()
        {
            return Err(failed("实际上传的存档包与待发布的内容值不一致"));
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests;
