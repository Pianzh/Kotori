//! `secrets` 的单测：四级存储各自的脾气，以及"现在到底存在哪一级"的说法。

// 这两个只在 unix 测试里用(windows 的密钥环后端还没实现,那几条测试整条
// `#[cfg(unix)]`,见下面的 `FakeTool`)。
#[cfg(unix)]
use super::plain::PlainFile;
#[cfg(unix)]
use crate::config::CredentialStorage;
// 假 secret-tool 是 shell 脚本,只在 Unix 上能跑 —— 用到它的测试全部
// #[cfg(unix)],Windows 的密钥环后端(凭据管理器)实现后再补那边的夹具。
#[cfg(unix)]
use super::testing::FakeTool;
use super::*;

#[cfg(unix)]
#[test]
fn round_trips_a_secret_through_the_keyring() {
    let fake = FakeTool::new("roundtrip");
    let keyring = fake.keyring();

    assert_eq!(keyring.get(SecretKey::B2AppKey).unwrap(), None);

    keyring
        .set(SecretKey::B2AppKey, "hunter2 with spaces")
        .unwrap();
    assert_eq!(
        keyring.get(SecretKey::B2AppKey).unwrap(),
        Some("hunter2 with spaces".to_string()),
        "values are passed verbatim, whitespace included"
    );

    // The stored value is what the user would see with plain secret-tool.
    assert_eq!(
        std::fs::read_to_string(fake.stored(SecretKey::B2AppKey)).unwrap(),
        "hunter2 with spaces"
    );

    keyring.clear(SecretKey::B2AppKey).unwrap();
    assert_eq!(keyring.get(SecretKey::B2AppKey).unwrap(), None);
}

#[cfg(unix)]
#[test]
fn secrets_are_stored_under_distinct_accounts() {
    let fake = FakeTool::new("distinct");
    let keyring = fake.keyring();
    keyring.set(SecretKey::B2KeyId, "keyid").unwrap();
    keyring.set(SecretKey::B2AppKey, "appkey").unwrap();

    assert_eq!(
        keyring.get(SecretKey::B2KeyId).unwrap().as_deref(),
        Some("keyid")
    );
    assert_eq!(
        keyring.get(SecretKey::B2AppKey).unwrap().as_deref(),
        Some("appkey")
    );

    // 三条各占一个 account：存一条绝不能踩掉另一条（kopia 密码与 B2 的 key 是
    // 互相独立的两件事，前者没有就用默认值，后者必须有）。
    assert_ne!(SecretKey::B2KeyId.account(), SecretKey::B2AppKey.account());
    assert_ne!(
        SecretKey::B2KeyId.account(),
        SecretKey::KopiaPassword.account()
    );
    assert_ne!(
        SecretKey::B2AppKey.account(),
        SecretKey::KopiaPassword.account()
    );
    assert_eq!(SecretKey::ALL.len(), 3, "B2 两条加 kopia 密码");
}

#[cfg(unix)]
#[test]
fn an_installed_but_dead_backend_is_not_mistaken_for_a_working_one() {
    // The bug this covers: `secret-tool` was present, so the settings page
    // said the keyring was fine, while every store silently failed and
    // every read looked like "nothing saved yet".
    let fake = FakeTool::broken("dead");
    let keyring = fake.keyring();

    let error = keyring.probe().unwrap_err();
    assert!(
        matches!(error, SecretError::BackendNotRunning { .. }),
        "{error:?}"
    );
    let message = error.to_string();
    assert!(message.contains("没有在运行"), "{message}");
    // It has to say what to do about it, not just that it is broken...
    assert!(message.contains("密钥环"), "{message}");
    // ...and say it in the terms of *this* system. Advice for another
    // platform is worse than useless: it sends the user chasing a service
    // that does not exist there.
    #[cfg(target_os = "linux")]
    assert!(
        !message.contains("凭据管理器"),
        "Windows 的建议不该出现在 Linux 上: {message}"
    );
    #[cfg(windows)]
    {
        assert!(!message.contains("secret-tool"), "{message}");
        assert!(!message.contains("kwalletd6"), "{message}");
    }

    // A read must not masquerade as "nothing stored".
    let error = keyring.get(SecretKey::B2KeyId).unwrap_err();
    assert!(
        matches!(error, SecretError::BackendNotRunning { .. }),
        "{error:?}"
    );

    // And a write reports the real reason too.
    let error = keyring.set(SecretKey::B2AppKey, "x").unwrap_err();
    assert!(
        matches!(error, SecretError::BackendNotRunning { .. }),
        "{error:?}"
    );

    // `system_or_memory` is what the daemon uses, so it must degrade to a
    // session store rather than refusing to run at all.
    let memory = Keyring::memory();
    assert!(memory.is_ephemeral() && memory.probe().is_ok());
}

#[cfg(unix)]
#[test]
fn a_healthy_backend_answers_the_probe_without_finding_anything() {
    let fake = FakeTool::new("probe-ok");
    let keyring = fake.keyring();
    assert!(keyring.probe().is_ok(), "the entry simply does not exist");
    assert!(
        keyring.get(SecretKey::B2AppKey).unwrap().is_none(),
        "a healthy store still reports a missing entry as None"
    );
}

#[test]
fn missing_backend_is_reported_instead_of_falling_back_to_plaintext() {
    let keyring = Keyring::with_tool("/nonexistent/secret-tool");
    let error = keyring.get(SecretKey::B2AppKey).unwrap_err();
    assert!(matches!(error, SecretError::Command(_)), "{error:?}");
}

#[test]
fn a_new_config_uses_a_private_plain_file() {
    let dir = std::env::temp_dir().join(format!(
        "kotori-plain-default-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let encrypted = dir.join("secrets.json");
    let plain = dir.join("credentials.json");

    let selection = crate::config::SyncConfig::default().credential_storage;
    let store = Keyring::open_at(selection, &encrypted, &plain, false);
    assert!(!store.is_ephemeral(), "明文文件是能持久化的,不该报成临时的");
    assert_eq!(
        store.kind(),
        StoreKind::PlainFile {
            path: plain.display().to_string()
        }
    );

    store.set(SecretKey::B2KeyId, "005keyid").unwrap();
    assert!(plain.is_file(), "写下去就该有文件");
    assert_eq!(
        store.get(SecretKey::B2KeyId).unwrap().as_deref(),
        Some("005keyid")
    );
    // 换一个句柄重开(等价于守护进程重启),凭据要还在。
    let reopened = Keyring::open_at(selection, &encrypted, &plain, false);
    assert_eq!(
        reopened.get(SecretKey::B2KeyId).unwrap().as_deref(),
        Some("005keyid")
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&plain).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "明文文件必须 0600，实际 {mode:o}");
    }

    std::fs::remove_dir_all(&dir).ok();
}

#[cfg(unix)]
#[test]
fn migration_copies_entries_before_removing_the_source() {
    let fake = FakeTool::new("takeover");
    let keyring = fake.keyring();
    let dir = std::env::temp_dir().join(format!(
        "kotori-takeover-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let plain = dir.join("credentials.json");
    let file = PlainFile::new(&plain);
    file.store(&[(SecretKey::B2KeyId, "005keyid".to_string())])
        .unwrap();

    let source = Keyring::plain_file(&plain);
    let entries = source.all_entries().unwrap();
    keyring.import_entries(&entries).unwrap();
    assert!(plain.exists());
    source.remove_migrated(&entries).unwrap();

    assert_eq!(
        keyring.get(SecretKey::B2KeyId).unwrap().as_deref(),
        Some("005keyid"),
        "明文里的凭据必须搬进密钥环,不能像凭空消失了一样"
    );
    assert!(!plain.exists(), "搬全了就该删掉明文");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn migration_preserves_both_stores_if_the_destination_conflicts() {
    let source = Keyring::memory();
    source.set(SecretKey::B2AppKey, "source").unwrap();
    let target = Keyring::memory();
    target.set(SecretKey::B2AppKey, "destination").unwrap();
    assert!(matches!(
        target.import_entries(&source.all_entries().unwrap()),
        Err(SecretError::MigrationConflict(_))
    ));
    assert_eq!(
        source.get(SecretKey::B2AppKey).unwrap().as_deref(),
        Some("source")
    );
    assert_eq!(
        target.get(SecretKey::B2AppKey).unwrap().as_deref(),
        Some("destination")
    );
}

#[test]
fn a_legacy_plaintext_file_is_preserved() {
    let dir = std::env::temp_dir().join(format!(
        "kotori-wins-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let encrypted = dir.join("secrets.json");
    let plain = dir.join("credentials.json");
    PlainFile::new(&plain)
        .store(&[(SecretKey::B2KeyId, "005keyid".to_string())])
        .unwrap();

    let store = Keyring::open_at(None, &encrypted, &plain, false);

    assert!(
        matches!(store.kind(), StoreKind::PlainFile { .. }),
        "{:?}",
        store.kind()
    );
    assert_eq!(
        store.get(SecretKey::B2KeyId).unwrap().as_deref(),
        Some("005keyid"),
        "老配置继续读取已有的明文文件"
    );
    assert!(plain.exists());
    std::fs::remove_dir_all(&dir).ok();
}

/// 加密文件是用户显式选过的更严那一级,它比密钥环更优先。
/// (Unix 限定:它借假密钥环当"在跑的那一级"用;Windows 没有密钥环后端,
/// 这个优先级问题在那边不成立。)
#[cfg(unix)]
#[test]
fn an_encrypted_file_wins_over_a_running_keyring() {
    let dir = std::env::temp_dir().join(format!(
        "kotori-encfirst-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let encrypted = dir.join("secrets.json");
    let plain = dir.join("credentials.json");
    // 一个存在(锁着)的加密文件就够:选它不需要密码,解锁是后面的事。
    EncryptedFile::new(&encrypted)
        .create(
            "a-password-long-enough",
            &[(SecretKey::B2KeyId, "005keyid".to_string())],
        )
        .unwrap();

    let store = Keyring::open_at(None, &encrypted, &plain, false);

    assert!(
        matches!(store.kind(), StoreKind::EncryptedFile { .. }),
        "{:?}",
        store.kind()
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// 便携配置**绝不碰系统密钥环**:密钥环是这台机器的、带不走,而便携的全部意义
/// 就是"整个目录拷走就能用"。同一台机器上,非便携时密钥环会赢;便携时必须落到
/// 文件 —— 否则用户拷走目录、换台机器打开,凭据就"没了"(BUG-27)。
/// (Unix 限定:借假密钥环当"在跑的那一级"用。)
#[cfg(unix)]
#[test]
fn a_portable_config_never_reaches_for_the_system_keyring() {
    let dir = std::env::temp_dir().join(format!(
        "kotori-portable-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let encrypted = dir.join("secrets.json");
    let plain = dir.join("credentials.json");

    let explicit_system =
        Keyring::open_at(Some(CredentialStorage::System), &encrypted, &plain, true);
    assert!(explicit_system.get(SecretKey::B2KeyId).is_err());

    // 便携:必须落到便携目录里的文件上。
    let portable = Keyring::open_at(None, &encrypted, &plain, true);
    assert!(
        matches!(portable.kind(), StoreKind::PlainFile { .. }),
        "{:?}",
        portable.kind()
    );
    portable.set(SecretKey::B2KeyId, "portable-key").unwrap();
    assert!(plain.is_file(), "凭据该落在便携目录里");
    assert_eq!(
        PlainFile::new(plain).load().unwrap(),
        vec![(SecretKey::B2KeyId, "portable-key".to_string())]
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_machine_without_a_keyring_keeps_secrets_in_memory_only() {
    let keyring = Keyring::memory();
    assert!(keyring.is_ephemeral());
    assert!(keyring.get(SecretKey::B2AppKey).unwrap().is_none());

    keyring.set(SecretKey::B2AppKey, "hunter2").unwrap();
    assert_eq!(
        keyring.get(SecretKey::B2AppKey).unwrap().as_deref(),
        Some("hunter2")
    );
    assert_eq!(keyring.present(), vec![SecretKey::B2AppKey]);
    // The memory store never shells out, so it cannot leak through a file.
    assert!(keyring.run(&["lookup"], None).is_err());

    keyring.clear(SecretKey::B2AppKey).unwrap();
    assert!(keyring.present().is_empty());
    // Clearing twice is not an error, exactly like the real keyring.
    keyring.clear(SecretKey::B2AppKey).unwrap();
}

#[test]
fn the_store_describes_itself_honestly() {
    assert!(Keyring::memory().describe().contains("内存"));
    let keyring = Keyring::with_tool("/usr/bin/secret-tool");
    assert!(keyring.describe().contains("/usr/bin/secret-tool"));
    assert!(!keyring.describe().contains("内存"));
}

/// 提示语在任何平台上都不能是空的 —— 那是用户唯一能看到的解释。
#[test]
fn every_hint_has_something_to_say() {
    assert!(!backend_name().is_empty());
    assert!(!keyring_hint().is_empty());
}
