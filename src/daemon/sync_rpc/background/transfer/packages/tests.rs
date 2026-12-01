use super::*;
use crate::sync::runner::testing::{FakeRclone, target};

fn materialize(root: PathBuf, targets: &[SaveTarget]) -> (VerifiedVersion, String) {
    fs::create_dir(&root).unwrap();
    let report = archive::materialize(&root, targets, chrono::Utc::now(), None).unwrap();
    let manifest = archive::read_dir_manifest(&root).unwrap();
    let files = verify_files(&root, &manifest, &report.digest).unwrap();
    let version = VerifiedVersion {
        scratch: Scratch(root),
        manifest,
        files,
    };
    (version, report.digest)
}

#[test]
fn downloaded_bytes_and_each_location_must_match() {
    let fake = FakeRclone::new("background-verify");
    let a = fake.dir.join("a");
    let b = fake.dir.join("b");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    fs::write(a.join("save"), "one").unwrap();
    fs::write(b.join("save"), "two").unwrap();
    let targets = [target(&a, "a", "rel-a"), target(&b, "b", "rel-b")];
    let (version, digest) = materialize(fake.dir.join("unpacked"), &targets);
    assert!(version.matches_local(&targets).is_ok());

    fs::write(a.join("save"), "two").unwrap();
    fs::write(b.join("save"), "one").unwrap();
    assert_eq!(archive::local_digest(&targets).unwrap(), digest);
    assert!(version.matches_local(&targets).is_err());

    let unpacked = &version.scratch.0;
    fs::write(unpacked.join("rel-a/save"), "bad").unwrap();
    assert!(verify_files(unpacked, &version.manifest, &digest).is_err());
}

#[test]
fn a_cloud_version_missing_a_local_file_cannot_partially_replace_it() {
    let fake = FakeRclone::new("background-apply");
    let local = fake.dir.join("local");
    let cloud = fake.dir.join("cloud");
    for path in [&local, &cloud] {
        fs::create_dir(path).unwrap();
    }
    fs::write(local.join("save"), "old").unwrap();
    fs::write(local.join("second"), "keep").unwrap();
    fs::write(cloud.join("save"), "new").unwrap();
    let targets = [target(&local, "savedata", "rel-savedata")];
    let cloud_targets = [target(&cloud, "savedata", "rel-savedata")];
    let (version, _) = materialize(fake.dir.join("unpacked"), &cloud_targets);
    assert!(version.check_can_apply(&targets).is_err());
    assert_eq!(fs::read_to_string(local.join("save")).unwrap(), "old");
    assert_eq!(fs::read_to_string(local.join("second")).unwrap(), "keep");

    fs::remove_file(local.join("second")).unwrap();
    let (baseline, _) = materialize(fake.dir.join("old"), &targets);
    version
        .stage_apply(&targets, &baseline)
        .unwrap()
        .apply()
        .unwrap();
    assert_eq!(fs::read_to_string(local.join("save")).unwrap(), "new");
    assert!(version.matches_local(&targets).is_ok());
}

#[test]
fn historical_whole_tree_only_applies_whitelist_and_rollback_keeps_unrelated_files() {
    use crate::config::RootSaveRule;

    let fake = FakeRclone::new("background-whitelist");
    let local = fake.dir.join("local");
    let cloud = fake.dir.join("cloud");
    for root in [&local, &cloud] {
        fs::create_dir_all(root.join("data")).unwrap();
    }
    fs::write(local.join("game.exe"), "local program").unwrap();
    fs::write(local.join("data/a"), "old").unwrap();
    fs::write(cloud.join("game.exe"), "cloud program").unwrap();
    fs::write(cloud.join("data/a"), "new").unwrap();
    fs::write(cloud.join("data/b"), "new file").unwrap();
    let mut scoped = target(&local, ".", "rel-save");
    scoped.root_rules = Some(vec![RootSaveRule::Folder {
        path: "data".into(),
    }]);
    let (baseline, _) = materialize(fake.dir.join("old"), &[target(&local, ".", "rel-save")]);
    let (latest, _) = materialize(fake.dir.join("new"), &[target(&cloud, ".", "rel-save")]);
    assert!(
        baseline
            .matches_local(std::slice::from_ref(&scoped))
            .is_ok()
    );

    let staged = latest
        .stage_apply(std::slice::from_ref(&scoped), &baseline)
        .unwrap();
    fs::write(local.join("data/b"), "concurrent save").unwrap();
    assert!(staged.apply().is_err());
    assert_eq!(fs::read_to_string(local.join("data/a")).unwrap(), "old");
    assert_eq!(
        fs::read_to_string(local.join("data/b")).unwrap(),
        "concurrent save"
    );
    assert_eq!(
        fs::read_to_string(local.join("game.exe")).unwrap(),
        "local program"
    );

    fs::remove_file(local.join("data/b")).unwrap();
    latest
        .stage_apply(std::slice::from_ref(&scoped), &baseline)
        .unwrap()
        .apply()
        .unwrap();
    assert_eq!(fs::read_to_string(local.join("data/a")).unwrap(), "new");
    assert_eq!(
        fs::read_to_string(local.join("data/b")).unwrap(),
        "new file"
    );
    assert_eq!(
        fs::read_to_string(local.join("game.exe")).unwrap(),
        "local program"
    );
    assert!(latest.matches_local(&[scoped]).is_ok());
}

#[test]
fn empty_required_folder_survives_upload_staging_and_its_removal_blocks_publish() {
    use crate::config::RootSaveRule;

    let fake = FakeRclone::new("background-whitelist-empty-folder");
    let local = fake.dir.join("local");
    fs::create_dir_all(local.join("empty")).unwrap();
    fs::write(local.join("save"), "data").unwrap();
    let mut scoped = target(&local, ".", "rel-save");
    scoped.root_rules = Some(vec![
        RootSaveRule::File {
            path: "save".into(),
        },
        RootSaveRule::Folder {
            path: "empty".into(),
        },
    ]);
    let targets = [scoped];
    let digest = archive::local_digest(&targets).unwrap();
    let staging = prepare_upload(&targets, &digest).expect("required empty directory exists");
    assert!(staging.targets[0].local.join("empty").is_dir());

    fs::remove_dir(local.join("empty")).unwrap();
    assert!(staging.matches_local(&targets).is_err());
    assert!(prepare_upload(&targets, &digest).is_err());
}
