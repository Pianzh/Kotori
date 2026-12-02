//! 切换后端前读取、复制并核对；只有配置保存成功后才清理旧后端。

use super::*;

impl Keyring {
    pub fn storage(&self) -> Option<CredentialStorage> {
        match &self.backend {
            Backend::PlainFile(_) => Some(CredentialStorage::PlainFile),
            Backend::Tool(_) | Backend::UnavailableSystem(_) => Some(CredentialStorage::System),
            Backend::EncryptedFile(_) => Some(CredentialStorage::EncryptedFile),
            Backend::Memory(_) => None,
        }
    }

    pub fn all_entries(&self) -> Result<Vec<(SecretKey, String)>, SecretError> {
        match &self.backend {
            Backend::PlainFile(file) => return file.load(),
            Backend::EncryptedFile(file) => return file.load(),
            _ => {}
        }
        let mut entries = Vec::new();
        for key in SecretKey::ALL {
            if let Some(value) = self.get(key)? {
                entries.push((key, value));
            }
        }
        Ok(entries)
    }

    pub fn import_entries(&self, entries: &[(SecretKey, String)]) -> Result<(), SecretError> {
        let existing = self.all_entries()?;
        for (key, value) in &existing {
            if !entries
                .iter()
                .any(|entry| entry.0 == *key && entry.1 == *value)
            {
                return Err(SecretError::MigrationConflict(key.account()));
            }
        }
        if existing.len() != entries.len() {
            match &self.backend {
                Backend::PlainFile(file) => file.store(entries)?,
                _ => {
                    for (key, value) in entries {
                        if !existing.iter().any(|entry| entry.0 == *key) {
                            self.set(*key, value)?;
                        }
                    }
                }
            }
        }
        self.verify_entries(entries)
    }

    pub fn verify_entries(&self, entries: &[(SecretKey, String)]) -> Result<(), SecretError> {
        let stored = self.all_entries()?;
        if stored.len() == entries.len() && stored.iter().all(|entry| entries.contains(entry)) {
            Ok(())
        } else {
            Err(SecretError::MigrationVerification)
        }
    }

    /// 先再次核对来源，防止系统密钥环中的数据被其它程序替换后误删。
    pub fn remove_migrated(&self, entries: &[(SecretKey, String)]) -> Result<(), SecretError> {
        self.verify_entries(entries)?;
        match &self.backend {
            Backend::PlainFile(file) => file.remove(),
            Backend::EncryptedFile(file) => file.remove(),
            _ => {
                for (key, _) in entries {
                    self.clear(*key)?;
                }
                Ok(())
            }
        }
    }

    /// 搬到另一个配置目录，保留旧地点和已有的解锁状态。
    pub fn relocate(
        &self,
        target_secrets: &Path,
        target_plain: &Path,
    ) -> Result<Self, SecretError> {
        match &self.backend {
            Backend::Tool(_) | Backend::UnavailableSystem(_) => Ok(self.clone()),
            Backend::EncryptedFile(file) => {
                if target_secrets
                    .try_exists()
                    .map_err(|e| SecretError::Io(e.to_string()))?
                {
                    let read =
                        |path| std::fs::read(path).map_err(|e| SecretError::Io(e.to_string()));
                    if read(target_secrets)? != read(file.path())? {
                        return Err(SecretError::MigrationConflict("主密码文件"));
                    }
                }
                file.relocate(target_secrets).map(Self::from_encrypted)
            }
            _ => {
                let target = Self::plain_file(target_plain);
                target.import_entries(&self.all_entries()?)?;
                Ok(target)
            }
        }
    }
}
