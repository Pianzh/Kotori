use super::*;
use crate::sync::{SaveTarget, archive, scratch::ScratchDir};

fn temp() -> ScratchDir {
    ScratchDir::new(&std::env::temp_dir()).unwrap()
}

fn write(root: &Path, path: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, b"save").unwrap();
}

fn numbered(path: &str) -> RootSaveRule {
    RootSaveRule::Numbered { path: path.into() }
}

fn folder(path: &str) -> RootSaveRule {
    RootSaveRule::Folder { path: path.into() }
}

fn file(path: &str) -> RootSaveRule {
    RootSaveRule::File { path: path.into() }
}

fn target(root: &Path, rules: Option<Vec<RootSaveRule>>) -> SaveTarget {
    SaveTarget {
        presence_root: None,
        key: "rel-save".into(),
        configured: ".".into(),
        local: root.to_owned(),
        exclude: vec![],
        root_rules: rules,
    }
}

#[test]
fn numbered_matches_ascii_digits_of_any_length_only_in_the_named_directory() {
    let scratch = temp();
    let root = scratch.path();
    for path in [
        "data/save1.bin",
        "data/save00127.bin",
        "data/save.bin",
        "data/save１.bin",
        "data/save1.bin.bak",
        "data/nested/save2.bin",
        "save3.bin",
        "data/save-4.bin",
    ] {
        write(root, path);
    }
    assert_eq!(
        enumerate_root_save_rule(root, &numbered("data/save{数字}.bin")).unwrap(),
        ["data/save00127.bin", "data/save1.bin"]
    );
    assert_eq!(
        enumerate_root_save_rule(root, &numbered("save{数字}.bin")).unwrap(),
        ["save3.bin"]
    );
}

#[test]
fn zip_tree_digest_and_mtime_use_the_same_selection() {
    let scratch = temp();
    let dir = scratch.path();
    let root = dir.join("game");
    for path in [
        "data/save01",
        "data/sub/save02",
        "data/sub/helper.EXE",
        "database/cache",
        "other",
        "config.ini",
    ] {
        write(&root, path);
    }
    archive::apply_mtime(&root.join("database/cache"), 3_000_000_000_000).unwrap();
    archive::apply_mtime(&root.join("data/save01"), 2_000_000_000_000).unwrap();
    for path in ["data/sub/save02", "data/sub/helper.EXE", "config.ini"] {
        archive::apply_mtime(&root.join(path), 1_000_000_000_000).unwrap();
    }
    let targets = [target(
        &root,
        Some(vec![
            folder("data"),
            file("data/save01"),
            file("config.ini"),
            numbered("missing{数字}"),
        ]),
    )];
    let zip = archive::pack(&dir.join("archive.zip"), &targets, chrono::Utc::now(), None).unwrap();
    let tree_dir = dir.join("tree");
    let tree = archive::materialize(&tree_dir, &targets, chrono::Utc::now(), None).unwrap();
    let names: Vec<_> = tree
        .entries
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "config.ini",
            "data/save01",
            "data/sub/helper.EXE",
            "data/sub/save02"
        ]
    );
    zip.require_complete(&targets).unwrap();
    tree.require_complete(&targets).unwrap();
    assert_eq!(zip.entries, tree.entries);
    assert_eq!(zip.digest, tree.digest);
    assert_eq!(zip.digest, archive::local_digest(&targets).unwrap());
    assert_eq!(
        archive::local_mtime_ms(&targets).unwrap(),
        2_000_000_000_000
    );
    let manifest = archive::read_dir_manifest(&tree_dir).unwrap();
    archive::verify_unpacked(&tree_dir, &manifest, &zip.digest).unwrap();
    let mut forged = manifest;
    forged.entries[0].path = "database/cache".into();
    fs::write(
        tree_dir.join(archive::MANIFEST),
        serde_json::to_vec(&forged).unwrap(),
    )
    .unwrap();
    assert!(archive::read_dir_manifest(&tree_dir).is_err());
}

#[test]
fn a_missing_exact_rule_blocks_partial_upload_but_can_be_restored() {
    let scratch = temp();
    let root = scratch.path().join("game");
    write(&root, "slots/slot1.bin");
    let artifact = scratch.path().join("archive.zip");
    let now = chrono::Utc::now();
    for missing in [file("exact.sav"), folder("exact")] {
        let targets = [target(
            &root,
            Some(vec![numbered("slots/slot{数字}.bin"), missing]),
        )];
        let report = archive::pack(&artifact, &targets, now, None).unwrap();
        assert_eq!(report.entries.len(), 1);
        assert!(
            report
                .require_complete(&targets)
                .unwrap_err()
                .contains("必需")
        );
        assert!(archive::backup_digest(&targets).is_err());
        assert_eq!(archive::local_digest(&targets).unwrap(), report.digest);
        assert!(targets[0].restore_destination("outside").unwrap().is_none());
    }
    let targets = [target(
        &root,
        Some(vec![file("exact.sav"), folder("exact")]),
    )];
    assert!(
        targets[0]
            .restore_destination("exact.sav")
            .unwrap()
            .is_some()
    );
    assert!(
        targets[0]
            .restore_destination("exact/sub/new")
            .unwrap()
            .is_some()
    );
}

#[test]
fn historical_tree_is_filtered_and_a_new_machine_can_create_matched_files() {
    let scratch = temp();
    let cloud = scratch.path().join("cloud");
    for path in [
        "game.exe",
        "settings/game.cfg",
        "saves/slot1.bin",
        "saves/nested/slot22.bin",
    ] {
        write(&cloud, path);
    }
    let unpacked = scratch.path().join("unpacked");
    archive::materialize(&unpacked, &[target(&cloud, None)], chrono::Utc::now(), None).unwrap();
    let manifest = archive::read_dir_manifest(&unpacked).unwrap();
    let new_root = scratch.path().join("fresh/game");
    let targets = [target(
        &new_root,
        Some(vec![numbered("saves/slot{数字}.bin")]),
    )];
    let plan = archive::plan(&manifest, &targets, archive::Merge::Replace).unwrap();
    assert_eq!(
        plan.take
            .iter()
            .map(|entry| entry.path.as_str())
            .collect::<Vec<_>>(),
        ["saves/slot1.bin"]
    );
    assert!(plan.extras.is_empty());
    assert!(!new_root.exists());
    let report = archive::pack(
        &scratch.path().join("empty.zip"),
        &targets,
        chrono::Utc::now(),
        None,
    )
    .unwrap();
    assert!(report.require_complete(&targets).is_err());
}

#[cfg(unix)]
#[test]
fn links_cannot_be_read_or_selected_as_restore_destinations() {
    use std::os::unix::fs::symlink;

    let scratch = temp();
    let root = scratch.path().join("game");
    let outside = scratch.path().join("outside");
    write(&root, "saves/real");
    write(&outside, "foreign");
    symlink(&outside, root.join("saves/linked")).unwrap();
    symlink(outside.join("foreign"), root.join("saves/alias")).unwrap();
    symlink(&root, scratch.path().join("linked-root")).unwrap();
    assert_eq!(
        enumerate_root_save_rule(&root, &folder("saves")).unwrap(),
        ["saves/real"]
    );
    assert!(enumerate_root_save_rule(&root, &file("saves/alias")).is_err());
    assert!(
        enumerate_root_save_rule(&scratch.path().join("linked-root"), &folder("saves")).is_err()
    );
    let target = target(&root, Some(vec![folder("saves")]));
    assert!(target.restore_destination("saves/alias").is_err());
    assert!(target.restore_destination("saves/linked/foreign").is_err());
    assert!(target.restore_destination("outside").unwrap().is_none());
}
