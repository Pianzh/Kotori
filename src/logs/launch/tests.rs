use super::*;
use std::os::unix::fs::symlink;

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("kotori-launch-log-{}", uuid::Uuid::new_v4()));
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn long_streams_keep_the_last_error_and_stay_bounded() {
    let dir = Scratch::new();
    let log = LaunchLog::begin(&dir.0, "id", "Wine · 直接启动").unwrap();
    let mut bytes = b"EARLIEST-OUTPUT\n".to_vec();
    bytes.extend(b"a noisy diagnostic line\n".repeat(8000));
    bytes.extend(b"FINAL-ERROR: game could not start");
    let mut original = Vec::new();
    copy_stream(bytes.as_slice(), &mut original, &log.file, STDERR_OFFSET).unwrap();
    assert_eq!(original, bytes);
    assert!(
        log.file.metadata().unwrap().len() <= STDERR_OFFSET + CURSOR_BYTES + STREAM_BYTES as u64
    );
    let view = latest(&dir.0, "id").unwrap().unwrap();
    assert!(view.contains("FINAL-ERROR: game could not start"));
    assert!(!view.contains("EARLIEST-OUTPUT"));
    assert!(view.contains("较早输出已省略"));
}

#[test]
fn interrupted_write_preserves_committed_tail() {
    let dir = Scratch::new();
    let log = LaunchLog::begin(&dir.0, "id", "Wine · 直接启动").unwrap();
    let mut bytes = b"a noisy diagnostic line\n".repeat(5000);
    bytes.extend(b"last committed message\n");
    copy_stream(bytes.as_slice(), io::sink(), &log.file, STDOUT_OFFSET).unwrap();
    let end = bytes.len() as u64;
    log.file
        .write_all_at(&((end << 1) | 1).to_le_bytes(), STDOUT_OFFSET)
        .unwrap();
    let view = latest(&dir.0, "id").unwrap().unwrap();
    assert!(view.contains("last committed message"));
}

#[test]
fn previous_writer_cannot_override_latest_and_paths_are_fixed() {
    let dir = Scratch::new();
    let id = "../../arbitrary-file";
    let first = LaunchLog::begin(&dir.0, id, "Wine · 直接启动").unwrap();
    let second = LaunchLog::begin(&dir.0, id, "gamescope + Wine").unwrap();
    copy_stream(
        &b"second stdout"[..],
        io::sink(),
        &second.file,
        STDOUT_OFFSET,
    )
    .unwrap();
    copy_stream(
        &b"late first stderr"[..],
        io::sink(),
        &first.file,
        STDERR_OFFSET,
    )
    .unwrap();
    let view = latest(&dir.0, id).unwrap().unwrap();
    assert!(view.contains("gamescope + Wine"));
    assert!(view.contains("second stdout"));
    assert!(!view.contains("late first stderr"));

    let private = private_directory(&dir.0, false).unwrap();
    let path = latest_path(&private, id);
    assert_eq!(path.parent(), Some(private.as_path()));
    assert_eq!(fs::metadata(&private).unwrap().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    fs::remove_file(&path).unwrap();
    symlink(private.join("arbitrary-file"), path).unwrap();
    assert!(latest(&dir.0, id).is_err());
}

#[test]
fn kotori_tail_reads_only_whitelisted_regular_files() {
    use crate::logs::{KotoriLog, UI_LOG};

    let dir = Scratch::new();
    fs::create_dir_all(&dir.0).unwrap();
    assert_eq!(KotoriLog::Ui.tail(&dir.0).unwrap(), None);
    let path = dir.0.join(UI_LOG);
    let mut bytes = b"earliest ui log\n".to_vec();
    bytes.extend(b"gui diagnostic line\n".repeat(8000));
    bytes.extend(b"final gui log");
    fs::write(&path, bytes).unwrap();
    let view = KotoriLog::Ui.tail(&dir.0).unwrap().unwrap();
    assert!(view.ends_with("final gui log"));
    assert!(!view.contains("earliest ui log"));
    assert_eq!(KotoriLog::Daemon.tail(&dir.0).unwrap(), None);
    fs::remove_file(&path).unwrap();
    symlink(dir.0.join("arbitrary-file"), path).unwrap();
    assert!(KotoriLog::Ui.tail(&dir.0).is_err());
}
