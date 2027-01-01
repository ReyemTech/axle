use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use rustix::fs::{self, AtFlags, Dir, Mode, OFlags};
use rustix::io::Errno;

const MAX_WORKFLOWS: usize = 128;
const MAX_FILE: u64 = 1024 * 1024;

pub(super) fn repo(root: &Path) -> io::Result<OwnedFd> {
    Ok(fs::openat(fs::CWD, root, directory_flags(), Mode::empty())?)
}

pub(super) fn directory(parent: &OwnedFd, name: &str) -> io::Result<OwnedFd> {
    fs::openat(parent, name, directory_flags(), Mode::empty()).map_err(|e| no_symlinks(name, e))
}

fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn no_symlinks(name: &str, error: Errno) -> io::Error {
    match error {
        Errno::LOOP | Errno::NOTDIR => io::Error::other(format!(
            "{name:?} must be a regular directory (symlinks are unsupported)"
        )),
        other => other.into(),
    }
}

pub(super) fn workflows(dir: &OwnedFd) -> io::Result<Vec<CString>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let path = Path::new(OsStr::from_bytes(name.to_bytes()));
        if !matches!(
            path.extension().and_then(OsStr::to_str),
            Some("yml" | "yaml")
        ) {
            continue;
        }
        if names.len() == MAX_WORKFLOWS {
            return Err(io::Error::other("workflow count limit exceeded"));
        }
        names.push(name.to_owned());
    }
    names.sort();
    Ok(names)
}

pub(super) fn read(dir: &OwnedFd, name: &CStr) -> io::Result<String> {
    let file = file(dir, name).map_err(|e| {
        if e.raw_os_error() == Some(Errno::LOOP.raw_os_error()) {
            io::Error::other("symlinked workflow files are unsupported")
        } else {
            e
        }
    })?;
    let mut text = String::new();
    file.take(MAX_FILE + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_FILE {
        return Err(io::Error::other("workflow file exceeds the size limit"));
    }
    Ok(text)
}

fn file(dir: &OwnedFd, name: &CStr) -> io::Result<File> {
    // Open without blocking on a FIFO and check the opened file's type.
    let fd = fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?;
    let file = File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    Ok(file)
}

pub(super) fn relative_dir(root: &OwnedFd, path: &Path) -> io::Result<OwnedFd> {
    let mut dir = rustix::io::dup(root)?;
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => {
                dir = fs::openat(&dir, part, directory_flags(), Mode::empty())?;
            }
            _ => return Err(io::Error::other("expected a repository-relative directory")),
        }
    }
    Ok(dir)
}

pub(super) fn regular_file(dir: &OwnedFd, path: &Path) -> bool {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    relative_dir(dir, parent)
        .ok()
        .zip(CString::new(name.as_bytes()).ok())
        .is_some_and(|(parent, name)| file(&parent, &name).is_ok())
}

pub(super) fn output(root: &OwnedFd, name: &str, text: &str) -> io::Result<()> {
    match fs::mkdirat(root, ".axle", Mode::from_bits_truncate(0o755)) {
        Ok(()) | Err(Errno::EXIST) => (),
        Err(e) => return Err(e.into()),
    }
    let dir = directory(root, ".axle")?;
    // Stage a complete file before publishing it. The hard link creates the destination
    // exclusively, including when its existing entry is a dangling symlink.
    let temp = format!(".rules-{}.tmp", uuid::Uuid::now_v7());
    let staged = fs::openat(
        &dir,
        temp.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o644),
    )?;
    let result = File::from(staged)
        .write_all(text.as_bytes())
        .and_then(|()| {
            fs::linkat(&dir, temp.as_str(), &dir, name, AtFlags::empty()).map_err(io::Error::from)
        });
    let cleanup = fs::unlinkat(&dir, temp.as_str(), AtFlags::empty());
    result?;
    cleanup?;
    Ok(())
}
