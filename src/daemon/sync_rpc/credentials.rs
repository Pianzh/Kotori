//! 凭据存放方式、迁移及主密码 RPC。切换受 dispatch 的目标写锁保护。

use serde_json::{Value, json};

use super::{CredentialStorage, Daemon, Password};
use crate::secrets::{EncryptedFile, Keyring, SecretError, SecretKey};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::daemon) struct CredentialStorageRequest {
    #[serde(rename = "credential_storage")]
    storage: CredentialStorage,
    #[serde(default)]
    start_empty: bool,
}

impl Daemon {
    async fn persist_credential_storage(&self, storage: CredentialStorage) -> Result<(), String> {
        self.mutate_config(|config| {
            config.sync.credential_storage = Some(storage);
            Ok(Value::Null)
        })
        .await?;
        Ok(())
    }

    pub(in crate::daemon) async fn rpc_sync_set_credential_storage(
        &self,
        request: CredentialStorageRequest,
    ) -> Result<Value, String> {
        use CredentialStorage::*;
        let current = self.sync.keyring();
        let configured = self.config.read().await.sync.credential_storage;
        let storage = request.storage;
        if storage == EncryptedFile {
            return Err("请使用设置主密码来启用加密凭据文件".into());
        }
        if storage == System && self.is_portable_source().await {
            return Err("便携配置只能使用凭据文件".into());
        }
        if current.storage() == Some(storage) {
            current.all_entries().map_err(|e| e.to_string())?;
            if configured != Some(storage) {
                self.persist_credential_storage(storage).await?;
            }
            return Ok(json!({ "store": current.kind(), "warning": null }));
        }

        let from_system = current.storage() == Some(System);
        let entries = if request.start_empty {
            if !from_system || storage != PlainFile {
                return Err("仅支持从系统密钥环直接改用空白明文文件".into());
            }
            // 用户确认了只切换、不迁移。即使密钥环刚恢复，也不要读写旧库。
            Vec::new()
        } else {
            let entries = current
                .all_entries()
                .map_err(|error| format!("无法读取原凭据，存放方式未更改：{error}"))?;
            if from_system && entries.is_empty() {
                return Err("当前桌面的系统密钥环为空。请在原来的桌面会话确认凭据后再迁移，或明确选择改用空白明文文件".into());
            }
            entries
        };
        let target = match storage {
            PlainFile => Keyring::plain_file(self.sync.plain_path()),
            System => Keyring::system().map_err(|e| e.to_string())?,
            EncryptedFile => unreachable!(),
        };
        if storage == System && entries.is_empty() {
            target.verify_system_writable().map_err(|e| e.to_string())?;
        }
        if !request.start_empty
            && configured.is_none()
            && let Some(previous) = current.storage()
        {
            // 先固定老配置的有效后端。中途退出后重启不能因看见新副本而改选。
            self.persist_credential_storage(previous).await?;
        }
        target
            .import_entries(&entries)
            .map_err(|e| format!("迁移未完成，原存放方式保留：{e}"))?;
        self.persist_credential_storage(storage)
            .await
            .map_err(|error| format!("{error}；存放方式未更改，已写好的目标副本保留以便重试"))?;
        self.sync.adopt(target.clone());
        let warning = if request.start_empty {
            crate::sync::engine::forget_connection();
            Some(
                "已启用空白明文文件，请重新输入凭据。旧密钥环未改动，如需找回旧凭据可回到原桌面。"
                    .into(),
            )
        } else {
            cleanup_warning(&current, &entries)
        };
        Ok(json!({ "store": target.kind(), "warning": warning }))
    }

    pub(in crate::daemon) fn rpc_sync_unlock(&self, password: Password) -> Result<Value, String> {
        let keyring = self.sync.keyring();
        let Some(file) = keyring.encrypted_store() else {
            return Err(format!(
                "当前不需要解锁（凭据存在{}里）",
                keyring.describe()
            ));
        };
        file.unlock(&password.password).map_err(|e| e.to_string())?;
        Ok(json!({ "unlocked": true, "store": keyring.kind() }))
    }

    pub(in crate::daemon) async fn rpc_sync_set_master_password(
        &self,
        password: Password,
    ) -> Result<Value, String> {
        let current = self.sync.keyring();
        let path = self.sync.secrets_path();
        let file = EncryptedFile::new(&path);
        let rotating = current.encrypted_store().is_some();
        let exists = path
            .try_exists()
            .map_err(|e| format!("无法检查主密码文件：{e}"))?;
        if exists && !rotating {
            return Err("已有另一份主密码凭据文件；请先备份并检查它，避免覆盖已有凭据".into());
        }
        if rotating && !password.force {
            return Err("已经有一个主密码凭据文件；重设会重新加密它，确认请加上 force".into());
        }
        let entries = current
            .all_entries()
            .map_err(|e| format!("无法读取原凭据：{e}"))?;
        if current.storage() == Some(CredentialStorage::System) && entries.is_empty() {
            return Err("当前桌面的系统密钥环为空。请在原来的桌面会话确认凭据后再迁移".into());
        }
        let storage = CredentialStorage::EncryptedFile;
        if password.password.chars().count() < crate::secrets::encrypted::MIN_MASTER_PASSWORD {
            return Err(SecretError::MasterPasswordTooShort {
                minimum: crate::secrets::encrypted::MIN_MASTER_PASSWORD,
            }
            .to_string());
        }
        if !rotating
            && self.config.read().await.sync.credential_storage.is_none()
            && let Some(previous) = current.storage()
        {
            self.persist_credential_storage(previous).await?;
        }
        if rotating && self.config.read().await.sync.credential_storage != Some(storage) {
            // 落盘失败时，旧文件和旧密码仍然有效。
            self.persist_credential_storage(storage).await?;
        }
        file.create(&password.password, &entries)
            .map_err(|e| e.to_string())?;
        let target = Keyring::from_encrypted(file);
        target.verify_entries(&entries).map_err(|e| e.to_string())?;
        if !rotating && let Err(error) = self.persist_credential_storage(storage).await {
            let file = target.encrypted_store().expect("刚创建的加密文件");
            return Err(match file.remove() {
                Ok(()) => error,
                Err(cleanup) => format!("{error}；新的加密副本未能清理：{cleanup}；原凭据保留"),
            });
        }
        self.sync.adopt(target);
        let warning = if rotating {
            None
        } else {
            cleanup_warning(&current, &entries)
        };
        Ok(json!({
            "stored": true,
            "path": path.display().to_string(),
            "count": entries.len(),
            "plain_warning": warning,
        }))
    }

    /// 忘了主密码时仍可删除文件。已解锁时应使用存放方式切换来保留凭据。
    pub(in crate::daemon) async fn rpc_sync_clear_master_password(&self) -> Result<Value, String> {
        let current = self.sync.keyring();
        let Some(file) = current.encrypted_store().filter(|file| file.exists()) else {
            return Err("没有主密码凭据文件".into());
        };
        let plain = Keyring::plain_file(self.sync.plain_path());
        plain.verify_entries(&[]).map_err(|_| {
            "有一份未迁移的明文文件；请先检查并备份它，再删除主密码文件".to_string()
        })?;
        self.persist_credential_storage(CredentialStorage::PlainFile)
            .await?;
        self.sync.adopt(plain);
        crate::sync::engine::forget_connection();
        let warning = file
            .remove()
            .err()
            .map(|e| format!("已换成明文文件，但旧主密码文件没有删除：{e}"));
        Ok(json!({ "removed": warning.is_none(), "warning": warning }))
    }

    pub(in crate::daemon) fn rpc_sync_lock(&self) -> Result<Value, String> {
        let keyring = self.sync.keyring();
        let Some(file) = keyring.encrypted_store() else {
            return Err("当前不是主密码凭据文件模式".to_string());
        };
        file.lock();
        Ok(json!({ "locked": true, "store": keyring.kind() }))
    }
}

fn cleanup_warning(source: &Keyring, entries: &[(SecretKey, String)]) -> Option<String> {
    source
        .remove_migrated(entries)
        .err()
        .map(|error: SecretError| format!("已迁移到新存储，但原凭据没有完全清理：{error}"))
}
