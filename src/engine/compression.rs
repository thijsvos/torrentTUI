//! Turns NTFS compression off on the files a torrent is downloading (#109).
//!
//! A file created in a compressed folder is compressed too, and NTFS charges
//! what is written to such a file against free space twice: once for the
//! clusters, and once as a reservation it holds on to. Closing the file does
//! not release it. Measured on Windows Server 2025, a 256 MiB download took
//! 513 MiB of free space, with every size Explorer shows still saying 256.
//! Clearing the attribute releases the reservation, and while it is clear
//! none is made.
//!
//! Compression buys a torrent little anyway: most of them hold video, audio
//! or archives, which do not compress. The folder keeps its attribute, so
//! anything else saved there is still compressed, and a file that is already
//! complete is left as it is.

use std::path::{Path, PathBuf};

use super::leftovers::FileFacts;

/// A file holding more than this is left compressed. Clearing the attribute
/// makes Windows rewrite what the file already has, and this keeps that to a
/// second or so. Only a partial download from before this existed gets there.
const MAX_REWRITE: u64 = 256 << 20;

/// Whether a torrent that is not finished may still write to this file, and
/// it is cheap enough to convert. Unselected files count: the pieces they
/// share with a selected neighbour are written to them.
pub fn wants_clearing(file: FileFacts) -> bool {
    !file.padding && file.progress < file.len && file.progress <= MAX_REWRITE
}

/// What [`clear`] did.
#[derive(Debug, Default)]
pub struct Outcome {
    pub cleared: usize,
    pub errors: Vec<String>,
}

/// Turn compression off on those of `files` (relative to `root`) that have
/// it. Safe while librqbit has them open and is writing to them. A file that
/// is not there is skipped; off Windows this does nothing.
pub fn clear(root: &Path, files: &[PathBuf]) -> Outcome {
    let mut outcome = Outcome::default();
    for file in files {
        let path = root.join(file);
        match clear_one(&path) {
            Ok(true) => outcome.cleared += 1,
            Ok(false) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => outcome.errors.push(format!("{}: {e}", path.display())),
        }
    }
    outcome
}

#[cfg(windows)]
fn is_compressed(path: &Path) -> std::io::Result<bool> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_COMPRESSED;
    Ok(std::fs::metadata(path)?.file_attributes() & FILE_ATTRIBUTE_COMPRESSED != 0)
}

/// `Ok(true)` if the file was compressed and no longer is.
#[cfg(windows)]
fn clear_one(path: &Path) -> std::io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::COMPRESSION_FORMAT_NONE;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_COMPRESSION;
    use windows_sys::Win32::System::IO::DeviceIoControl;

    if !is_compressed(path)? {
        return Ok(false);
    }
    // Shares everything by default, so librqbit's own handle is no obstacle.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    let format: u16 = COMPRESSION_FORMAT_NONE;
    let mut returned = 0u32;
    // SAFETY: `file` outlives the call, the input buffer is a live `u16` of
    // the size passed, there is no output buffer, and the handle was not
    // opened for overlapped I/O, so the call is synchronous.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_COMPRESSION,
            (&raw const format).cast(),
            size_of::<u16>() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(true)
}

#[cfg(not(windows))]
fn clear_one(_path: &Path) -> std::io::Result<bool> {
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(len: u64, progress: u64) -> FileFacts {
        FileFacts {
            len,
            progress,
            padding: false,
        }
    }

    #[test]
    fn only_files_a_download_may_still_write_to_are_cleared() {
        assert!(wants_clearing(file(10, 0)));
        assert!(wants_clearing(file(10, 9)));
        assert!(!wants_clearing(file(10, 10)), "complete");
        assert!(!wants_clearing(file(0, 0)), "nothing to write");
        assert!(!wants_clearing(FileFacts {
            padding: true,
            ..file(10, 0)
        }));
    }

    #[test]
    fn a_file_with_a_lot_in_it_is_not_rewritten() {
        assert!(wants_clearing(file(u64::MAX, MAX_REWRITE)));
        assert!(!wants_clearing(file(u64::MAX, MAX_REWRITE + 1)));
    }

    #[test]
    fn missing_and_uncompressed_files_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("plain"), b"data").unwrap();
        let outcome = clear(dir.path(), &["plain".into(), "missing".into()]);
        assert_eq!(outcome.cleared, 0);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(std::fs::read(dir.path().join("plain")).unwrap(), b"data");
    }

    /// The conversion runs while librqbit is writing to the same file through
    /// its own handle, so nothing written before, during or after may be lost.
    #[cfg(windows)]
    #[test]
    fn a_compressed_file_is_converted_while_it_is_being_written() {
        use std::os::windows::fs::FileExt;

        const BLOCK: usize = 16 * 1024;
        const BLOCKS: usize = 2048; // 32 MiB
        fn block(i: usize) -> Vec<u8> {
            let mut x = (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            (0..BLOCK / 8)
                .flat_map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x.to_le_bytes()
                })
                .collect()
        }

        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("compact")
            .arg("/c")
            .arg(dir.path())
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());

        let path = dir.path().join("e01.mkv");
        let writer = std::fs::File::options()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert!(is_compressed(&path).unwrap(), "inherited from the folder");

        // Out of order, like pieces: 5 and 2048 share no factor.
        let write = |n: usize| {
            let i = n * 5 % BLOCKS;
            let sent = writer.seek_write(&block(i), (i * BLOCK) as u64).unwrap();
            assert_eq!(sent, BLOCK);
        };
        (0..BLOCKS / 4).for_each(write);
        std::thread::scope(|s| {
            s.spawn(|| (BLOCKS / 4..BLOCKS).for_each(write));
            let outcome = clear(dir.path(), &["e01.mkv".into()]);
            assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
            assert_eq!(outcome.cleared, 1);
        });

        assert!(!is_compressed(&path).unwrap());
        assert!(is_compressed(dir.path()).unwrap(), "the folder is not ours");
        let data = std::fs::read(&path).unwrap();
        assert_eq!(data.len(), BLOCKS * BLOCK);
        for (i, got) in data.chunks(BLOCK).enumerate() {
            assert!(got == block(i), "block {i} differs");
        }
        // Nothing left to do the second time.
        assert_eq!(clear(dir.path(), &["e01.mkv".into()]).cleared, 0);
    }
}
