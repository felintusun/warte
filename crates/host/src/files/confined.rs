//! Single-open confined file reads: resolves symlinks against an authorized root, opens once
//! without following links on any component of the resolved path, checks the open descriptor is
//! a regular file, and reads bounded bytes so there is no metadata-to-read TOCTOU.

use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};

/// A regular Markdown file verified to live inside an authorized root and already opened for
/// reading.
pub(super) struct ConfinedFile {
    file: File,
    /// Caller-given path (never canonicalized `\\?\` or symlink target) used for diagnostics.
    path: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ConfineError {
    #[error("Couldn't read {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{} leads out of {}.", named.display(), root.display())]
    Escapes { named: PathBuf, root: PathBuf },
    #[error("Only Markdown (.md / .markdown) files can be opened here.")]
    NotMarkdown,
    #[error("{} is not a regular file.", .0.display())]
    NotRegularFile(PathBuf),
    #[error("{} is larger than {} KiB.", path.display(), limit_kib)]
    TooLarge { path: PathBuf, limit_kib: u64 },
    #[error("Couldn't read {}: {source}", path.display())]
    NotUtf8 {
        path: PathBuf,
        #[source]
        source: std::string::FromUtf8Error,
    },
}

impl ConfinedFile {
    /// Opens `path` (relative to `root` or absolute) as a regular Markdown file strictly inside
    /// `root`, resolving links against `root` and opening the resolved path once without
    /// following links on any component.
    pub(super) fn open_markdown(root: &Path, path: &Path) -> Result<Self, ConfineError> {
        let named = if path.is_absolute() {
            path.to_path_buf()
        } else {
            root.join(path)
        };
        let io_named = |source| ConfineError::Io {
            path: named.clone(),
            source,
        };
        let canon_root = std::fs::canonicalize(root).map_err(io_named)?;
        let full = match std::fs::canonicalize(&named) {
            Ok(full) => full,
            Err(source) => {
                // An absolute path lexically outside `root` (and its canonical form) is reported
                // uniformly as `Escapes` rather than exposing missing vs permission-denied.
                let lexically_inside = !path.is_absolute()
                    || path.starts_with(root)
                    || path.starts_with(dunce::simplified(&canon_root));
                if !lexically_inside {
                    return Err(ConfineError::Escapes {
                        named,
                        root: root.to_path_buf(),
                    });
                }
                return Err(io_named(source));
            }
        };
        let Ok(relative) = full.strip_prefix(&canon_root) else {
            // Report the root and path as given, never Windows' `\\?\` prefix or symlink target.
            return Err(ConfineError::Escapes {
                named,
                root: root.to_path_buf(),
            });
        };
        let is_md = full
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown")
            });
        if !is_md {
            return Err(ConfineError::NotMarkdown);
        }
        let file = open_beneath(&canon_root, relative, &full).map_err(io_named)?;
        let meta = file.metadata().map_err(io_named)?;
        if !meta.is_file() {
            return Err(ConfineError::NotRegularFile(named));
        }
        Ok(Self { file, path: named })
    }

    /// Reads the already-opened file as UTF-8, refusing anything larger than `max_bytes`.
    pub(super) fn read_utf8(self, max_bytes: u64) -> Result<String, ConfineError> {
        let Self { file, path } = self;
        let mut bytes = Vec::new();
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|source| ConfineError::Io {
                path: path.clone(),
                source,
            })?;
        if bytes.len() as u64 > max_bytes {
            return Err(ConfineError::TooLarge {
                path,
                limit_kib: max_bytes / 1024,
            });
        }
        String::from_utf8(bytes).map_err(|source| ConfineError::NotUtf8 { path, source })
    }
}

/// Opens `relative` inside `canon_root` without following links on any component, using Linux
/// `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)` when the kernel supports it, and falling back
/// to component-by-component `openat` with `O_NOFOLLOW`.
#[cfg(target_os = "linux")]
fn open_beneath(canon_root: &Path, relative: &Path, _full: &Path) -> std::io::Result<File> {
    use rustix::fs::{Mode, OFlags, ResolveFlags};

    let dir_flags = OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::RDONLY | OFlags::NOFOLLOW;
    let root_fd = rustix::fs::open(canon_root, dir_flags, Mode::empty())?;
    // NONBLOCK: a FIFO opens at once instead of waiting for a writer, and is then refused as not
    // a regular file. A regular file's reads don't heed it.
    let file_flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let resolve = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS;
    match rustix::fs::openat2(&root_fd, relative, file_flags, Mode::empty(), resolve) {
        Ok(fd) => Ok(File::from(fd)),
        Err(rustix::io::Errno::NOSYS) => open_beneath_components(&root_fd, relative),
        Err(error) => Err(std::io::Error::from(error)),
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn open_beneath(canon_root: &Path, relative: &Path, _full: &Path) -> std::io::Result<File> {
    use rustix::fs::{Mode, OFlags};

    let dir_flags = OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::RDONLY | OFlags::NOFOLLOW;
    let root_fd = rustix::fs::open(canon_root, dir_flags, Mode::empty())?;
    open_beneath_components(&root_fd, relative)
}

/// Walks `relative` beneath an already-opened directory descriptor, opening each directory and
/// the final file with `O_NOFOLLOW` so intermediate symlinks cannot be swapped in.
#[cfg(unix)]
fn open_beneath_components(
    root_fd: &rustix::fd::OwnedFd,
    relative: &Path,
) -> std::io::Result<File> {
    use std::path::Component;

    use rustix::fs::{Mode, OFlags};

    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(name) => parts.push(name),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "refusing non-relative component",
                ));
            }
        }
    }
    let Some((leaf, dirs)) = parts.split_last() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "empty relative path",
        ));
    };
    let dir_flags = OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::RDONLY | OFlags::NOFOLLOW;
    let mut current: Option<rustix::fd::OwnedFd> = None;
    for dir in dirs {
        let base = current.as_ref().unwrap_or(root_fd);
        let next = rustix::fs::openat(base, *dir, dir_flags, Mode::empty())?;
        current = Some(next);
    }
    let file_flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let base = current.as_ref().unwrap_or(root_fd);
    let fd = rustix::fs::openat(base, *leaf, file_flags, Mode::empty())?;
    Ok(File::from(fd))
}

#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "GetFinalPathNameByHandleW verifies the opened handle's resolved path against canon_root"
)]
fn open_beneath(canon_root: &Path, _relative: &Path, full: &Path) -> std::io::Result<File> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt as _;
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle as _;

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW,
    };

    // `FILE_FLAG_OPEN_REPARSE_POINT`: open a link itself rather than its target, then refuse it.
    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(full)?;
    if file.metadata()?.is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing symlink",
        ));
    }
    // Verify the opened handle's final resolved path still lives beneath `canon_root`, closing
    // intermediate-directory junction/symlink swaps between `canonicalize` and `open`.
    let handle = file.as_raw_handle();
    // SAFETY: `handle` is an open Win32 file handle borrowed from `file`; passing null buffer
    // with length 0 queries the required UTF-16 buffer length (including NUL terminator).
    let needed =
        unsafe { GetFinalPathNameByHandleW(handle, std::ptr::null_mut(), 0, FILE_NAME_NORMALIZED) };
    if needed == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut buf = vec![0u16; usize::try_from(needed).unwrap_or(0)];
    // SAFETY: `buf` has length `needed` u16 elements and `handle` remains open.
    let written = unsafe {
        GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), needed, FILE_NAME_NORMALIZED)
    };
    if written == 0 || written >= needed {
        return Err(std::io::Error::last_os_error());
    }
    let resolved = PathBuf::from(OsString::from_wide(
        buf.get(..usize::try_from(written).unwrap_or(0))
            .unwrap_or_default(),
    ));
    if resolved.strip_prefix(canon_root).is_err() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "opened handle escapes root",
        ));
    }
    Ok(file)
}
