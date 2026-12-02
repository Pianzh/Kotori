use std::fs;
use std::os::unix::ffi::OsStringExt;

use super::*;
use crate::config::{EnvironmentOverride, LaunchConfig, SavePath, SavePathKind};
use crate::secrets::testing::write_executable;
use crate::wine::test_support::{FakePrefix, game};
use crate::wine::{PrefixSource, SaveRoot, resolve_prefix, resolve_save_path};

fn registered(path: PathBuf, kind: WineRuntimeKind) -> WineConfig {
    WineConfig {
        default_runtime: Some("registered".into()),
        runtimes: vec![WineRuntime {
            id: "registered".into(),
            name: "Registered".into(),
            kind,
            path,
            prefix: None,
        }],
        ..WineConfig::default()
    }
}

fn launch_environment() -> LaunchEnvironment {
    let config = LaunchConfig {
        environment: [(
            "KOTORI_TEST_PROTON".into(),
            EnvironmentOverride::Set("applied".into()),
        )]
        .into(),
        ..LaunchConfig::default()
    };
    LaunchEnvironment::prepare(&config, true, &[]).unwrap()
}

fn fake_proton(root: &Path) {
    let stub = "#!/bin/sh\nexit 0\n";
    write_executable(&root.join("files/bin/wine"), stub);
    write_executable(&root.join("files/bin/wineserver"), stub);
    write_executable(
        &root.join("proton"),
        r#"#!/bin/sh
set -eu
[ "$1" != --kotori-warmup ] || exit 0
[ "$#" -eq 2 ] && [ "$1" = getcompatpath ] && [ "$2" = "$STEAM_COMPAT_DATA_PATH" ] || exit 1
[ "$UMU_ID" = umu-default ]
[ "$KOTORI_TEST_PROTON" = applied ]
[ "$STEAM_COMPAT_INSTALL_PATH" = "$PWD" ]
[ "$WINEPREFIX" = "$STEAM_COMPAT_DATA_PATH/pfx" ]
[ "$STEAM_COMPAT_CLIENT_INSTALL_PATH" = "$STEAM_COMPAT_DATA_PATH/steam-client" ]
[ -d "$STEAM_COMPAT_CLIENT_INSTALL_PATH" ]
echo init >> "$STEAM_COMPAT_DATA_PATH/calls"
mkdir -p "$WINEPREFIX/drive_c/users/steamuser"
[ ! -f "$STEAM_COMPAT_DATA_PATH/fail" ] || { echo 'fake failure' >&2; exit 1; }
"#,
    );
}

#[test]
fn proton_paths_follow_game_ids_and_explicit_overrides() {
    let mut config = Config {
        wine: registered("/ge".into(), WineRuntimeKind::Proton),
        ..Config::default()
    };
    let first = game("/game", "/game/game.exe");
    let mut second = first.clone();
    second.exe_path = "/another-game/game.exe".into();
    config.games.insert("first/../other".into(), first);
    config.games.insert("second".into(), second);
    let first = &config.games["first/../other"];
    let second = &config.games["second"];
    let (first_prefix, source) = resolve_prefix(first, &config);
    assert!(first_prefix.ends_with("pfx"));
    assert_eq!(source, PrefixSource::Proton);
    assert_ne!(resolve_prefix(second, &config).0, first_prefix);
    assert_eq!(resolve_prefix(&first.clone(), &config).0, first_prefix);
    assert_eq!(
        resolve_prefix(&second.clone(), &config).0,
        resolve_prefix(second, &config).0
    );
    assert_eq!(
        SaveRoot::for_platform(first, &config).0,
        SaveRoot::ProtonPrefix(first_prefix)
    );

    let mut explicit = first.clone();
    explicit.wine_prefix = Some("/game/own/pfx".into());
    config.wine.prefix = Some("/global/compatdata".into());
    config.wine.runtimes[0].prefix = Some("/runtime/compatdata".into());
    assert_eq!(
        resolve_prefix(&explicit, &config).0,
        Path::new("/game/own/pfx")
    );
    explicit.wine_prefix = None;
    assert_eq!(
        resolve_prefix(&explicit, &config).0,
        Path::new("/runtime/compatdata/pfx")
    );
    config.wine.runtimes[0].prefix = None;
    assert_eq!(
        resolve_prefix(&explicit, &config).0,
        Path::new("/global/compatdata/pfx")
    );
    explicit.wine_runtime = Some("system".into());
    assert_eq!(
        resolve_prefix(&explicit, &config).0,
        Path::new("/global/compatdata")
    );
}

#[test]
fn wine_binding_overrides_the_global_prefix_but_not_a_game_override() {
    let mut config = Config {
        wine: registered("/wine".into(), WineRuntimeKind::Wine),
        ..Config::default()
    };
    let mut game = game("/games/test", "/games/test/game.exe");
    config.wine.prefix = Some("/default".into());
    config.wine.runtimes[0].prefix = Some("/bound".into());
    assert_eq!(
        resolve_prefix(&game, &config),
        ("/bound".into(), PrefixSource::Runtime)
    );
    assert_eq!(
        SaveRoot::for_platform(&game, &config).0,
        SaveRoot::WinePrefix("/bound".into())
    );
    game.wine_prefix = Some("/game".into());
    assert_eq!(
        resolve_prefix(&game, &config),
        ("/game".into(), PrefixSource::Game)
    );
    game.wine_prefix = None;
    game.wine_runtime = Some("system".into());
    assert_eq!(
        resolve_prefix(&game, &config),
        ("/default".into(), PrefixSource::Global)
    );
}

#[tokio::test]
async fn proton_initializes_once_and_refreshes_on_upgrade() {
    let scratch = FakePrefix::new("proton-init", &[]);
    let game_dir = scratch.path();
    let ge = game_dir.join(OsString::from_vec(b"GE-\xff".to_vec()));
    fake_proton(&ge);
    fs::write(ge.join("version"), "first").unwrap();
    let compatdata = game_dir.join("compatdata");
    let prefix = compatdata.join("pfx");
    let mut game = game("/games/demo", "/games/demo/demo.exe");
    game.wine_prefix = Some(compatdata.clone());
    let config = Config {
        wine: registered(ge.clone(), WineRuntimeKind::Proton),
        ..Config::default()
    };
    let (resolved, _) = resolve_prefix(&game, &config);
    assert_eq!(resolved, prefix);
    let save_path = SavePath::new(SavePathKind::Windows, "%APPDATA%\\Demo");
    let (save_root, _) = SaveRoot::for_platform(&game, &config);
    let save_dir = prefix.join("drive_c/users/steamuser/AppData/Roaming/Demo");
    assert_eq!(
        resolve_save_path(&save_root, &game_dir, &save_path).unwrap(),
        save_dir
    );
    let environment = launch_environment();
    let launch = || prepare(&config.wine, &game, &game_dir, prefix.clone(), &environment);
    let (first, second) = tokio::join!(launch(), launch());
    let first = first.unwrap();
    second.unwrap();
    assert_eq!(first.program, ge.join("proton"));
    assert_eq!(first.wineserver, ge.join("files/bin/wineserver"));
    assert_eq!(first.args, [OsString::from("runinprefix")]);
    assert_eq!(
        first.environment["STEAM_COMPAT_DATA_PATH"],
        compatdata.as_os_str()
    );
    assert_eq!(first.environment["PROTONPATH"], ge.as_os_str());
    assert_eq!(first.prefix, prefix);
    assert_eq!(
        resolve_save_path(&save_root, &game_dir, &save_path).unwrap(),
        save_dir,
    );
    assert_eq!(
        fs::read_to_string(compatdata.join("calls")).unwrap(),
        "init\n"
    );

    fs::write(ge.join("version"), "second").unwrap();
    fs::write(compatdata.join("fail"), "").unwrap();
    assert!(launch().await.unwrap_err().contains("fake failure"));
    fs::remove_file(compatdata.join("fail")).unwrap();
    launch().await.unwrap();
    launch().await.unwrap();
    assert_eq!(
        fs::read_to_string(compatdata.join("calls")).unwrap(),
        "init\ninit\ninit\n"
    );
}

#[tokio::test]
async fn proton_does_not_modify_an_existing_wine_prefix() {
    let scratch = FakePrefix::new("proton-legacy", &["local-user"]);
    let root = scratch.path();
    let ge = root.join("ge");
    fake_proton(&ge);
    let config = Config {
        wine: registered(ge, WineRuntimeKind::Proton),
        ..Config::default()
    };
    let mut game = game("/games/demo", "/games/demo/demo.exe");
    game.wine_prefix = Some(root.clone());
    let (prefix, _) = resolve_prefix(&game, &config);
    let error = prepare(&config.wine, &game, &root, prefix, &launch_environment())
        .await
        .unwrap_err();
    assert!(error.contains("普通 Wine 前缀"), "{error}");
    assert!(!root.join("calls").exists());
    assert!(!root.join("pfx").exists());
}

#[tokio::test]
async fn registered_wine_keeps_its_own_wineserver_and_errors_if_missing() {
    let scratch = FakePrefix::new("registered-wine", &[]);
    let root = scratch.path();
    let wine = root.join("bin/wine");
    let wineserver = root.join("bin/wineserver");
    let prefix = root.join("untouched-prefix");
    let config = registered(wine.clone(), WineRuntimeKind::Wine);
    let mut game = game("/games/demo", "/games/demo/demo.exe");
    let environment = launch_environment();
    write_executable(&wine, "#!/bin/sh\nexit 0\n");
    assert!(
        registered_wineserver(&wine, None)
            .unwrap_err()
            .contains("wineserver")
    );
    let fallback = root.join("explicit-wineserver");
    write_executable(&fallback, "#!/bin/sh\nexit 0\n");
    assert_eq!(
        registered_wineserver(&wine, Some(fallback.clone().into_os_string())).unwrap(),
        fallback
    );
    write_executable(&wineserver, "#!/bin/sh\nexit 0\n");
    let result = prepare(&config, &game, &root, prefix.clone(), &environment)
        .await
        .unwrap();
    assert_eq!(result.program, wine);
    assert_eq!(result.wineserver, wineserver);
    assert_eq!(result.environment["WINESERVER"], wineserver.as_os_str());
    assert_eq!(result.prefix, prefix);
    assert!(!prefix.exists());

    game.wine_runtime = Some("unknown-runtime".into());
    assert!(
        prepare(&config, &game, &root, prefix, &environment)
            .await
            .unwrap_err()
            .contains("unknown-runtime")
    );
}
