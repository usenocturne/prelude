use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const STAGING_ATTEMPTS: usize = 64;

static NEXT_STAGING: AtomicU64 = AtomicU64::new(0);

pub fn write_private_file(path: &Path, contents: &[u8]) -> io::Result<()> {
    let (Some(directory), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let (staged, mut file) = create_staged(directory, &name.to_string_lossy())?;
    let installed = file
        .write_all(contents)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&staged, path));
    if installed.is_err() {
        let _ = fs::remove_file(&staged);
        return installed;
    }
    File::open(directory)?.sync_all()
}

fn create_staged(directory: &Path, name: &str) -> io::Result<(PathBuf, File)> {
    for _ in 0..STAGING_ATTEMPTS {
        let sequence = NEXT_STAGING.fetch_add(1, Ordering::Relaxed);
        let path = directory.join(format!(".{name}.tmp.{}.{sequence}", std::process::id()));
        match OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn a_leftover_staging_file_neither_blocks_nor_loses_a_write() {
        let directory = tempfile::tempdir().expect("state directory");
        let path = directory.path().join("state");
        let next = NEXT_STAGING.load(Ordering::Relaxed);
        let leftovers = (next..next + 16)
            .map(|sequence| {
                let path = directory
                    .path()
                    .join(format!(".state.tmp.{}.{sequence}", std::process::id()));
                fs::write(&path, b"other writer").expect("leftover");
                path
            })
            .collect::<Vec<_>>();
        write_private_file(&path, b"saved").expect("write");
        assert_eq!(fs::read(&path).expect("state"), b"saved");
        assert_eq!(
            fs::metadata(&path).expect("metadata").permissions().mode() & 0o777,
            0o600
        );
        for leftover in leftovers {
            assert_eq!(fs::read(leftover).expect("intact"), b"other writer");
        }
    }

    #[test]
    fn a_failed_install_removes_only_its_own_staging_file() {
        let directory = tempfile::tempdir().expect("state directory");
        let path = directory.path().join("state");
        fs::create_dir_all(path.join("blocking")).expect("blocking directory");
        assert!(write_private_file(&path, b"saved").is_err());
        assert_eq!(fs::read_dir(directory.path()).expect("entries").count(), 1);
    }

    #[test]
    fn concurrent_writers_all_succeed() {
        let directory = tempfile::tempdir().expect("state directory");
        let path = directory.path().join("state");
        std::thread::scope(|scope| {
            for writer in 0..8_u8 {
                let path = &path;
                scope.spawn(move || {
                    for _ in 0..8 {
                        write_private_file(path, &[writer]).expect("write");
                    }
                });
            }
        });
        assert_eq!(fs::read_dir(directory.path()).expect("entries").count(), 1);
    }
}
