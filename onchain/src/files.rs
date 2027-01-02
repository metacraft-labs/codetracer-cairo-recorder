//! The files this tool reads and writes, and how large they may be.
//!
//! Output is written below a folder the user named. A file is made under a new name in
//! its own folder and renamed into place, so its name always stands for a whole file.
//! What was there is replaced and not written into, also when it is a link. The folders
//! below the named one are ordinary folders, each opened from the one above it.
//!
//! Input is read up to a limit far above the largest measured one.

use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io::{Error, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use eyre::{bail, eyre, Result};

/// One answer of a node, and one of a transcript once unpacked. Measured: 1.9 MB.
pub const MAX_ANSWER: u64 = 256 << 20;
/// All answers of a transcript together, unpacked. Measured: 23 MB.
pub const MAX_TRANSCRIPT: u64 = 2048 << 20;
/// A transcript's `index.json`. Measured: 137 KB.
pub const MAX_INDEX: u64 = 64 << 20;
/// A Cairo 0 class's program, unpacked. Measured: 394 KB.
pub const MAX_PROGRAM: u64 = 64 << 20;
/// A binding, and the build and the class it is made from. Measured: 1.9 MB.
pub const MAX_DOCUMENT: u64 = 256 << 20;
/// One source file. Measured: 104 KB.
pub const MAX_SOURCE: u64 = 16 << 20;
/// How many source files a binding may name. Measured: 67.
pub const MAX_SOURCES: usize = 10_000;

#[cfg(any(target_os = "linux", target_os = "android"))]
const FOLDER: i32 = libc::O_PATH | libc::O_DIRECTORY;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const FOLDER: i32 = libc::O_RDONLY | libc::O_DIRECTORY;

/// How long a file's name in a binding may be, folders included. Measured: under 100 bytes.
pub const MAX_NAME: usize = 1024;

/// How often another name is tried when one is taken.
const TRIES: u32 = 1000;

/// An open folder, and its path for messages.
pub struct Folder {
    open: File,
    path: PathBuf,
}

impl Folder {
    /// A folder the user named. It may be a link.
    pub fn named(path: &Path) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        // A relative path of one part has the parent "".
        let path = match path.as_os_str().is_empty() {
            true => Path::new("."),
            false => path,
        };
        let open = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FOLDER)
            .open(path)
            .map_err(|e| eyre!("{}: {e}", path.display()))?;
        Ok(Self {
            open,
            path: path.to_path_buf(),
        })
    }

    /// The same, made when it is missing.
    pub fn named_or_made(path: &Path) -> Result<Self> {
        std::fs::create_dir_all(path).map_err(|e| eyre!("{}: {e}", path.display()))?;
        Self::named(path)
    }

    /// The folder `name` in this one, made when it is missing. A link is refused.
    pub fn folder(&self, name: &OsStr) -> Result<Self> {
        let open = match self.open_at(name, FOLDER, 0) {
            Err(e) if e.kind() == ErrorKind::NotFound => match self.make_folder(name, 0o777) {
                Err(e) if e.kind() != ErrorKind::AlreadyExists => Err(e),
                _ => self.open_at(name, FOLDER, 0),
            },
            other => other,
        };
        self.opened(name, open)
    }

    /// The folder `name` in this one, which has to be there.
    fn existing(&self, name: &OsStr) -> Result<Self> {
        self.opened(name, self.open_at(name, FOLDER, 0))
    }

    fn opened(&self, name: &OsStr, open: std::io::Result<File>) -> Result<Self> {
        let path = self.path.join(name);
        match open {
            Ok(open) => Ok(Self { open, path }),
            Err(_) if path.is_symlink() => bail!("{} is a link", shown(&path)),
            Err(e) => bail!("{}: {e}", shown(&path)),
        }
    }

    /// Write `bytes` to `below`, a path that stays in this folder. Folders that are
    /// missing on the way are made.
    pub fn write(&self, below: &Path, bytes: &[u8]) -> Result<()> {
        let (folders, name) = parts_of(below)?;
        let mut last = None;
        for part in &folders {
            last = Some(last.as_ref().unwrap_or(self).folder(part)?);
        }
        let folder = last.as_ref().unwrap_or(self);
        folder
            .write_here(&name, bytes)
            .map_err(|e| eyre!("{}: {e}", shown(&folder.path.join(&name))))
    }

    fn write_here(&self, name: &OsStr, bytes: &[u8]) -> std::io::Result<()> {
        const NEW: i32 = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
        let rights = self.rights_of(name)?;
        // Nobody else can open the file before it has the rights it is to have.
        let mode = if rights.is_some() { 0o600 } else { 0o666 };
        let (made, mut file) = create_new(|new| self.open_at(new, NEW, mode))?;
        let written = file
            .write_all(bytes)
            .and_then(|()| finish(&file, rights))
            .and_then(|()| self.rename_to(&made, self, name));
        if written.is_err() {
            let _ = self.remove(&made, 0);
        }
        written
    }

    /// Let `make` write one file, `name`, by path. It works in a new folder in this one,
    /// and the file is put into place from there.
    pub fn write_by_path<T>(
        &self,
        name: &str,
        make: impl FnOnce(&Path) -> Result<T>,
    ) -> Result<(T, u64)> {
        let (made, ()) = create_new(|new| self.make_folder(new, 0o700))?;
        let scratch = self.path.join(&made);
        let done = self.existing(&made).and_then(|from| {
            let value = make(&from.path)?;
            let name = OsStr::new(name);
            let file = from.open_file(name)?;
            finish(&file, self.rights_of(name)?)?;
            from.rename_to(name, self, name)?;
            Ok((value, file.metadata()?.len()))
        });
        let done = done.map_err(|e| eyre!("{}: {e}", shown(&self.path.join(name))));
        if done.is_err() {
            let _ = std::fs::remove_dir_all(&scratch);
            return done;
        }
        // It is empty now, or `make` wrote a file nobody asked for.
        self.remove(&made, libc::AT_REMOVEDIR)
            .map_err(|e| eyre!("{}: {e}", shown(&scratch)))?;
        done
    }

    /// The bytes of `below`, an ordinary file reached without a link, up to `max`.
    pub fn read(&self, below: &Path, max: u64) -> Result<Vec<u8>> {
        let (folders, name) = parts_of(below)?;
        let mut last = None;
        for part in &folders {
            last = Some(last.as_ref().unwrap_or(self).existing(part)?);
        }
        let folder = last.as_ref().unwrap_or(self);
        let file = folder.open_file(&name)?;
        read_up_to(file, max, &shown(&folder.path.join(&name)))
    }

    fn open_file(&self, name: &OsStr) -> Result<File> {
        let path = self.path.join(name);
        // A pipe is opened at once, and refused.
        match self.open_at(name, libc::O_RDONLY | libc::O_NONBLOCK, 0) {
            Ok(file) if file.metadata()?.is_file() => Ok(file),
            Ok(_) => bail!("{} is no ordinary file", shown(&path)),
            Err(_) if path.is_symlink() => bail!("{} is a link", shown(&path)),
            Err(e) => bail!("{}: {e}", shown(&path)),
        }
    }

    fn open_at(&self, name: &OsStr, flags: i32, mode: libc::c_uint) -> std::io::Result<File> {
        let name = CString::new(name.as_bytes())?;
        let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: the folder is open and the name ends with a NUL.
        let opened = unsafe { libc::openat(self.open.as_raw_fd(), name.as_ptr(), flags, mode) };
        done(opened)?;
        // SAFETY: `openat` made it, and nothing else has it.
        Ok(unsafe { File::from_raw_fd(opened) })
    }

    fn make_folder(&self, name: &OsStr, mode: libc::mode_t) -> std::io::Result<()> {
        let name = CString::new(name.as_bytes())?;
        // SAFETY: the folder is open and the name ends with a NUL.
        done(unsafe { libc::mkdirat(self.open.as_raw_fd(), name.as_ptr(), mode) })
    }

    fn rename_to(&self, from: &OsStr, folder: &Folder, to: &OsStr) -> std::io::Result<()> {
        let (from, to) = (CString::new(from.as_bytes())?, CString::new(to.as_bytes())?);
        let (a, b) = (self.open.as_raw_fd(), folder.open.as_raw_fd());
        // SAFETY: both folders are open and both names end with a NUL.
        done(unsafe { libc::renameat(a, from.as_ptr(), b, to.as_ptr()) })
    }

    fn remove(&self, name: &OsStr, flags: i32) -> std::io::Result<()> {
        let name = CString::new(name.as_bytes())?;
        // SAFETY: the folder is open and the name ends with a NUL.
        done(unsafe { libc::unlinkat(self.open.as_raw_fd(), name.as_ptr(), flags) })
    }

    /// The rights of the ordinary file `name`. What a link leads to has no say. A pipe, a
    /// socket or a device is an error: a file must not take its place.
    fn rights_of(&self, name: &OsStr) -> std::io::Result<Option<libc::mode_t>> {
        let name = CString::new(name.as_bytes())?;
        // SAFETY: zeroes are a valid `stat`.
        let mut found: libc::stat = unsafe { std::mem::zeroed() };
        let (folder, flags) = (self.open.as_raw_fd(), libc::AT_SYMLINK_NOFOLLOW);
        // SAFETY: the folder is open, the name ends with a NUL, and `found` has room for
        // the answer.
        match done(unsafe { libc::fstatat(folder, name.as_ptr(), &mut found, flags) }) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
            Ok(()) => match found.st_mode & libc::S_IFMT {
                libc::S_IFREG => Ok(Some(found.st_mode & 0o777)),
                // A link is replaced. A folder can't be, and renaming says so.
                libc::S_IFLNK | libc::S_IFDIR => Ok(None),
                _ => Err(Error::other("is no ordinary file")),
            },
        }
    }
}

/// Write the file the user named, in a folder that is there.
pub fn write_named(path: &Path, bytes: &[u8]) -> Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| eyre!("{}: not a file name", path.display()))?;
    Folder::named(path.parent().unwrap_or(Path::new("")))?.write(Path::new(name), bytes)
}

/// Give a new file the rights of the one it replaces, and wait until it is on disk.
fn finish(file: &File, rights: Option<libc::mode_t>) -> std::io::Result<()> {
    if let Some(rights) = rights {
        // SAFETY: the file is open.
        done(unsafe { libc::fchmod(file.as_raw_fd(), rights) })?;
    }
    file.sync_all()
}

fn done(answer: i32) -> std::io::Result<()> {
    match answer {
        -1 => Err(Error::last_os_error()),
        _ => Ok(()),
    }
}

/// The name a file is made under. A run that is cut short can leave it.
fn new_name(number: u32) -> String {
    format!(".partial-{}-{number}", std::process::id())
}

/// Make something new with `create`, which fails when the name is taken.
fn create_new<T>(create: impl Fn(&OsStr) -> std::io::Result<T>) -> std::io::Result<(OsString, T)> {
    for number in 0..TRIES {
        let name = OsString::from(new_name(number));
        match create(&name) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            other => return other.map(|made| (name, made)),
        }
    }
    Err(ErrorKind::AlreadyExists.into())
}

/// The folders of `below`, a path that stays in its folder, and its name.
fn parts_of(below: &Path) -> Result<(Vec<OsString>, OsString)> {
    let mut parts = Vec::new();
    for part in below.components() {
        let Component::Normal(part) = part else {
            bail!("{}: its path leaves the folder", shown(below));
        };
        parts.push(part.to_os_string());
    }
    let name = parts.pop().ok_or_else(|| eyre!("a file without a name"))?;
    Ok((parts, name))
}

/// Whether a source file's name in a binding is plain parts below a folder, the same on
/// every system.
pub fn is_plain(name: &str) -> bool {
    let odd = |c: char| matches!(c, '\\' | ':') || c.is_control();
    name.len() <= MAX_NAME
        && !name.contains(odd)
        && name.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// A path on one line, whatever it holds.
pub fn shown(path: &Path) -> String {
    let escaped = path.to_string_lossy().escape_debug().to_string();
    escaped.replace("\\\"", "\"").replace("\\'", "'")
}

/// All of `from`, if it is no larger than `max`.
pub fn read_up_to(from: impl Read, max: u64, what: &str) -> Result<Vec<u8>> {
    let mut bytes = vec![];
    from.take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| eyre!("{what}: {e}"))?;
    if bytes.len() as u64 > max {
        bail!("{what} is larger than {} MB", max >> 20);
    }
    Ok(bytes)
}

/// A gzipped text, unpacked.
pub fn unpack(packed: &[u8], max: u64, what: &str) -> Result<String> {
    let bytes = read_up_to(flate2::read::GzDecoder::new(packed), max, what)?;
    String::from_utf8(bytes).map_err(|e| eyre!("{what}: {e}"))
}

/// The text of a file the user named, unpacked when its name ends in `.gz`.
pub fn read_text(path: &Path, max: u64) -> Result<String> {
    let what = path.display().to_string();
    let file = File::open(path).map_err(|e| eyre!("{what}: {e}"))?;
    let bytes = read_up_to(file, max, &what)?;
    if path.extension().is_some_and(|x| x == "gz") {
        return unpack(&bytes, max, &what);
    }
    String::from_utf8(bytes).map_err(|e| eyre!("{what}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};

    /// A new folder of this test, without links in its path.
    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ct-cairo-files-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("out")).unwrap();
        dir.canonicalize().unwrap()
    }

    fn put(folder: &Path, below: &str, text: &str) -> Result<()> {
        Folder::named(folder)?.write(Path::new(below), text.as_bytes())
    }

    fn put_by_path(folder: &Path, name: &str, text: &str) -> Result<()> {
        Folder::named(folder)?
            .write_by_path(name, |dir| Ok(fs::write(dir.join(name), text)?))
            .map(|_| ())
    }

    fn names(folder: &Path) -> Vec<String> {
        let entries = fs::read_dir(folder).unwrap();
        let mut names: Vec<_> = entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_file_replaces_what_is_there_and_its_folders_are_made() {
        let root = scratch("replaces");
        let (out, outside) = (root.join("out"), root.join("outside"));
        put(&out, "a/b/new", "1").unwrap();
        assert_eq!(fs::read_to_string(out.join("a/b/new")).unwrap(), "1");
        for way in [put, put_by_path] {
            fs::write(&outside, "outside").unwrap();
            for name in ["link", "nowhere", "same", "old"] {
                let _ = fs::remove_file(out.join(name));
            }
            symlink(&outside, out.join("link")).unwrap();
            symlink(root.join("missing"), out.join("nowhere")).unwrap();
            fs::hard_link(&outside, out.join("same")).unwrap();
            fs::write(out.join("old"), "old").unwrap();
            for name in ["link", "nowhere", "same", "old"] {
                way(&out, name, "2").unwrap();
                assert!(fs::symlink_metadata(out.join(name)).unwrap().is_file());
                assert_eq!(fs::read_to_string(out.join(name)).unwrap(), "2");
            }
            assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
            assert!(!root.join("missing").exists());
            assert_eq!(names(&out), ["a", "link", "nowhere", "old", "same"]);
        }
    }

    #[test]
    fn a_folder_that_is_a_link_is_refused_below_the_named_one() {
        let root = scratch("linked-folder");
        let (out, outside) = (root.join("out"), root.join("outside"));
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("there"), "").unwrap();
        symlink(&outside, out.join("link")).unwrap();
        for below in ["link/a", "link/b/a"] {
            let error = put(&out, below, "1").unwrap_err().to_string();
            assert!(error.ends_with("is a link"), "{below}: {error}");
        }
        let read = Folder::named(&out).unwrap();
        let error = read.read(Path::new("link/there"), 9).unwrap_err();
        assert!(error.to_string().ends_with("is a link"), "{error}");
        assert_eq!(names(&outside), ["there"]);
        // The folder the user named may be one.
        put(&out.join("link"), "a", "1").unwrap();
        assert_eq!(names(&outside), ["a", "there"]);
    }

    #[test]
    fn a_file_stays_in_its_folder() {
        let root = scratch("stays");
        let out = root.join("out");
        fs::write(root.join("a"), "outside").unwrap();
        let folder = Folder::named(&out).unwrap();
        for below in ["../a", "b/../../a", "/a", ""] {
            assert!(put(&out, below, "1").is_err(), "{below}");
            assert!(folder.read(Path::new(below), 9).is_err(), "{below}");
        }
        assert_eq!(fs::read_to_string(root.join("a")).unwrap(), "outside");
        assert_eq!(names(&root), ["a", "out"]);
        assert!(names(&out).is_empty());
    }

    #[test]
    fn a_file_keeps_its_rights_and_a_link_gives_none() {
        let root = scratch("rights");
        let out = root.join("out");
        let rights = |name: &str| {
            let found = fs::symlink_metadata(out.join(name)).unwrap();
            assert!(found.is_file());
            found.permissions().mode() & 0o777
        };
        fs::write(out.join("ordinary"), "").unwrap();
        for way in [put, put_by_path] {
            for mode in [0o600, 0o640, 0o400, 0o666] {
                for name in ["a", "behind"] {
                    fs::write(out.join(name), "old").unwrap();
                    fs::set_permissions(out.join(name), fs::Permissions::from_mode(mode)).unwrap();
                }
                symlink(out.join("behind"), out.join("link")).unwrap();
                way(&out, "a", "new").unwrap();
                way(&out, "link", "new").unwrap();
                assert_eq!(rights("a"), mode);
                assert_eq!(rights("link"), rights("ordinary"));
                assert_eq!(rights("behind"), mode);
                for name in ["a", "behind", "link"] {
                    fs::remove_file(out.join(name)).unwrap();
                }
            }
        }
    }

    #[test]
    fn what_is_no_file_is_not_replaced() {
        let root = scratch("no-file");
        let out = root.join("out");
        let _socket = std::os::unix::net::UnixListener::bind(out.join("socket")).unwrap();
        for way in [put, put_by_path] {
            let error = way(&out, "socket", "1").unwrap_err().to_string();
            assert!(error.ends_with("is no ordinary file"), "{error}");
            let found = fs::symlink_metadata(out.join("socket")).unwrap();
            assert!(!found.is_file());
            assert_eq!(names(&out), ["socket"]);
        }
    }

    /// A file that can't be put in its place leaves nothing behind, and a name that is
    /// taken, as by a link, is passed over.
    #[test]
    fn a_new_file_has_a_name_of_its_own() {
        let root = scratch("own-name");
        let out = root.join("out");
        fs::create_dir(out.join("folder")).unwrap();
        assert!(put(&out, "folder", "1").is_err());
        assert!(put_by_path(&out, "folder", "1").is_err());
        let folder = Folder::named(&out).unwrap();
        let failed = folder.write_by_path("x", |dir| {
            fs::write(dir.join("x"), "half")?;
            bail!("it stopped") as Result<()>
        });
        assert!(failed.unwrap_err().to_string().ends_with("it stopped"));
        assert_eq!(names(&out), ["folder"]);

        symlink(root.join("missing"), out.join(new_name(0))).unwrap();
        put(&out, "a", "1").unwrap();
        put_by_path(&out, "b", "1").unwrap();
        assert!(!root.join("missing").exists());
        assert_eq!(names(&out), [new_name(0).as_str(), "a", "b", "folder"]);
    }

    #[test]
    fn a_name_in_a_binding_is_plain_parts() {
        for name in ["lib.cairo", "core@2.15.0/src/a b.cairo", "x/..y/.z/é.cairo"] {
            assert!(is_plain(name), "{name}");
        }
        for name in [
            "", "/a", "a/", "a//b", ".", "./a", "..", "../a", "a/../b", "a/..", "a\\b", "..\\a",
            "C:/a", "a/C:b", "a\nb", "a\0b",
        ] {
            assert!(!is_plain(name), "{name:?}");
        }
        let long = |n: usize| "a/".repeat(n / 2 - 1) + "ab";
        assert!(is_plain(&long(MAX_NAME)) && !is_plain(&long(MAX_NAME + 2)));
    }

    #[test]
    fn a_limit_is_the_largest_size_that_is_read() {
        let of = |n: u64, max| read_up_to(std::io::repeat(b' ').take(n), max, "it");
        assert_eq!(of(1 << 20, 1 << 20).unwrap().len(), 1 << 20);
        let error = of((1 << 20) + 1, 1 << 20).unwrap_err().to_string();
        assert_eq!(error, "it is larger than 1 MB");
    }
}
