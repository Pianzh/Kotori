//! `game` 的单测：exe 挑选的评分与 `scan` 的层级判定。
//!
//! 全部用临时目录自造夹具，不依赖外部环境与执行顺序 —— CI 上要能一眼看出对错。

use std::path::PathBuf;

use super::scan::{game_entry, is_helper, pick_game_exe};
use super::*;

/// Self-cleaning scratch directory under the system temp dir.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "kotori-game-{}-{}-{}",
            tag,
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn with(&self, files: &[&str]) -> &Self {
        for file in files {
            std::fs::write(self.0.join(file), b"").unwrap();
        }
        self
    }

    fn path(&self) -> PathBuf {
        self.0.clone()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

fn file_name(picked: &Path) -> String {
    picked.file_name().unwrap().to_string_lossy().to_string()
}

#[test]
fn prefers_the_chinese_localised_executable() {
    let dir = TempDir::new("chs");
    dir.with(&["game.exe", "game.chs.exe", "readme.txt"]);
    let picked = pick_game_exe(&dir.path()).unwrap();
    assert_eq!(file_name(&picked), "game.chs.exe");
}

#[test]
fn skips_installers_and_tools() {
    let dir = TempDir::new("helpers");
    dir.with(&[
        "setup.exe",
        "uninstall.exe",
        "sigluscounter.exe",
        "注册表恢复.exe",
        "ADVcore.exe",
    ]);
    let picked = pick_game_exe(&dir.path()).unwrap();
    assert_eq!(file_name(&picked), "ADVcore.exe");
}

#[test]
fn falls_back_to_an_exe_when_only_helpers_exist() {
    // Documents the current last-resort behaviour (e.g. dosbox.exe games).
    let dir = TempDir::new("only-helpers");
    dir.with(&["dosbox.exe"]);
    let picked = pick_game_exe(&dir.path()).unwrap();
    assert_eq!(file_name(&picked), "dosbox.exe");
}

#[test]
fn no_executables_means_no_candidate() {
    let dir = TempDir::new("no-exe");
    dir.with(&["readme.txt", "data.pak"]);
    assert!(pick_game_exe(&dir.path()).is_none());
}

#[test]
fn game_ids_are_stable_and_filesystem_safe() {
    assert_eq!(generate_game_id("My Game v0.99"), "my-game-v0-99");
    assert_eq!(generate_game_id("测试游戏(正式版)"), "测试游戏-正式版");
    assert_eq!(generate_game_id("My-Game"), "my-game");
    // Same directory name must always produce the same id.
    assert_eq!(generate_game_id("SomeGame"), generate_game_id("SomeGame"));
}

/// 一个可用字符都没有的名字会得一个**稳定的代词**，不是空串（BB-04 / SC-15）。
///
/// 空 id 的后果不是"少一条档案"：`add_games` 会把它插进配置，UI 库列表用
/// `!id.is_empty()` 过滤 ⇒ 用户在界面里永远看不见它、也删不掉它，而 daemon 始终
/// 把它当一款游戏对待（自动追踪认它、云同步认它）。撞上已有的空 id 之后
/// `generate_unique_game_id` 还会产出 `-2` —— 那个名字既不是用户起的，也读不懂。
#[test]
fn a_name_without_usable_characters_still_gets_a_readable_id() {
    for name in ["----", ",，", "  ", "《》", "·"] {
        let id = generate_game_id(name);
        assert_eq!(id, "game", "{name:?} 该回落到代词，而不是空串或 `-2`");
        assert!(id.is_ascii(), "{id} 要能原样进云端路径");
    }
    // 撞名照旧走 `-2`，代词不会让第二条被吞掉。
    let mut config = crate::config::Config::default();
    let first = generate_unique_game_id(&config, "----");
    config
        .games
        .insert(first.clone(), game_config_named("----"));
    assert_eq!(first, "game");
    assert_eq!(generate_unique_game_id(&config, ",，"), "game-2");
}

#[test]
fn a_second_entry_with_the_same_name_gets_a_numeric_suffix() {
    // Two library entries for one game are legal (two launch sets, two save
    // sets, one launching and one watch-only) — the id collides, so the second
    // one gets `-2` instead of the add being refused. A UUID would fix the
    // collision by making the id unreadable, and the id shows up in the cloud
    // layout.
    let mut config = crate::config::Config::default();
    let first = generate_unique_game_id(&config, "3days");
    config.games.insert(first, game_config_named("3days"));

    assert_eq!(generate_unique_game_id(&config, "3days"), "3days-2");
    // ...and the third one skips past the second.
    config
        .games
        .insert("3days-2".to_string(), game_config_named("3days"));
    assert_eq!(generate_unique_game_id(&config, "3days"), "3days-3");
    // A different name is unaffected by the collisions.
    assert_eq!(generate_unique_game_id(&config, "narcissu"), "narcissu");
}

#[test]
fn directories_whose_ids_collide_are_all_added_not_swallowed() {
    // `a&b` / `a—b` / `a-b` normalize to the same id `a-b`. The old dedup keyed
    // on the id, so the first entry won and the rest were silently dropped
    // ("No new games added", exit 0). They are different games: dedup runs on
    // the exe, collisions get a suffix.
    let root = TempDir::new("id-collide");
    let mut found = Vec::new();
    for name in ["a&b", "a—b", "a-b"] {
        let dir = root.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("game.exe"), b"").unwrap();
        found.push(game_entry(&dir, dir.join("game.exe")));
    }

    let mut config = crate::config::Config::default();
    let added = add_games(&mut config, found.clone());

    assert_eq!(added.len(), 3, "三条都要进来: {added:?}");
    let mut ids: Vec<&str> = added.iter().map(|(id, _)| id.as_str()).collect();
    ids.sort();
    assert_eq!(ids, vec!["a-b", "a-b-2", "a-b-3"]);

    // A re-scan of the same exes adds nothing (the tuned profiles survive).
    let again = add_games(&mut config, found);
    assert!(again.is_empty(), "同一个 exe 不该加第二条: {again:?}");
}

#[test]
fn an_exe_already_used_by_another_entry_is_reported_by_name() {
    let dir = TempDir::new("duplicate-exe");
    dir.with(&["game.exe"]);
    let exe = dir.path().join("game.exe");

    let mut config = crate::config::Config::default();
    let mut game = game_config_named("原型");
    game.exe_path = exe.clone();
    config.games.insert("yuan-xing".to_string(), game);

    // Same file, different spelling: canonicalization must still match it.
    let awkward = dir.path().join("./game.exe");
    let warning = duplicate_exe_warning(&config, &awkward, None).expect("same exe must warn");
    assert!(warning.contains("原型"), "warning names the other entry");
    // 文案要说清**现在的**规矩：一个 exe 只许有一条档案（BUG-31）。从前这里断言
    // 的是"不许暗示拒绝"，那套结论在 `game.create` 硬拒之后就已经作废了。
    assert!(
        warning.contains("只许有一条档案"),
        "文案要跟上现在的规矩: {warning}"
    );

    // The entry itself is not a duplicate of itself.
    assert!(duplicate_exe_warning(&config, &exe, Some("yuan-xing")).is_none());
    // A different exe does not warn.
    dir.with(&["other.exe"]);
    assert!(duplicate_exe_warning(&config, &dir.path().join("other.exe"), None).is_none());
}

fn game_config_named(name: &str) -> crate::config::GameConfig {
    crate::config::GameConfig {
        cloud_id: None,
        game_dir_mount: None,
        exe_mount: None,
        exe_fingerprint: None,
        cloud_dir: None,
        cloud_rejected: Vec::new(),
        sync_enabled: true,
        cloud_conclusion: None,
        name: name.to_string(),
        game_dir: PathBuf::from("/games/demo"),
        exe_path: PathBuf::from("/games/demo/game.exe"),
        launch_args: Vec::new(),
        save_paths: Vec::new(),
        wine_prefix: None,
        wine_runtime: None,
        custom_launcher: None,
        custom_launcher_enabled: false,
        auto_watch: false,
        direct_launch: false,
        process_name: None,
        scale_profile: crate::config::ScaleProfile::default_for(),
        created_at: chrono::Utc::now(),
    }
}

/// 同一个 exe 换个写法不该加出第二条档案:两条会指向同一款游戏,而云端版本历史是按
/// id 分开存的。从前这里逐段比 `Path`,把 `dir/./Game.exe` 与 `dir/Game.exe` 判成两个。
#[test]
fn the_same_exe_spelled_differently_is_not_added_twice() {
    let dir = TempDir::new("dedupe-exe");
    let exe = dir.path().join("Game.exe");
    std::fs::write(&exe, b"").unwrap();

    let mut config = crate::config::Config::default();
    let mut absolute = game_config_named("Game");
    absolute.exe_path = exe.clone();
    let mut roundabout = game_config_named("Game");
    roundabout.exe_path = dir.path().join(".").join("Game.exe");

    assert_eq!(add_games(&mut config, vec![absolute]).len(), 1);
    let added = add_games(&mut config, vec![roundabout]);
    assert!(added.is_empty(), "同一个 exe 不该加出第二条: {added:?}");
}

/// Windows 上 `GAME.EXE` 和 `game.exe` 是同一个文件，扩展名比较必须大小写不敏感。
/// 逐字节比会让中文重打包里常见的 `ADVcore.EXE` / `SiglusEngineCHS.EXE` 整款游戏
/// 被静默漏掉 —— 退出码还是 0，用户只能一条条手填。
#[test]
fn an_uppercase_exe_extension_is_still_a_game() {
    let root = TempDir::new("scan-upper-ext");
    for (dir, exe) in [
        ("UpperExt", "GAME.EXE"),
        ("MixedExt", "SiglusEngineCHS.Exe"),
        ("LowerExt", "game.exe"),
    ] {
        std::fs::create_dir_all(root.path().join(dir)).unwrap();
        std::fs::write(root.path().join(dir).join(exe), b"").unwrap();
    }

    let found = scan(&root.path()).unwrap();
    let mut names: Vec<&str> = found.iter().map(|game| game.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["LowerExt", "MixedExt", "UpperExt"], "{found:?}");
}

/// `-2`/`-3` 后缀是按遍历顺序分配的,而遍历顺序是文件系统的实现细节 —— 不排序的话,
/// 同一份游戏库在 ext4 / NTFS / tmpfs 上会把后缀分给不同的游戏,而云端的版本历史是按
/// id 分开存的,后缀一换就等于换了一款游戏。
#[test]
fn scan_results_do_not_depend_on_directory_order() {
    let root = TempDir::new("scan-order");
    for dir in ["Zeta", "Alpha", "Mid"] {
        std::fs::create_dir_all(root.path().join(dir)).unwrap();
        std::fs::write(root.path().join(dir).join("game.exe"), b"").unwrap();
    }

    let found = scan(&root.path()).unwrap();
    let names: Vec<&str> = found.iter().map(|game| game.name.as_str()).collect();
    assert_eq!(names, ["Alpha", "Mid", "Zeta"]);
}

#[test]
fn scan_counts_subdirectories_and_the_root_itself() {
    let root = TempDir::new("scan-root");
    std::fs::create_dir_all(root.path().join("GameA")).unwrap();
    std::fs::write(root.path().join("GameA").join("game.chs.exe"), b"").unwrap();
    std::fs::create_dir_all(root.path().join("EmptyGame")).unwrap();
    std::fs::write(root.path().join("loose.exe"), b"").unwrap();

    let found = scan(&root.path()).unwrap();
    assert_eq!(found.len(), 2);
    let game_a = found.iter().find(|g| g.name == "GameA").unwrap();
    assert_eq!(file_name(&game_a.exe_path), "game.chs.exe");
    // The loose exe belongs to the scanned directory itself, not to the empty
    // subdirectory next to it.
    let root_entry = found
        .iter()
        .find(|g| file_name(&g.exe_path) == "loose.exe")
        .unwrap();
    assert_eq!(
        root_entry.name,
        root.path().file_name().unwrap().to_string_lossy()
    );
    // 扫描**不再**把某台机器的分辨率写进档案(2026-09-13):窗口尺寸留空,
    // 启动时按游戏实际落在的那块屏算(见 `ScaleProfile::output_size_for`)。
    // 这样换显示器、换机器都不用重新扫描。
    assert_eq!(game_a.scale_profile.output_width, None);
    assert_eq!(game_a.scale_profile.output_height, None);
    assert_eq!(game_a.scale_profile.explicit_output_size(), None);
    // 游戏分辨率同理:没人探测过它,所以不写(gamescope 自己会按 1280x720 画)。
    assert_eq!(game_a.scale_profile.explicit_internal_size(), None);
}

#[test]
fn scan_counts_the_scanned_directory_itself() {
    // An exe at the root of the *scanned* directory used to be invisible to
    // `scan <dir>` (it only looked at subdirectories), while scanning the
    // parent found the very same exe.
    let dir = TempDir::new("self");
    dir.with(&["Game.exe", "readme.txt"]);

    let found = scan(&dir.path()).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(file_name(&found[0].exe_path), "Game.exe");
    assert_eq!(
        found[0].name,
        dir.path().file_name().unwrap().to_string_lossy()
    );
    assert_eq!(found[0].game_dir, dir.path());
}

#[test]
fn self_and_subdirectory_hits_stay_two_distinct_entries() {
    // A self-hit and a subdirectory hit are two different game directories, so
    // both appear — but no directory may ever contribute more than one entry.
    let root = TempDir::new("dup");
    root.with(&["Game.exe"]);
    std::fs::create_dir_all(root.path().join("Bundle")).unwrap();
    std::fs::write(root.path().join("Bundle").join("bundle.exe"), b"").unwrap();

    let found = scan(&root.path()).unwrap();
    assert_eq!(found.len(), 2);
    let mut exes: Vec<String> = found.iter().map(|g| file_name(&g.exe_path)).collect();
    exes.sort();
    assert_eq!(exes, vec!["Game.exe".to_string(), "bundle.exe".to_string()]);
    let dirs: Vec<PathBuf> = found.iter().map(|g| g.game_dir.clone()).collect();
    assert_ne!(dirs[0], dirs[1]);
}

#[test]
fn scan_of_missing_directory_is_an_error() {
    // A typo in the path must not be indistinguishable from an empty
    // directory: the CLI has to exit non-zero.
    let missing = std::env::temp_dir().join("kotori-does-not-exist-xyz");
    assert!(scan(&missing).is_err());
}

#[test]
fn scan_of_a_file_is_an_error_too() {
    // "Exists but is a file" fails in read_dir; both invalid shapes end in
    // Err instead of a silent empty result.
    let dir = TempDir::new("not-a-dir");
    let file = dir.path().join("not-a-dir");
    std::fs::write(&file, b"").unwrap();
    assert!(scan(&file).is_err());
}

#[test]
fn an_uninstaller_is_not_the_game_even_when_it_is_called_uninstaller() {
    // Measured on the real library: `rance3/` had picked `Uninstaller.exe`,
    // because the helper list only knew the bare word "uninstall" (so
    // "uninstaller" was not filtered) and ties fell to directory order.
    let dir = TempDir::new("rance3");
    dir.with(&[
        "OpenSaveFolder.exe",
        "Rance03.exe",
        "ResetConfig.exe",
        "Uninstaller.exe",
    ]);
    let picked = pick_game_exe(&dir.path()).unwrap();
    assert_eq!(file_name(&picked), "Rance03.exe");
}

#[test]
fn the_executable_named_like_its_directory_beats_a_lookalike() {
    // A localised build is usually the one that carries the directory's name.
    let dir = TempDir::new("affinity");
    let game = dir.path().join("SiglusEngineCHS");
    std::fs::create_dir_all(&game).unwrap();
    for file in [
        "SiglusEngine.exe",
        "SiglusEngineCHS.exe",
        "SiglusCounter.exe",
    ] {
        std::fs::write(game.join(file), b"").unwrap();
    }
    let picked = pick_game_exe(&game).unwrap();
    assert_eq!(file_name(&picked), "SiglusEngineCHS.exe");
}

#[test]
fn helpers_are_recognised_by_prefix_too() {
    for stem in [
        "uninstaller",
        "unins000",
        "setup_x",
        "installer",
        "configtool",
        "autoupdatecheck",
    ] {
        assert!(is_helper(stem), "{stem} 应该被当作工具");
    }
    for stem in ["rance03", "advcore", "siglusenginechs", "game"] {
        assert!(!is_helper(stem), "{stem} 是游戏本体，不该被过滤");
    }
}
