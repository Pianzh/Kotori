//! 通过真实 daemon RPC 验证根目录白名单。假 rclone 只替代对象存储。

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::fixture::Fixture;
use crate::helpers::{cloud_packages, rclone_calls};
use crate::sync_background::{finish_scan, stop};
use crate::sync_launch::{baseline_bytes, fingerprint_of, make_game_with_exe};

const EXE_NAME: &str = "root-whitelist-fixture.exe";
const EXE_BYTES: &[u8] = b"\x7fELF root whitelist IPC fixture";

fn rule(kind: &str, path: &str) -> Value {
    json!({"kind": kind, "path": path})
}

fn whitelist(rules: &[Value]) -> Value {
    json!([{"kind": "root_whitelist", "path": ".", "rules": rules}])
}

fn set_save_paths(fixture: &Fixture, id: &str, paths: &Value) {
    let mut params = json!({"id": id, "save_paths": paths});
    if let Some(rules) = save_paths(fixture, id)[0].get("rules") {
        params["expected_root_rules"] = rules.clone();
    }
    let response = fixture.rpc("game.update", params);
    assert_eq!(response["result"]["success"], true, "{response}");
}

fn save_paths(fixture: &Fixture, id: &str) -> Value {
    let response = fixture.rpc("game.list", json!({}));
    response["result"]["games"]
        .as_array()
        .unwrap_or_else(|| panic!("{response}"))
        .iter()
        .find(|game| game["id"] == id)
        .unwrap_or_else(|| panic!("{id}: {response}"))["save_paths"]
        .clone()
}

fn add_game(fixture: &Fixture, name: &str) -> (String, PathBuf) {
    let response = fixture.rpc("game.update", json!({"id": "demo", "sync_enabled": false}));
    assert_eq!(response["result"]["success"], true, "{response}");
    let (id, saves, _) = make_game_with_exe(fixture, name, EXE_NAME, EXE_BYTES);
    let response = fixture.rpc("game.update", json!({"id": id, "auto_watch": false}));
    assert_eq!(response["result"]["success"], true, "{response}");
    (id, saves.parent().unwrap().to_path_buf())
}

fn upload(fixture: &Fixture, id: &str) {
    let response = fixture.rpc("sync.now", json!({"id": id}));
    assert_eq!(response["result"]["ok"], true, "{response}");
    assert_eq!(
        response["result"]["games"][0]["locations"][0]["action"], "uploaded",
        "{response}"
    );
}

fn package_files(path: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut archive = zip::ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
    let mut files = BTreeMap::new();
    for index in 0..archive.len() {
        let mut member = archive.by_index(index).unwrap();
        if member.is_dir() || member.name() == "kotori-manifest.json" {
            continue;
        }
        // ZIP 在相对游戏路径外还套了一层存档位置名；不绑定其具体键名。
        let (_, relative) = member.name().split_once('/').unwrap();
        let relative = relative.to_owned();
        let mut bytes = Vec::new();
        member.read_to_end(&mut bytes).unwrap();
        assert!(
            files.insert(relative.clone(), bytes).is_none(),
            "{relative}"
        );
    }
    files
}

#[test]
fn root_whitelist_config_survives_restart_and_rejects_invalid_updates() {
    let mut fixture = Fixture::new("root-cfg");
    let remote = fixture.enable_fake_sync(true);
    fixture.start();
    let (id, root) = add_game(&fixture, "Root Config");

    // 真正从旧 TOML 字符串读进来的位置，以及旧 IPC 字符串格式都照常工作。
    let legacy = save_paths(&fixture, "demo");
    assert_eq!(legacy[0]["path"], "/games/demo/save", "{legacy}");
    let ordinary = root.join("savedata/legacy.dat");
    fs::write(&ordinary, b"legacy bytes\0\xff").unwrap();
    upload(&fixture, &id);
    fs::remove_file(&ordinary).unwrap();
    let response = fixture.rpc("sync.restore", json!({"id": id}));
    assert_eq!(response["result"]["ok"], true, "{response}");
    assert_eq!(fs::read(ordinary).unwrap(), b"legacy bytes\0\xff");

    let packages = remote.join("games").join(&id);
    let before = cloud_packages(&packages);
    set_save_paths(
        &fixture,
        &id,
        &whitelist(&[rule("numbered", "SAVE{数字}.DAT")]),
    );
    fixture.rpc("sync.now", json!({"id": id}));
    assert_eq!(cloud_packages(&packages), before, "整个位置零命中不能上传");

    fs::write(root.join("progress.dat"), b"required save").unwrap();
    fs::create_dir(root.join("slots")).unwrap();
    let paths = whitelist(&[
        rule("file", "progress.dat"),
        rule("folder", "slots"),
        rule("numbered", "SAVE{数字}.DAT"),
    ]);
    set_save_paths(&fixture, &id, &paths);
    let saved = save_paths(&fixture, &id);
    assert_eq!(saved.as_array().unwrap().len(), 1, "{saved}");
    assert_eq!(saved[0]["kind"], "root_whitelist", "{saved}");
    assert_eq!(saved[0]["path"], ".", "{saved}");
    let rules = saved[0]["rules"].as_array().unwrap();
    assert_eq!(rules.len(), 3, "{saved}");
    for expected in paths[0]["rules"].as_array().unwrap() {
        assert!(rules.contains(expected), "缺少 {expected}：{saved}");
    }

    let outside = fixture.dir.join("escape.dat");
    fs::write(&outside, b"existing but out of scope").unwrap();
    let invalid = [
        whitelist(&[rule("file", "../escape.dat")]),
        whitelist(&[rule("folder", ".")]),
        whitelist(&[rule("file", outside.to_str().unwrap())]),
        whitelist(&[rule("file", r"C:\outside.dat")]),
        whitelist(&[rule("numbered", "SAVE*.DAT")]),
        json!([{"kind": "root_whitelist", "path": "slots", "rules": paths[0]["rules"]}]),
        json!([paths[0], "savedata"]),
    ];
    for paths in invalid {
        let response = fixture.rpc(
            "game.update",
            json!({"id": id, "save_paths": paths, "expected_root_rules": rules}),
        );
        assert!(response["error"].is_object(), "接受了 {paths}：{response}");
        assert_eq!(save_paths(&fixture, &id), saved, "拒绝后内存配置应原样保留");
    }
    stop(&mut fixture);
    fixture.start();
    assert_eq!(save_paths(&fixture, &id), saved);
    assert_eq!(save_paths(&fixture, "demo"), legacy);
}

#[test]
fn root_whitelist_packages_exact_bytes_and_filters_historical_restore() {
    let mut fixture = Fixture::new("root-zip");
    let remote = fixture.enable_fake_sync(true);
    fixture.start();
    let (id, root) = add_game(&fixture, "Root Archive");
    let rules = [
        rule("file", "progress.dat"),
        rule("folder", "slots"),
        rule("numbered", "SAVE{数字}.DAT"),
        rule("file", "retired.dat"),
    ];
    fs::create_dir_all(root.join("slots/nested")).unwrap();
    let included: [(&str, &[u8]); 6] = [
        ("progress.dat", b"progress\0\xff"),
        ("slots/nested/中文.dat", b"nested\x80"),
        ("slots/nested/tool.EXE", b"file inside an allowed directory"),
        ("SAVE1.DAT", b"one digit"),
        ("SAVE042.DAT", b"many digits"),
        ("retired.dat", b"old cloud value"),
    ];
    for (path, bytes) in included {
        fs::write(root.join(path), bytes).unwrap();
    }
    let excluded = [
        "SAVE.DAT",
        "SAVE１.DAT",
        "SAVE1x.DAT",
        "SAVE1.DAT.bak",
        "progress.dat.bak",
        "savedata/SAVE7.DAT",
        "engine.pak",
    ];
    for path in excluded {
        fs::write(root.join(path), b"outside whitelist").unwrap();
    }
    // 旧配置允许整个游戏目录打包；用真实旧包验证恢复端的约束。
    set_save_paths(&fixture, &id, &json!(["."]));
    upload(&fixture, &id);
    let packages = remote.join("games").join(&id);
    let legacy = cloud_packages(&packages);
    assert_eq!(legacy.len(), 1, "{legacy:?}");
    let legacy_files = package_files(&packages.join(&legacy[0]));
    for path in ["engine.pak", EXE_NAME] {
        assert!(legacy_files.contains_key(path), "旧包确实包含 {path}");
    }

    set_save_paths(&fixture, &id, &whitelist(&rules));
    upload(&fixture, &id);
    let names = cloud_packages(&packages);
    assert_eq!(names.len(), 2, "{names:?}");
    let whitelist_package = packages.join(&names[1]);
    assert_eq!(
        package_files(&whitelist_package),
        BTreeMap::from_iter(included.map(|(path, bytes)| (path.to_owned(), bytes.to_vec())))
    );
    let original_package = fs::read(&whitelist_package).unwrap();

    // 单独登记的文件缺失时，即使目录和编号规则仍有命中，也不能上传不完整的备份。
    fs::remove_file(root.join("progress.dat")).unwrap();
    let response = fixture.rpc("sync.now", json!({"id": id}));
    assert_eq!(response["result"]["ok"], false, "{response}");
    assert_eq!(cloud_packages(&packages), names);
    fs::write(root.join("progress.dat"), b"temporary local value").unwrap();

    // 移出名单后，本机文件和旧包都应仍在。旧包确实含该文件，恢复才能验到过滤。
    fs::write(root.join("retired.dat"), b"local value to preserve").unwrap();
    set_save_paths(&fixture, &id, &whitelist(&rules[..3]));
    assert_eq!(
        fs::read(root.join("retired.dat")).unwrap(),
        b"local value to preserve"
    );
    for (path, _) in &included[..5] {
        fs::remove_file(root.join(path)).unwrap();
    }
    let version = names[1].strip_suffix(".zip").unwrap();
    let response = fixture.rpc("sync.restore", json!({"id": id, "version": version}));
    assert_eq!(response["result"]["ok"], true, "{response}");
    for (path, bytes) in &included[..5] {
        assert_eq!(&fs::read(root.join(path)).unwrap(), bytes, "{path}");
    }
    for path in excluded {
        assert_eq!(
            fs::read(root.join(path)).unwrap(),
            b"outside whitelist",
            "{path}"
        );
    }
    assert_eq!(fs::read(root.join(EXE_NAME)).unwrap(), EXE_BYTES);
    assert_eq!(
        fs::read(root.join("retired.dat")).unwrap(),
        b"local value to preserve"
    );

    // 本机字节特意和旧包不同，确保旧包不能写回名单外的游戏程序和资源。
    for path in ["engine.pak", EXE_NAME] {
        fs::write(root.join(path), b"preserve installed bytes").unwrap();
    }
    fs::remove_file(root.join("progress.dat")).unwrap();
    let legacy_stamp = legacy[0].strip_suffix(".zip").unwrap();
    let response = fixture.rpc("sync.restore", json!({"id": id, "version": legacy_stamp}));
    assert_eq!(response["result"]["ok"], true, "{response}");
    assert_eq!(
        fs::read(root.join("progress.dat")).unwrap(),
        b"progress\0\xff"
    );
    for path in ["engine.pak", EXE_NAME] {
        assert_eq!(
            fs::read(root.join(path)).unwrap(),
            b"preserve installed bytes",
            "{path}"
        );
    }
    assert_eq!(cloud_packages(&packages), names);
    assert_eq!(fs::read(whitelist_package).unwrap(), original_package);
}

#[test]
fn rule_only_changes_upload_on_one_side_and_conflict_on_both_sides() {
    let mut a = Fixture::new("root-rules-a");
    let remote = a.enable_fake_sync(true);
    a.start();
    let (id_a, root_a) = add_game(&a, "Root Original");
    let rules = [
        rule("file", "progress.dat"),
        rule("numbered", "SAVE{数字}.DAT"),
        rule("numbered", "FUTURE{数字}.DAT"),
    ];
    let common = whitelist(&rules);
    let save_a = root_a.join("progress.dat");
    fs::write(&save_a, b"first version").unwrap();
    set_save_paths(&a, &id_a, &common);
    upload(&a, &id_a);

    let mut b = Fixture::new("root-rules-b");
    b.enable_fake_sync(true);
    b.share_bucket_with(&a);
    b.start();
    let (id_b, root_b) = add_game(&b, "Root Peer");
    let save_b = root_b.join("progress.dat");
    fs::write(&save_b, b"first version").unwrap();
    set_save_paths(&b, &id_b, &common);
    let pairing = b.rpc("sync.pairing", json!({}));
    assert_eq!(pairing["result"]["bound"], 1, "{pairing}");
    assert_eq!(finish_scan(&b, &id_b), json!([]));

    let packages = remote.join("games").join(&id_a);
    let first = cloud_packages(&packages);
    assert_eq!(first.len(), 1, "{first:?}");
    // 先真实自动下载一次，让 B 持有共同基线；重启清除上一轮索引的限频缓存。
    fs::write(&save_a, b"new common bytes\0\xff").unwrap();
    upload(&a, &id_a);
    stop(&mut b);
    b.start();
    fs::write(root_b.join("engine.pak"), b"keep local").unwrap();
    assert_eq!(finish_scan(&b, &id_b), json!([]));
    assert_eq!(fs::read(&save_b).unwrap(), b"new common bytes\0\xff");
    assert_eq!(fs::read(root_b.join("engine.pak")).unwrap(), b"keep local");
    assert_eq!(fs::read(root_b.join(EXE_NAME)).unwrap(), EXE_BYTES);

    let common_packages = cloud_packages(&packages);
    assert_eq!(common_packages.len(), 2, "{common_packages:?}");
    let reverse = [rules[2].clone(), rules[1].clone(), rules[0].clone()];
    set_save_paths(&b, &id_b, &whitelist(&reverse));
    assert_eq!(finish_scan(&b, &id_b), json!([]));
    assert_eq!(cloud_packages(&packages), common_packages, "仅重排不应上传");

    // 移除尚未匹配文件的规则只改变范围，不改变打包文件或它们的 mtime。
    let rules_b = whitelist(&rules[..2]);
    let before_b = fingerprint_of(&save_b);
    set_save_paths(&b, &id_b, &rules_b);
    assert_eq!(finish_scan(&b, &id_b), json!([]));
    let versions = cloud_packages(&packages);
    assert_eq!(versions.len(), 3, "仅本机规则变更应产生一版：{versions:?}");
    assert_eq!(&versions[..2], common_packages.as_slice());
    assert_eq!(
        package_files(&packages.join(&versions[2])),
        package_files(&packages.join(&versions[1]))
    );
    assert_eq!(fingerprint_of(&save_b), before_b);

    // A 尚在共同基线上，移除另一条没匹配文件的规则。两端都变化，不拉不传。
    set_save_paths(&a, &id_a, &whitelist(&[rules[0].clone(), rules[2].clone()]));
    stop(&mut a);
    a.start();
    let calls_before = rclone_calls(&a).len();
    let before_a = fingerprint_of(&save_a);
    let baseline_a = baseline_bytes(&a);
    let issues = finish_scan(&a, &id_a);
    assert_eq!(issues[0]["id"], id_a, "{issues}");
    assert_eq!(issues[0]["kind"], "conflict", "{issues}");
    assert_eq!(fingerprint_of(&save_a), before_a);
    assert_eq!(baseline_bytes(&a), baseline_a);
    assert_eq!(cloud_packages(&packages), versions);
    let calls = rclone_calls(&a);
    assert!(
        calls[calls_before..]
            .iter()
            .all(|call| !(call.starts_with("copyto ") && call.contains(".zip"))),
        "冲突不能传输存档包：{:?}",
        &calls[calls_before..]
    );

    // A 撤回本地规则改动后，只有云规则变化。下次同步应采用 B 的规则，不再产生一版。
    set_save_paths(&a, &id_a, &common);
    assert_eq!(finish_scan(&a, &id_a), json!([]));
    assert_eq!(save_paths(&a, &id_a), save_paths(&b, &id_b));
    assert_eq!(fs::read(&save_a).unwrap(), b"new common bytes\0\xff");
    assert_eq!(cloud_packages(&packages), versions);

    // B 可以上传自己的新范围，A 没登记的路径仍不能被自动取回覆盖。
    let outside_a = root_a.join("peer.dat");
    fs::write(&outside_a, b"keep my local file").unwrap();
    fs::write(root_b.join("peer.dat"), b"from the peer").unwrap();
    set_save_paths(
        &b,
        &id_b,
        &whitelist(&[rules[0].clone(), rules[1].clone(), rule("file", "peer.dat")]),
    );
    upload(&b, &id_b);
    let published = cloud_packages(&packages);
    assert_eq!(published.len(), 4, "{published:?}");
    assert_eq!(
        package_files(&packages.join(&published[3]))["peer.dat"],
        b"from the peer"
    );
    let authorized = save_paths(&a, &id_a);
    let baseline = baseline_bytes(&a);
    stop(&mut a);
    a.start();
    finish_scan(&a, &id_a);
    assert_eq!(fs::read(outside_a).unwrap(), b"keep my local file");
    assert_eq!(save_paths(&a, &id_a), authorized);
    assert_eq!(baseline_bytes(&a), baseline);
    assert_eq!(cloud_packages(&packages), published);
}
