//! `archive` 的单测：打包 → 清单 → 解包 → 合并判定。
//!
//! 这些测试全部在临时目录里跑，不碰网络、不碰 rclone。最要紧的是最后两条：
//! "本机更新过的文件不会被旧包盖掉"和"本机独有的文件不会被删"——那是 ADR-012
//! 的命根子，从前由 `rclone --update` 保证，现在由我们的 [`plan`] 保证。

use std::path::{Path, PathBuf};

use super::gather::excluded_by;
use super::unpack::{Limits, extract_with, parse_manifest, read_manifest};
use super::*;
use crate::sync::SaveTarget;

fn temp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "kotori-archive-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn target(key: &str, local: &Path) -> SaveTarget {
    SaveTarget {
        presence_root: None,
        root_rules: None,
        key: key.to_string(),
        configured: key.to_string(),
        local: local.to_path_buf(),
        exclude: Vec::new(),
    }
}

fn write(dir: &Path, relative: &str, body: &str) {
    let path = dir.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn now() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339("2026-09-15T12:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc)
}

fn entry(key: &str, path: &str, size: u64, mtime_ms: i64) -> Entry {
    Entry {
        key: key.to_string(),
        path: path.to_string(),
        size,
        mtime_ms,
    }
}

fn manifest(entries: Vec<Entry>) -> Manifest {
    Manifest {
        format: DIRECTORY_FORMAT,
        created: "2026-09-15T12:00:00Z".to_string(),
        locations: Vec::new(),
        identity: None,
        digest: None,
        save_paths: None,
        entries,
    }
}

#[test]
fn a_packed_save_comes_back_with_its_contents_and_its_times() {
    let dir = temp("roundtrip");
    let saves = dir.join("saves");
    write(&saves, "save01.sav", "one");
    write(&saves, "nested/save02.sav", "two");
    let zip = dir.join("v.zip");

    let report = pack(&zip, &[target("rel-savedata", &saves)], now(), None).unwrap();
    assert_eq!(report.entries.len(), 2);
    assert_eq!(report.locations, vec!["rel-savedata".to_string()]);
    assert!(report.missing.is_empty());
    assert_eq!(report.entries[0].path, "nested/save02.sav");
    assert_eq!(report.entries[0].size, 3);

    let into = dir.join("out");
    let manifest = extract(&zip, &into).unwrap();
    assert_eq!(manifest, read_manifest(&zip).unwrap());
    assert_eq!(manifest.created, "2026-09-15T12:00:00Z");
    assert_eq!(
        std::fs::read_to_string(into.join("rel-savedata/save01.sav")).unwrap(),
        "one"
    );
    assert_eq!(
        std::fs::read_to_string(into.join("rel-savedata/nested/save02.sav")).unwrap(),
        "two"
    );
    // 时间按清单盖回去：zip 自带的时间戳只有 2 秒精度，用它判"谁新"会在往返
    // 一次之后失真——这正是"取回云端新存档"这条路最怕的事。
    let packed = into.join("rel-savedata/save01.sav");
    let restored = mtime_ms(&std::fs::metadata(&packed).unwrap());
    assert_eq!(restored, manifest.entries[1].mtime_ms);

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn packing_reports_locations_that_are_not_on_this_machine() {
    let dir = temp("missing");
    let present = dir.join("here");
    std::fs::create_dir_all(&present).unwrap();
    let zip = dir.join("v.zip");

    let report = pack(
        &zip,
        &[
            target("rel-here", &present),
            target("win-appdata", &dir.join("elsewhere")),
        ],
        now(),
        None,
    )
    .unwrap();

    // 位置在、但一个文件都没有：也要算进这一版，否则恢复时会被当成"云端没有"。
    assert_eq!(report.locations, vec!["rel-here".to_string()]);
    assert_eq!(report.missing, vec!["win-appdata".to_string()]);
    assert!(report.entries.is_empty());

    let manifest = read_manifest(&zip).unwrap();
    assert!(manifest.has_location("rel-here"));
    assert!(!manifest.has_location("win-appdata"));

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn exclusions_still_work_without_rclone() {
    // 从前这条规则是 `rclone --exclude` 的活，改成一版一包之后必须自己保证。
    let patterns = vec!["*.log".to_string(), "cache/".to_string(), "  ".to_string()];
    assert!(excluded_by(&patterns, "debug.log"));
    assert!(excluded_by(&patterns, "nested/deep/debug.log"));
    assert!(!excluded_by(&patterns, "save01.sav"));
    assert!(!excluded_by(&patterns, "log/debug.txt"));
    // 带 `/` 的模式匹配整条路径，`*` 不跨分隔符。
    assert!(excluded_by(&["logs/*".to_string()], "logs/x.txt"));
    assert!(!excluded_by(&["logs/*".to_string()], "logs/sub/x.txt"));
    // 空白模式不是"排除一切"。
    assert!(!excluded_by(&patterns, "save02.sav"));

    let dir = temp("exclude");
    let saves = dir.join("saves");
    write(&saves, "save01.sav", "1");
    write(&saves, "debug.log", "noise");
    let mut target = target("rel-savedata", &saves);
    target.exclude = vec!["*.log".to_string()];
    let zip = dir.join("v.zip");

    let report = pack(&zip, &[target], now(), None).unwrap();
    assert_eq!(report.entries.len(), 1);
    assert_eq!(report.excluded, 1);
    assert_eq!(report.entries[0].path, "save01.sav");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn an_automatic_pull_never_overwrites_a_newer_local_save() {
    let dir = temp("newer");
    let saves = dir.join("saves");
    std::fs::create_dir_all(&saves).unwrap();
    write(&saves, "older-than-cloud.sav", "local");
    write(&saves, "newer-than-cloud.sav", "local");
    write(&saves, "only-local.sav", "local");

    let local_meta = std::fs::metadata(saves.join("newer-than-cloud.sav")).unwrap();
    let cloud = manifest(vec![
        // 云端更新：该取。
        entry("rel-savedata", "older-than-cloud.sav", 99, i64::MAX),
        // 本机更新：不许动（这就是"上一次上传失败，本机才是最新的"那一幕）。
        entry("rel-savedata", "newer-than-cloud.sav", 1, 1),
        // 本机没有：取回来。
        entry("rel-savedata", "absent-locally.sav", 5, i64::MAX),
    ]);
    assert!(mtime_ms(&local_meta) > 1);

    let merged = plan(&cloud, &[target("rel-savedata", &saves)], Merge::Newer).unwrap();
    let taken: Vec<&str> = merged.take.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(taken, vec!["older-than-cloud.sav", "absent-locally.sav"]);
    assert_eq!(merged.kept.len(), 1);
    assert_eq!(merged.kept[0].path, "newer-than-cloud.sav");

    // 本机独有的文件只被列出来，绝不删。
    assert_eq!(
        merged.extras,
        vec!["rel-savedata/only-local.sav".to_string()]
    );
    let empty = plan(
        &manifest(Vec::new()),
        &[target("rel-savedata", &saves)],
        Merge::Newer,
    )
    .unwrap();
    assert_eq!(
        empty.extras,
        vec![
            "rel-savedata/newer-than-cloud.sav".to_string(),
            "rel-savedata/older-than-cloud.sav".to_string(),
            "rel-savedata/only-local.sav".to_string(),
        ]
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn the_same_file_written_twice_is_compared_by_size() {
    let dir = temp("same");
    let saves = dir.join("saves");
    write(&saves, "save.sav", "12345");
    let meta = std::fs::metadata(saves.join("save.sav")).unwrap();
    let stamp = mtime_ms(&meta);

    // 时间一样、大小一样 ⇒ 没必要再写一遍。
    let same = manifest(vec![entry("rel-savedata", "save.sav", 5, stamp)]);
    let merged = plan(&same, &[target("rel-savedata", &saves)], Merge::Newer).unwrap();
    assert!(merged.take.is_empty());
    assert_eq!(merged.kept.len(), 1);

    // 时间一样、大小不同 ⇒ 云端那次写入更晚（同一个时间戳分不出先后）。
    let changed = manifest(vec![entry("rel-savedata", "save.sav", 6, stamp)]);
    let merged = plan(&changed, &[target("rel-savedata", &saves)], Merge::Newer).unwrap();
    assert_eq!(merged.take.len(), 1);

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_manual_restore_lays_the_whole_package_back_down() {
    let dir = temp("restore");
    let saves = dir.join("saves");
    write(&saves, "save.sav", "local-and-newer");
    write(&saves, "extra.sav", "local-only");

    let cloud = manifest(vec![entry("rel-savedata", "save.sav", 1, 1)]);
    let merged = plan(&cloud, &[target("rel-savedata", &saves)], Merge::Replace).unwrap();

    // 用户点了"恢复"：以云端为准，本机更新的也盖掉。
    assert_eq!(merged.take.len(), 1);
    assert!(merged.kept.is_empty());
    // 但本机多出来的那个文件不会被删，只报给用户看。
    assert_eq!(merged.extras, vec!["rel-savedata/extra.sav".to_string()]);

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_package_that_tries_to_escape_its_directory_is_refused() {
    assert!(safe_rel("saves/save.sav"));
    assert!(!safe_rel(""));
    assert!(!safe_rel("/etc/passwd"));
    assert!(!safe_rel("../escape"));
    assert!(!safe_rel("a/../../b"));
    assert!(!safe_rel("a\\b"));
    assert!(!safe_rel("a//b"));

    // Windows 盘符（SC-04）：每一段都"干净"，但 `PathBuf::push` 遇到前缀会**替换**
    // 基路径 —— `存档目录.join("C:/Windows/x")` 就是 `C:/Windows/x`。Linux 上跑不出来。
    assert!(!safe_rel("C:/Windows/System32/x.dll"));
    assert!(!safe_rel("c:x"));
    assert!(!safe_rel("D:/"));
    // Linux 的普通目录包兼容本地带冒号文件名；Windows 拒绝设备/数据流路径。
    assert_eq!(safe_rel("saves/save:01.dat"), !cfg!(windows));
    assert_eq!(safe_rel("a/b:c"), !cfg!(windows));

    // 存档位置的 key 只许是单段的 `[a-z0-9_-]`(那正是 `save_key` 的产出)。不校验也不会
    // 出事(key 匹配不上任何本机位置),但那份安全是跨模块的隐式约定,得有测试守着。
    assert!(safe_key("rel-savedata"));
    assert!(safe_key("win-appdata_game_2024"));
    assert!(!safe_key(""));
    assert!(!safe_key("../evil"));
    assert!(!safe_key("a/b"));
    assert!(!safe_key("a\\b"));
    assert!(!safe_key("Rel-Savedata"), "大写不是我们产出的形状");

    let dir = temp("escape");
    let saves = dir.join("saves");
    std::fs::create_dir_all(&saves).unwrap();
    let cloud = manifest(vec![entry("rel-savedata", "../escaped.sav", 1, 1)]);
    let error = plan(&cloud, &[target("rel-savedata", &saves)], Merge::Replace).unwrap_err();
    assert!(error.contains("不安全"), "{error}");

    // 同一个包、把穿越挪到 **key** 上:也必须当场拒绝,而不是"匹配不上就跳过"。
    let cloud = manifest(vec![entry("../../evil", "save.sav", 1, 1)]);
    let error = plan(&cloud, &[target("rel-savedata", &saves)], Merge::Replace).unwrap_err();
    assert!(error.contains("不安全"), "{error}");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_manifest_from_a_newer_kotori_is_refused_rather_than_guessed() {
    let text = format!(
        r#"{{"format":{}, "created":"2026-09-15T12:00:00Z", "entries":[]}}"#,
        FORMAT + 1
    );
    let error = parse_manifest(&text).unwrap_err();
    assert!(error.contains("更新版本"), "{error}");

    let error = parse_manifest("not json").unwrap_err();
    assert!(error.contains("JSON"), "{error}");

    // 老包没有 `locations`：位置从条目里推出来，不能因此当成"空的"。
    let legacy = r#"{"format":1,"created":"2026-09-15T12:00:00Z",
        "entries":[{"key":"rel-a","path":"x.sav","size":1,"mtime_ms":5}]}"#;
    let manifest = parse_manifest(legacy).unwrap();
    assert!(manifest.has_location("rel-a"));
    assert!(!manifest.has_location("rel-b"));
}

/// 格式兼容（PLATFORMS.md §6.1(e)）：**继续接受格式 2**（那时 `digest` 是 `None`），
/// 只拒绝比本机新的；普通目录新打包仍是格式 3。
#[test]
fn a_manifest_from_format_two_still_reads_but_has_no_digest() {
    assert_eq!(DIRECTORY_FORMAT, 3, "普通目录继续使用带 digest 的旧格式");

    // 一份格式 2 的包：有 identity，没有 digest。
    let older = r#"{"format":2,"created":"2026-09-15T12:00:00Z","locations":["rel-a"],
        "identity":{"cloud_id":"c1","machine_id":null,"fingerprint":null,"locations":["rel-a"]},
        "entries":[{"key":"rel-a","path":"x.sav","size":1,"mtime_ms":5}]}"#;
    let manifest = parse_manifest(older).unwrap();
    assert_eq!(manifest.format, 2);
    assert_eq!(manifest.digest, None, "老包没有内容值 —— 当不知道，不猜");
    assert!(manifest.has_location("rel-a"));

    // 比本机新的格式照样当场拒绝（这条不改）。
    let future = format!(
        r#"{{"format":{}, "created":"2026-09-15T12:00:00Z", "entries":[]}}"#,
        FORMAT + 1
    );
    let error = parse_manifest(&future).unwrap_err();
    assert!(error.contains("更新版本"), "{error}");
}

/// 打包写出来的清单：格式是 3、带着内容值，而且**与单独算一遍 digest 的结果一致**
/// （两条路必须是同一个值，否则 §6.5 第 3 步的核对永远过不去）。
#[test]
fn packing_writes_the_directory_format_and_the_same_digest_as_a_standalone_run() {
    let dir = temp("digest-written");
    let saves = dir.join("saves");
    write(&saves, "save01.sav", "one");
    write(&saves, "nested/save02.sav", "two");
    let targets = vec![target("rel-savedata", &saves)];
    let zip = dir.join("v.zip");

    let report = pack(&zip, &targets, now(), None).unwrap();
    let expected = local_digest(&targets).unwrap();

    assert_eq!(report.digest, expected, "打包顺手算的必须与单独算的一样");
    assert_eq!(report.digest.len(), DIGEST_HEX_LEN, "{}", report.digest);

    let manifest = read_manifest(&zip).unwrap();
    assert_eq!(manifest.format, DIRECTORY_FORMAT);
    assert_eq!(manifest.digest.as_deref(), Some(expected.as_str()));
    // 形状对：`skip_serializing_if` 不许把它省掉（省掉就等于"这一版没有内容值"）。
    let raw = serde_json::to_string(&manifest).unwrap();
    assert!(raw.contains("\"digest\""), "{raw}");

    // 内容一样、换个位置 key ⇒ 清单里的内容值也不变（跨机器可比）。
    let renamed = vec![target("本来叫别的名字", &saves)];
    let other = dir.join("other.zip");
    let other_report = pack(&other, &renamed, now(), None).unwrap();
    assert_eq!(other_report.digest, expected);

    // 内容变了 ⇒ 值变。
    write(&saves, "save01.sav", "one!");
    let changed = local_digest(&targets).unwrap();
    assert_ne!(changed, expected);

    // 一个文件都没有：照样是同一个算法算出来的值（空字节流的 BLAKE2b-256），不是
    // "没有值" —— 判定表第 12 格（本机为空）就靠这一条。
    let missing_zip = dir.join("missing.zip");
    let nothing = pack(
        &missing_zip,
        &[target("rel-savedata", &dir.join("nowhere"))],
        now(),
        None,
    )
    .unwrap();
    assert_eq!(
        nothing.digest, "0e5751c026e543b2e8ab2eb06099daa1d1e5df47778f7787faab45cdf12fe3a8",
        "空集合也走同一个算法"
    );
    assert!(nothing.locations.is_empty(), "位置不在本机 ⇒ 没进这一版");

    std::fs::remove_dir_all(&dir).ok();
}

/// 护栏一：包内成员太多（GAP-5）。上限调到 1，两个成员就该被拒 —— 真实上限是
/// 20000，测试里造不出那种包，所以护栏本身做成可注入的（见 `unpack::Limits`）。
#[test]
fn a_package_with_too_many_members_is_refused() {
    let dir = temp("too-many");
    let saves = dir.join("saves");
    write(&saves, "a.sav", "one");
    write(&saves, "b.sav", "two");
    let zip = dir.join("v.zip");
    pack(&zip, &[target("rel-savedata", &saves)], now(), None).unwrap();

    let limits = Limits {
        entries: 1,
        ..Limits::default()
    };
    let error = extract_with(&zip, &dir.join("out"), limits).unwrap_err();
    assert!(error.contains("条目太多"), "{error}");

    std::fs::remove_dir_all(&dir).ok();
}

/// 护栏二：单个成员写出的字节超过上限（GAP-5）。按**实际写出的字节**记账，
/// 不信条目自己声明的尺寸 —— 包是远端来的。
#[test]
fn a_member_over_the_file_limit_is_refused() {
    let dir = temp("too-big");
    let saves = dir.join("saves");
    write(&saves, "a.sav", "0123456789");
    let zip = dir.join("v.zip");
    pack(&zip, &[target("rel-savedata", &saves)], now(), None).unwrap();

    let limits = Limits {
        file_bytes: 4,
        ..Limits::default()
    };
    let error = extract_with(&zip, &dir.join("out"), limits).unwrap_err();
    assert!(error.contains("超过单个文件的上限"), "{error}");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_package_over_the_total_byte_limit_is_refused() {
    let dir = temp("too-large-total");
    let saves = dir.join("saves");
    write(&saves, "a.sav", "one");
    write(&saves, "b.sav", "two");
    let zip = dir.join("v.zip");
    pack(&zip, &[target("rel-savedata", &saves)], now(), None).unwrap();

    let limits = Limits {
        file_bytes: 1024 * 1024,
        total_bytes: 1,
        ..Limits::default()
    };
    let error = extract_with(&zip, &dir.join("out"), limits).unwrap_err();
    assert!(error.contains("总量超过上限"), "{error}");

    std::fs::remove_dir_all(&dir).ok();
}
