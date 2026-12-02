//! Resolve the same gamescope executable for launch and environment checks.

use std::path::{Path, PathBuf};

const NAME: &str = "gamescope";
const SYSTEM_DIRS: &[&str] = &[
    "/usr/local/bin",
    "/usr/bin",
    "/bin",
    "/usr/local/games",
    "/usr/games",
    "/opt/gamescope/bin",
    "/opt/gamescope",
    "/run/current-system/sw/bin",
];

pub(crate) struct Resolution<'a> {
    pub(crate) binary: Option<PathBuf>,
    invalid_custom: Option<&'a Path>,
}

impl Resolution<'_> {
    pub(crate) fn custom_warning(&self) -> Option<String> {
        self.invalid_custom
            .map(|path| format!("自定义路径中找不到可执行的 gamescope：{}", path.display()))
    }
}

/// Only absolute paths are accepted as overrides. Never interpret them relative to the
/// daemon's current directory or to the game's working directory.
pub(crate) fn locate_custom(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    if path.is_dir() {
        executable_in(path)
    } else {
        executable(path)
    }
}

fn executable_in(dir: &Path) -> Option<PathBuf> {
    executable(&dir.join(NAME))
}

fn executable(path: &Path) -> Option<PathBuf> {
    // `which` checks both that this is a regular file and that it can be executed.
    // An absolute path selects exactly this candidate, without searching PATH.
    if !path.is_absolute() {
        return None;
    }
    which::which_in(path, None::<&str>, Path::new("/")).ok()
}

pub(crate) fn resolve(configured: Option<&Path>) -> Resolution<'_> {
    let kotori = std::env::current_exe().ok();
    let known_dirs = dirs::home_dir()
        .into_iter()
        .flat_map(|home| [home.join(".local/bin"), home.join(".nix-profile/bin")])
        .chain(SYSTEM_DIRS.iter().map(PathBuf::from));
    resolve_with(
        configured,
        kotori.as_deref().and_then(Path::parent),
        || crate::util::executor::find_binary(NAME),
        known_dirs,
    )
}

fn resolve_with<'a>(
    configured: Option<&'a Path>,
    kotori_dir: Option<&Path>,
    search_path: impl FnOnce() -> Option<PathBuf>,
    known_dirs: impl IntoIterator<Item = PathBuf>,
) -> Resolution<'a> {
    let configured = configured.filter(|path| !path.as_os_str().is_empty());
    let custom = configured.and_then(locate_custom);
    let invalid_custom = configured.filter(|_| custom.is_none());
    let binary = custom
        .or_else(|| kotori_dir.and_then(executable_in))
        // Relative entries in PATH are resolved now; launching changes cwd to the game directory.
        .or_else(|| search_path().and_then(|path| std::path::absolute(path).ok()))
        .or_else(|| known_dirs.into_iter().find_map(|dir| executable_in(&dir)));
    Resolution {
        binary,
        invalid_custom,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn gamescope_uses_the_first_executable_in_priority_order() {
        let scratch = crate::config::test_scratch("gamescope-search");
        let custom = scratch.join("custom wrapper");
        let kotori_dir = scratch.join("kotori");
        let bundled = kotori_dir.join(NAME);
        let path_dir = scratch.join("path");
        let on_path = path_dir.join(NAME);
        let installation_dir = scratch.join("system");
        let in_system = installation_dir.join(NAME);
        for file in [&custom, &bundled, &on_path, &in_system] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "#!/bin/sh\n").unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let resolve = |configured| {
            resolve_with(
                configured,
                Some(&kotori_dir),
                || which::which_in(NAME, Some(&path_dir), &scratch).ok(),
                [installation_dir.clone()],
            )
        };
        assert_eq!(resolve(Some(&custom)).binary.as_ref(), Some(&custom));
        fs::set_permissions(&custom, fs::Permissions::from_mode(0o644)).unwrap();
        let result = resolve(Some(&custom));
        assert_eq!(result.invalid_custom, Some(custom.as_path()));
        assert_eq!(result.binary.as_ref(), Some(&bundled));
        assert_eq!(resolve(Some(&path_dir)).binary.as_ref(), Some(&on_path));

        fs::remove_file(&bundled).unwrap();
        assert_eq!(resolve(None).binary.as_ref(), Some(&on_path));
        fs::remove_file(&on_path).unwrap();
        assert_eq!(resolve(None).binary.as_ref(), Some(&in_system));
        fs::remove_file(&in_system).unwrap();
        assert!(resolve(None).binary.is_none());
        assert!(locate_custom(Path::new(NAME)).is_none());
        fs::remove_dir_all(scratch).unwrap();
    }
}
