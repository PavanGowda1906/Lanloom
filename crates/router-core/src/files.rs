//! Small state files that survive a crash or a power loss at any moment: the old content or the new one, never half of it.

use std::io::Write;
use std::path::Path;

/// Replace `path` with `content` (written beside it, flushed to the disk, renamed over it).
pub fn save(path: &Path, content: &[u8]) -> std::io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(content)?;
    f.sync_all()?;
    std::fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    #[test]
    fn replaces_the_whole_file_or_nothing() {
        let d = std::env::temp_dir().join(format!("lanloom-files-{}", std::process::id()));
        let p = d.join("state").join("enabled"); // (the folder does not exist yet)
        super::save(&p, b"a longer old content").unwrap();
        super::save(&p, b"0").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"0");
        assert_eq!(std::fs::read_dir(p.parent().unwrap()).unwrap().count(), 1, "no temporary file left");
        // it cannot be written: the old content stays
        std::fs::create_dir(d.join("state").join("enabled.tmp")).unwrap();
        assert!(super::save(&p, b"1").is_err());
        assert_eq!(std::fs::read(&p).unwrap(), b"0");
        let _ = std::fs::remove_dir_all(d);
    }

    /// The program is killed again and again in the middle of saving: the file is always whole, one of the two contents.
    /// (Runs itself as a second program that saves for a few seconds.) A killed program, not a power loss.
    #[test]
    fn killed_at_any_moment_the_file_is_whole() {
        use std::time::{Duration, Instant};
        const NAME: &str = "files::tests::killed_at_any_moment_the_file_is_whole";
        const VAR: &str = "LANLOOM_TEST_SAVE_AGAIN_AND_AGAIN";
        let whole = |c: u8| [&[c; 400_000][..], b"end"].concat();
        if let Some(p) = std::env::var_os(VAR) {
            let (p, t0) = (std::path::PathBuf::from(p), Instant::now());
            while t0.elapsed() < Duration::from_secs(3) {
                super::save(&p, &whole(b'b')).unwrap();
                super::save(&p, &whole(b'c')).unwrap();
            }
            return;
        }
        let d = std::env::temp_dir().join(format!("lanloom-killed-{}", std::process::id()));
        let p = d.join("settings.json");
        let mut half_written = 0;
        for round in 0..25u64 {
            super::save(&p, &whole(b'a')).unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([NAME, "--exact"])
                .env(VAR, &p)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            // it is saving once the first content is gone
            let t0 = Instant::now();
            while std::fs::read(&p).unwrap().first() == Some(&b'a') {
                assert!(t0.elapsed() < Duration::from_secs(3), "round {round}: it never saved");
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_micros(round * 1_370 % 9_000));
            child.kill().unwrap();
            child.wait().unwrap();
            let now = std::fs::read(&p).unwrap();
            assert!(b"abc".iter().any(|c| now == whole(*c)), "round {round}: {} bytes, half of a file", now.len());
            half_written += u32::from(d.join("settings.json.tmp").exists());
        }
        assert!(half_written > 0, "never killed in the middle of a save: the test shows nothing");
        assert!(std::fs::read_dir(&d).unwrap().count() <= 2, "leftovers pile up");
        let _ = std::fs::remove_dir_all(d);
    }
}
