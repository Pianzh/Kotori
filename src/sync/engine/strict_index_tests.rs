use super::kopia::Kopia;
use crate::config::SyncConfig;
use crate::secrets::Keyring;
use crate::sync::index::CloudIndex;
use crate::sync::scratch::ScratchDir;

#[cfg(unix)]
#[tokio::test]
async fn strict_kopia_rejects_errors_and_keeps_reads_isolated() {
    let scratch = ScratchDir::new(&std::env::temp_dir()).unwrap();
    let home = scratch.path().join("home");
    let work = scratch.path().join("work");
    let binary = scratch.path().join("kopia");
    crate::secrets::testing::write_executable(
        &binary,
        r#"#!/bin/sh
set -eu
home=${KOPIA_CONFIG_PATH%/*}
case "$1 $2" in
  'repository connect')
    test ! -f "$home/fail-connect" || { echo 'connect denied' >&2; exit 1; }
    touch "$KOPIA_CONFIG_PATH"
    ;;
  'snapshot list') cat "$home/list" ;;
  'restore main-id'|'restore delta-id')
    printf '%s\n' "$3" >> "$home/restores"
    if [ -f "$home/$2" ]; then cp "$home/$2" "$3/kotori-index.json"; fi
    ;;
  *) echo "unexpected $1 $2" >&2; exit 1 ;;
esac
"#,
    );
    let engine = Kopia::with_binary(binary, SyncConfig::default(), Keyring::memory())
        .with_home(&home)
        .with_local_repository(scratch.path().join("repo"));
    std::fs::create_dir(&home).unwrap();
    let write = |name, body| std::fs::write(home.join(name), body).unwrap();
    let read_strict = || engine.read_index_strict(&work);

    write("fail-connect", "");
    let error = read_strict().await.unwrap_err().to_string();
    assert!(
        error.contains("connect denied") && !error.contains("建仓库"),
        "{error}"
    );
    std::fs::remove_file(home.join("fail-connect")).unwrap();
    let error = read_strict().await.unwrap_err().to_string();
    assert!(error.contains("snapshot list"), "{error}");
    write("list", "[]");
    assert!(read_strict().await.unwrap().is_empty());
    write("list", r#"[{"id":"main-id","tags":{"tag:kind":"index"}}]"#);
    let error = read_strict().await.unwrap_err().to_string();
    assert!(error.contains("槽位"), "{error}");

    write(
        "list",
        r#"[
        {"id":"main-id","startTime":"2026-09-23T10:15:00Z","tags":{"tag:kind":"index","tag:index":"main"}},
        {"id":"delta-id","startTime":"2026-09-23T10:15:01Z","tags":{"tag:kind":"index","tag:index":"a-20260923T101500123Z.json"}}
    ]"#,
    );
    let error = read_strict().await.unwrap_err().to_string();
    assert!(
        error.contains("main") && error.contains("kotori-index.json"),
        "{error}"
    );
    assert!(engine.read_index(&work).await.unwrap().is_empty());

    write("main-id", r#"{"format":2,"updated":"main"}"#);
    write("delta-id", r#"{"format":99,"updated":"delta"}"#);
    let error = read_strict().await.unwrap_err().to_string();
    assert!(
        error.contains("a-20260923T101500123Z.json") && error.contains("99"),
        "{error}"
    );
    write("delta-id", r#"{"format":1,"updated":"delta"}"#);
    write("restores", "");
    let (strict, legacy) = tokio::join!(read_strict(), engine.read_index(&work));
    for bundle in [strict.unwrap(), legacy.unwrap()] {
        assert_eq!(bundle.main.unwrap().updated, "main");
        assert_eq!(bundle.deltas[0].1.updated, "delta");
    }
    let paths = std::fs::read_to_string(home.join("restores")).unwrap();
    assert_eq!(paths.lines().count(), 4);
    assert_eq!(
        paths
            .lines()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        4
    );
    assert_eq!(std::fs::read_dir(work).unwrap().count(), 0);
}

#[tokio::test]
#[ignore = "需要真 kopia：设 KOTORI_KOPIA 指向它再跑 --ignored"]
async fn strict_kopia_reads_another_clients_changes_and_fails_when_repository_is_gone() {
    let scratch = ScratchDir::new(&std::env::temp_dir()).unwrap();
    let repo = scratch.path().join("repo");
    let work = scratch.path().join("work");
    let binary = std::env::var_os("KOTORI_KOPIA").expect("设 KOTORI_KOPIA 指向 kopia 可执行文件");
    let engine = |name: &str| {
        Kopia::with_binary(
            std::path::PathBuf::from(&binary),
            SyncConfig::default(),
            Keyring::memory(),
        )
        .with_home(scratch.path().join(name))
        .with_local_repository(&repo)
    };
    let writer = engine("writer");
    writer.check().await.unwrap();
    let reader = engine("reader");
    assert!(reader.read_index_strict(&work).await.unwrap().is_empty());

    let delta = "writer-20260923T101500123Z.json";
    let index = CloudIndex::delta(Vec::new());
    writer
        .write_index_delta(delta, &index, &work)
        .await
        .unwrap();
    let read = reader.read_index_strict(&work).await.unwrap();
    assert_eq!(read.deltas, vec![(delta.to_string(), index)]);
    std::fs::rename(&repo, scratch.path().join("repo-moved")).unwrap();
    assert!(reader.read_index_strict(&work).await.is_err());
}

#[tokio::test]
#[ignore = "需要真 kopia：设 KOTORI_KOPIA 指向它再跑 --ignored"]
async fn strict_kopia_versions_see_a_second_clients_uploads_and_report_read_failure() {
    use crate::sync::SaveTarget;
    use std::path::PathBuf;
    use std::time::Duration;

    let scratch = ScratchDir::new(&std::env::temp_dir()).unwrap();
    let root = scratch.path();
    let repo = root.join("repo");
    let work = root.join("work");
    let binary = std::env::var_os("KOTORI_KOPIA").expect("设 KOTORI_KOPIA 指向 kopia 可执行文件");
    let engine = |name: &str| {
        Kopia::with_binary(
            PathBuf::from(&binary),
            SyncConfig::default(),
            Keyring::memory(),
        )
        .with_home(root.join(name))
        .with_local_repository(&repo)
    };
    let reader = engine("reader");
    let writer = engine("writer");
    writer.check().await.unwrap();
    assert!(
        reader
            .version_infos_strict("game", &work)
            .await
            .unwrap()
            .is_empty()
    );

    let saves = root.join("saves");
    std::fs::create_dir(&saves).unwrap();
    std::fs::write(saves.join("save.dat"), b"new save").unwrap();
    let targets = [SaveTarget {
        presence_root: None,
        root_rules: None,
        key: "savedata".into(),
        configured: "saves".into(),
        local: saves,
        exclude: Vec::new(),
    }];
    let stamp = "20260923T101500123Z-aabbccdd";
    let timeout = Duration::from_secs(60);
    let missing = SaveTarget {
        presence_root: None,
        root_rules: None,
        key: "missing".into(),
        configured: "missing".into(),
        local: root.join("missing"),
        exclude: Vec::new(),
    };
    let incomplete = [targets[0].clone(), missing];
    let error = writer
        .send(
            "game",
            stamp,
            &incomplete,
            None,
            &root.join("partial"),
            timeout,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("missing"));
    assert!(
        reader
            .version_infos_strict("game", &work)
            .await
            .unwrap()
            .is_empty()
    );
    writer
        .send("game", stamp, &targets, None, &work, timeout)
        .await
        .unwrap();

    let listed = reader.version_infos_strict("game", &work).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, stamp);
    assert!(listed[0].size > 0);
    let restored = root.join("restored");
    reader
        .fetch("game", stamp, &restored, timeout)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(restored.join("savedata/save.dat")).unwrap(),
        b"new save"
    );

    std::fs::rename(&repo, root.join("repo-moved")).unwrap();
    let error = reader
        .version_infos_strict("game", &work)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("snapshot list"), "{error}");
}
