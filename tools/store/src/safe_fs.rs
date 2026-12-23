//! File access that never follows a link (C1, H1).
//!
//! Every path that comes from metadata (published.json, marketplace.json, a
//! plan, a git tree) is checked by `check_rel_path` before it is joined to
//! anything: no `..`, no absolute path, no backslash, no NUL or other control
//! character, no empty or `.` segment. The check is on the string alone,
//! without realpath, so it cannot be fooled by what is on disk.
//!
//! Reads (`read_file_under`) lstat every directory on the way and open the
//! file with O_NOFOLLOW, then refuse anything fstat does not call a regular
//! file. Writes go through a `SafeDir`: a directory this process created
//! itself (fresh, exclusive), whose subdirectories it also created itself,
//! and every file is opened O_CREAT|O_EXCL|O_NOFOLLOW, so nothing is ever
//! written through a link or over a file someone else put there.

use crate::util::{js_slice, jstr, node_err, Result};
use anyhow::anyhow;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const DEFAULT_MAX: u64 = 64 * 1024 * 1024;

/// A relative path from metadata, `/`-separated (`a/b.png`). Returns it, or an error.
pub fn check_rel_path<'a>(p: &'a str, what: &str) -> Result<&'a str> {
    if p.is_empty() {
        return Err(anyhow!("{what}: not a path"));
    }
    let shown = jstr(js_slice(p, 200));
    if crate::util::js_len(p) > 1024 {
        return Err(anyhow!("{what} {shown}: longer than 1024 characters"));
    }
    if p.contains('\0') {
        return Err(anyhow!("{what} {shown}: contains NUL"));
    }
    if p.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f) {
        return Err(anyhow!("{what} {shown}: contains a control character"));
    }
    if p.contains('\\') {
        return Err(anyhow!("{what} {shown}: contains a backslash"));
    }
    let b = p.as_bytes();
    if p.starts_with('/') || (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':') {
        return Err(anyhow!("{what} {shown}: is absolute"));
    }
    for seg in p.split('/') {
        if seg.is_empty() || seg == "." {
            return Err(anyhow!("{what} {shown}: has an empty or \".\" segment"));
        }
        if seg == ".." {
            return Err(anyhow!("{what} {shown}: has a \"..\" segment"));
        }
    }
    Ok(p)
}

pub fn rel(p: &str) -> Result<&str> {
    check_rel_path(p, "path")
}

pub fn is_safe_rel_path(p: &str) -> bool {
    rel(p).is_ok()
}

/// Why a read failed: missing (for `optional`) or anything else.
enum ReadErr {
    Missing(anyhow::Error),
    Other(anyhow::Error),
}

/// lstat `root` and each of `segs` under it: every one must be a real directory (never a link).
fn assert_real_dirs(root: &Path, segs: &[&str], what: &str) -> std::result::Result<(), ReadErr> {
    let check = |p: &Path, shown: &str| -> std::result::Result<(), ReadErr> {
        let st = match fs::symlink_metadata(p) {
            Ok(st) => st,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(ReadErr::Missing(anyhow!("{what}: {shown} does not exist"))),
            Err(e) => return Err(ReadErr::Other(node_err(&e, "lstat", p))),
        };
        if st.file_type().is_symlink() {
            return Err(ReadErr::Other(anyhow!("{what}: {shown} is a symbolic link")));
        }
        if !st.is_dir() {
            return Err(ReadErr::Other(anyhow!("{what}: {shown} is not a directory")));
        }
        Ok(())
    };
    check(root, &root.display().to_string())?;
    let mut cur = root.to_path_buf();
    for s in segs {
        cur.push(s);
        check(&cur, &cur.display().to_string())?;
    }
    Ok(())
}

fn abs(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().map(|d| d.join(p)).unwrap_or_else(|_| p.to_path_buf())
    }
}

/// Open `file` without following a link at its last component and read it whole:
/// a regular file of at most `max_bytes`. `shown` names it in errors.
fn read_nofollow(file: &Path, shown: &str, max_bytes: u64) -> std::result::Result<Vec<u8>, ReadErr> {
    let mut f = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(file) {
        Ok(f) => f,
        Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::EMLINK)) => return Err(ReadErr::Other(anyhow!("{shown} is a symbolic link"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(ReadErr::Missing(node_err(&e, "open", file))),
        Err(e) => return Err(ReadErr::Other(node_err(&e, "open", file))),
    };
    let st = f.metadata().map_err(|e| ReadErr::Other(e.into()))?;
    if !st.is_file() {
        return Err(ReadErr::Other(anyhow!("{shown} is not a regular file")));
    }
    if st.len() > max_bytes {
        return Err(ReadErr::Other(anyhow!("{shown} is {} bytes; at most {max_bytes}", st.len())));
    }
    let mut buf = Vec::with_capacity(st.len() as usize);
    f.read_to_end(&mut buf).map_err(|e| ReadErr::Other(e.into()))?;
    if buf.len() as u64 != st.len() {
        return Err(ReadErr::Other(anyhow!("the file changed while it was read")));
    }
    Ok(buf)
}

/// Read `root/rel` without following any link: every directory on the way is
/// lstat'ed, the file is opened with O_NOFOLLOW and must be a regular file of
/// at most `max_bytes`. With `optional`, a missing file reads as None.
pub fn read_file_under(root: &Path, rel_path: &str, max_bytes: u64, optional: bool) -> Result<Option<Vec<u8>>> {
    rel(rel_path)?;
    let segs: Vec<&str> = rel_path.split('/').collect();
    let root = abs(root);
    let r = assert_real_dirs(&root, &segs[..segs.len() - 1], rel_path).and_then(|_| read_nofollow(&root.join(rel_path), rel_path, max_bytes));
    match r {
        Ok(b) => Ok(Some(b)),
        Err(ReadErr::Missing(_)) if optional => Ok(None),
        Err(ReadErr::Missing(e) | ReadErr::Other(e)) => Err(e),
    }
}

/// `read_file_under`, required, as bytes.
pub fn read_under(root: &Path, rel_path: &str, max_bytes: u64) -> Result<Vec<u8>> {
    Ok(read_file_under(root, rel_path, max_bytes, false)?.unwrap_or_default())
}

/// `read_file_under`, as UTF-8 text.
pub fn read_text_under(root: &Path, rel_path: &str, max_bytes: u64, optional: bool) -> Result<Option<String>> {
    Ok(read_file_under(root, rel_path, max_bytes, optional)?.map(|b| String::from_utf8_lossy(&b).into_owned()))
}

/// Read a file given by a path, refusing a link at the last component and anything not a regular file.
pub fn read_regular_file(file: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    let shown = file.display().to_string();
    read_nofollow(file, &shown, max_bytes).map_err(|e| match e {
        ReadErr::Missing(e) | ReadErr::Other(e) => e,
    })
}

pub struct Entry {
    pub rel: String,
    pub size: u64,
    pub mode: u32,
}

/// Every entry under `root`, as `/`-separated relative paths, refusing any
/// link or special file: (files, dirs).
pub fn walk_regular(root: &Path) -> Result<(Vec<Entry>, Vec<String>)> {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    let root = abs(root);
    assert_real_dirs(&root, &[], &root.display().to_string()).map_err(|e| match e {
        ReadErr::Missing(e) | ReadErr::Other(e) => e,
    })?;
    fn walk(abs: &Path, rel_: &str, files: &mut Vec<Entry>, dirs: &mut Vec<String>) -> Result<()> {
        let mut names: Vec<String> = fs::read_dir(abs)
            .map_err(|e| node_err(&e, "scandir", abs))?
            .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<std::io::Result<_>>()?;
        names.sort();
        for name in names {
            let r = if rel_.is_empty() { name.clone() } else { format!("{rel_}/{name}") };
            rel(&r)?;
            let p = abs.join(&name);
            let st = fs::symlink_metadata(&p)?;
            if st.file_type().is_symlink() {
                return Err(anyhow!("{r} is a symbolic link"));
            }
            if st.is_dir() {
                dirs.push(r.clone());
                walk(&p, &r, files, dirs)?;
            } else if st.is_file() {
                files.push(Entry {
                    rel: r,
                    size: st.len(),
                    mode: st.mode(),
                });
            } else {
                return Err(anyhow!("{r} is not a regular file or directory"));
            }
        }
        Ok(())
    }
    walk(&root, "", &mut files, &mut dirs)?;
    Ok((files, dirs))
}

/// `mkdtemp(<tmpdir>/<prefix>XXXXXX)`.
pub fn mkdtemp_in(dir: &Path, prefix: &str) -> Result<PathBuf> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let template = dir.join(format!("{prefix}XXXXXX"));
    let c = CString::new(template.as_os_str().as_bytes())?;
    let raw = c.into_raw();
    // SAFETY: `raw` is a NUL-terminated buffer mkdtemp fills in place; it is taken back right after.
    let ok = unsafe { !libc::mkdtemp(raw).is_null() };
    // SAFETY: `raw` came from CString::into_raw above.
    let c = unsafe { CString::from_raw(raw) };
    if !ok {
        let e = std::io::Error::last_os_error();
        return Err(node_err(&e, "mkdtemp", &template));
    }
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(c.as_bytes())))
}

/// `mkdtempSync(join(tmpdir(), prefix))`.
pub fn mkdtemp(prefix: &str) -> Result<PathBuf> {
    mkdtemp_in(&std::env::temp_dir(), prefix)
}

/// Write a new file (O_CREAT|O_EXCL|O_NOFOLLOW) with `mode`.
pub fn write_new(file: &Path, data: &[u8], mode: u32) -> Result<()> {
    let mut f: File = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(mode)
        .open(file)
        .map_err(|e| node_err(&e, "open", file))?;
    f.write_all(data)?;
    // The process umask applies to `mode`, as in Node.
    Ok(())
}

/// mkdir with mode 0755, failing when it exists.
pub fn mkdir_new(p: &Path) -> Result<()> {
    fs::DirBuilder::new().mode(0o755).create(p).map_err(|e| node_err(&e, "mkdir", p))
}

/// A directory this process created, and everything under it. Subdirectories
/// are created here (and remembered); a file is written only into one of
/// them, exclusively and without following links.
pub struct SafeDir {
    pub root: PathBuf,
    dirs: HashSet<String>,
}

impl SafeDir {
    /// A new, empty temporary directory.
    pub fn temp(prefix: &str) -> Result<SafeDir> {
        Ok(SafeDir::owned(mkdtemp(prefix)?))
    }

    pub fn temp_in(parent: &Path, prefix: &str) -> Result<SafeDir> {
        Ok(SafeDir::owned(mkdtemp_in(parent, prefix)?))
    }

    /// Create `dir` (which must not exist; its parent must) and own it.
    pub fn create(dir: &Path) -> Result<SafeDir> {
        let a = abs(dir);
        mkdir_new(&a)?; // EEXIST when it is there already: never adopt a directory
        Ok(SafeDir::owned(a))
    }

    fn owned(root: PathBuf) -> SafeDir {
        let mut dirs = HashSet::new();
        dirs.insert(String::new());
        SafeDir { root, dirs }
    }

    pub fn path(&self, r: &str) -> Result<PathBuf> {
        if r.is_empty() {
            return Ok(self.root.clone());
        }
        rel(r)?;
        Ok(self.root.join(r))
    }

    /// Create `r` and its missing parents; each must be one this SafeDir created.
    pub fn mkdir(&mut self, r: &str) -> Result<PathBuf> {
        if r.is_empty() {
            return Ok(self.root.clone());
        }
        rel(r)?;
        let mut cur = String::new();
        for seg in r.split('/') {
            cur = if cur.is_empty() { seg.to_string() } else { format!("{cur}/{seg}") };
            if self.dirs.contains(&cur) {
                continue;
            }
            let p = self.root.join(&cur);
            if let Err(e) = fs::DirBuilder::new().mode(0o755).create(&p) {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    return Err(anyhow!("{cur} exists already and was not created by this run"));
                }
                return Err(node_err(&e, "mkdir", &p));
            }
            self.dirs.insert(cur.clone());
        }
        let segs: Vec<&str> = r.split('/').collect();
        assert_real_dirs(&self.root, &segs, r).map_err(|e| match e {
            ReadErr::Missing(e) | ReadErr::Other(e) => e,
        })?;
        Ok(self.root.join(r))
    }

    /// Write a new file `r` (its directory is created): O_CREAT|O_EXCL|O_NOFOLLOW.
    pub fn write_mode(&mut self, r: &str, data: &[u8], mode: u32) -> Result<PathBuf> {
        rel(r)?;
        let parent = r.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        self.mkdir(parent)?;
        let segs: Vec<&str> = if parent.is_empty() { vec![] } else { parent.split('/').collect() };
        assert_real_dirs(&self.root, &segs, r).map_err(|e| match e {
            ReadErr::Missing(e) | ReadErr::Other(e) => e,
        })?;
        let p = self.root.join(r);
        write_new(&p, data, mode)?;
        Ok(p)
    }

    pub fn write(&mut self, r: &str, data: impl AsRef<[u8]>) -> Result<PathBuf> {
        self.write_mode(r, data.as_ref(), 0o644)
    }

    /// Copy the regular files and directories under `src_root/src_rel` to
    /// `dest_rel` here. Anything else (a link, a device, a FIFO) stops the copy.
    pub fn copy_tree(&mut self, src_root: &Path, src_rel: &str, dest_rel: &str) -> Result<usize> {
        let src = if src_rel.is_empty() {
            abs(src_root)
        } else {
            rel(src_rel)?;
            let segs: Vec<&str> = src_rel.split('/').collect();
            assert_real_dirs(&abs(src_root), &segs, src_rel).map_err(|e| match e {
                ReadErr::Missing(e) | ReadErr::Other(e) => e,
            })?;
            abs(src_root).join(src_rel)
        };
        let (files, dirs) = walk_regular(&src)?;
        self.mkdir(dest_rel)?;
        let join = |a: &str, b: &str| if a.is_empty() { b.to_string() } else { format!("{a}/{b}") };
        for d in &dirs {
            self.mkdir(&join(dest_rel, d))?;
        }
        for f in &files {
            let data = read_under(&src, &f.rel, DEFAULT_MAX)?;
            self.write_mode(&join(dest_rel, &f.rel), &data, if f.mode & 0o111 != 0 { 0o755 } else { 0o644 })?;
        }
        Ok(files.len())
    }

    /// Copy one regular file `src_root/src_rel` to `dest_rel`.
    pub fn copy_file(&mut self, src_root: &Path, src_rel: &str, dest_rel: &str, max_bytes: u64) -> Result<PathBuf> {
        let data = read_under(src_root, src_rel, max_bytes)?;
        self.write(dest_rel, data)
    }

    /// Remove the whole directory (`rmSync(root, { recursive: true, force: true })`).
    pub fn remove(&self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Whether a path is executable by mode bits (for tests and copies).
pub fn is_executable(p: &Path) -> bool {
    fs::metadata(p).map(|m| m.permissions().mode() & 0o100 != 0).unwrap_or(false)
}
