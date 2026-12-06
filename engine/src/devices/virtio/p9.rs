//! A shared folder: a virtio-9p device (type 9) serving a host directory in 9P2000.L, the
//! dialect Linux mounts with `mount -t 9p -o trans=virtio,version=9p2000.L TAG /mnt`.
//!
//! Each request is one chain: the T-message, then room for the R-message. Fids name paths
//! relative to the shared directory; `..` never climbs above it, names holding separators
//! or Windows' special characters are refused, and links on the host (symbolic links,
//! junctions) are shown as links but never followed: the guest resolves them itself, inside
//! its own view of the share.

use std::collections::HashMap;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::{Queues, VirtioDevice};

const MOUNT_TAG: u64 = 1;
const VERSION: &str = "9P2000.L";
const MAX_MESSAGE: u32 = 1 << 20;
/// size[4] type[1] tag[2] count[4]: what precedes the data of Rread and Rreaddir.
const IO_HEADER: u32 = 11;

// Message types (T; the R answer is one more).
const TLERROR: u8 = 6;
const TSTATFS: u8 = 8;
const TLOPEN: u8 = 12;
const TLCREATE: u8 = 14;
const TSYMLINK: u8 = 16;
const TMKNOD: u8 = 18;
const TRENAME: u8 = 20;
const TREADLINK: u8 = 22;
const TGETATTR: u8 = 24;
const TSETATTR: u8 = 26;
const TXATTRWALK: u8 = 30;
const TXATTRCREATE: u8 = 32;
const TREADDIR: u8 = 40;
const TFSYNC: u8 = 50;
const TLOCK: u8 = 52;
const TGETLOCK: u8 = 54;
const TLINK: u8 = 70;
const TMKDIR: u8 = 72;
const TRENAMEAT: u8 = 74;
const TUNLINKAT: u8 = 76;
const TVERSION: u8 = 100;
const TAUTH: u8 = 102;
const TATTACH: u8 = 104;
const TFLUSH: u8 = 108;
const TWALK: u8 = 110;
const TREAD: u8 = 116;
const TWRITE: u8 = 118;
const TCLUNK: u8 = 120;
const TREMOVE: u8 = 122;

// Linux error numbers, as Rlerror carries them.
const EPERM: u32 = 1;
const ENOENT: u32 = 2;
const EIO: u32 = 5;
const EBADF: u32 = 9;
const EACCES: u32 = 13;
const EBUSY: u32 = 16;
const EEXIST: u32 = 17;
const ENOTDIR: u32 = 20;
const EISDIR: u32 = 21;
const EINVAL: u32 = 22;
const ENOSPC: u32 = 28;
const ENAMETOOLONG: u32 = 36;
const ENOTEMPTY: u32 = 39;
const ELOOP: u32 = 40;
const ENODATA: u32 = 61;
const EOPNOTSUPP: u32 = 95;

// Qid types.
const QT_DIR: u8 = 0x80;
const QT_SYMLINK: u8 = 0x02;
const QT_FILE: u8 = 0;
// Mode bits.
const S_IFDIR: u32 = 0o040_000;
const S_IFREG: u32 = 0o100_000;
const S_IFLNK: u32 = 0o120_000;
// Open flags (Linux's, as 9P2000.L passes them).
const O_ACCMODE: u32 = 3;
const O_WRONLY: u32 = 1;
const O_RDWR: u32 = 2;
const O_EXCL: u32 = 0o200;
const O_TRUNC: u32 = 0o1000;
const O_APPEND: u32 = 0o2000;
const AT_REMOVEDIR: u32 = 0x200;
// Tsetattr's valid bits.
const SET_MODE: u32 = 0x01;
const SET_SIZE: u32 = 0x08;
const SET_ATIME: u32 = 0x10;
const SET_MTIME: u32 = 0x20;
const SET_ATIME_SET: u32 = 0x80;
const SET_MTIME_SET: u32 = 0x100;
/// Rgetattr fills the basic fields: mode through blocks.
const GETATTR_BASIC: u64 = 0x7FF;
const V9FS_MAGIC: u32 = 0x0102_1997;
// Windows.
const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
/// 1601 to 1970, in 100 ns units.
const FILETIME_UNIX: u64 = 116_444_736_000_000_000;

type Result<T> = std::result::Result<T, u32>;

/// The virtio-9p device: one request queue, the mount tag in its configuration.
pub struct P9 {
    tag: String,
    server: Server,
}

impl P9 {
    /// Shares `root` under `tag`.
    pub fn new(tag: &str, root: &Path) -> io::Result<Self> {
        Ok(Self {
            tag: tag.to_owned(),
            server: Server::new(root)?,
        })
    }
}

impl VirtioDevice for P9 {
    fn device_type(&self) -> u16 {
        9
    }

    fn features(&self) -> u64 {
        MOUNT_TAG
    }

    fn queue_count(&self) -> usize {
        1
    }

    fn config(&self) -> Vec<u8> {
        let mut config = (self.tag.len() as u16).to_le_bytes().to_vec();
        config.extend(self.tag.as_bytes());
        config
    }

    fn notify(&mut self, queue: usize, queues: &mut Queues) {
        while let Some(chain) = queues.pop(queue) {
            let request = queues.read(&chain);
            let answer = self.server.handle(&request);
            queues.answer(queue, &chain, &answer);
        }
    }

    fn reset(&mut self) {
        self.server.fids.clear();
    }
}

/// Little-endian fields of a T-message.
struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn bytes(&mut self, count: usize) -> Result<&[u8]> {
        if self.0.len() < count {
            return Err(EINVAL);
        }
        let (head, rest) = self.0.split_at(count);
        self.0 = rest;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.bytes(1)?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.bytes(2)?.try_into().expect("2 bytes")))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().expect("4 bytes")))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().expect("8 bytes")))
    }

    fn string(&mut self) -> Result<String> {
        let length = usize::from(self.u16()?);
        String::from_utf8(self.bytes(length)?.to_vec()).map_err(|_| EINVAL)
    }
}

/// The body of an R-message.
#[derive(Default)]
struct Writer(Vec<u8>);

impl Writer {
    fn u8(&mut self, value: u8) {
        self.0.push(value);
    }

    fn u16(&mut self, value: u16) {
        self.0.extend(value.to_le_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.0.extend(value.to_le_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.0.extend(value.to_le_bytes());
    }

    fn string(&mut self, text: &str) {
        self.u16(text.len() as u16);
        self.0.extend(text.as_bytes());
    }

    fn qid(&mut self, qid: Qid) {
        self.u8(qid.kind);
        self.u32(qid.version);
        self.u64(qid.path);
    }
}

/// A message: size, type, tag, body.
fn frame(kind: u8, tag: u16, body: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(7 + body.len());
    message.extend((7 + body.len() as u32).to_le_bytes());
    message.push(kind);
    message.extend(tag.to_le_bytes());
    message.extend(body);
    message
}

/// What the server calls a file: its type, a version, and a number unique to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Qid {
    kind: u8,
    version: u32,
    path: u64,
}

/// What an open fid holds.
enum Open {
    File { file: File, append: bool },
    /// A snapshot of the directory, read at open: offsets index it.
    Dir(Vec<(String, Qid)>),
    /// Extended attributes: there are none.
    Xattr,
}

struct Fid {
    /// Relative to the share, made of checked names only.
    path: PathBuf,
    uid: u32,
    open: Option<Open>,
}

struct Server {
    /// The shared directory, as a verbatim (`\\?\`) path: Windows applies no name rules
    /// (device names, trailing dots) under it.
    root: PathBuf,
    fids: HashMap<u32, Fid>,
    msize: u32,
}

/// The Linux error number for a host error.
fn errno(error: &io::Error) -> u32 {
    match error.raw_os_error() {
        Some(2 | 3) => return ENOENT,
        Some(5) => return EACCES,
        Some(32 | 33) => return EBUSY,
        Some(80 | 183) => return EEXIST,
        Some(112) => return ENOSPC,
        Some(123) => return EINVAL,
        Some(145) => return ENOTEMPTY,
        Some(206) => return ENAMETOOLONG,
        Some(267) => return ENOTDIR,
        _ => {}
    }
    match error.kind() {
        io::ErrorKind::NotFound => ENOENT,
        io::ErrorKind::PermissionDenied => EACCES,
        io::ErrorKind::AlreadyExists => EEXIST,
        io::ErrorKind::DirectoryNotEmpty => ENOTEMPTY,
        io::ErrorKind::NotADirectory => ENOTDIR,
        io::ErrorKind::IsADirectory => EISDIR,
        _ => EIO,
    }
}

fn host<T>(result: io::Result<T>) -> Result<T> {
    result.map_err(|error| errno(&error))
}

/// A name the guest may use for a file: one component, nothing Windows reads specially.
fn check_name(name: &str) -> Result<()> {
    const FORBIDDEN: &[char] = &['/', '\\', ':', '*', '?', '"', '<', '>', '|'];
    if name.is_empty() || name == "." || name == ".." || name.contains(FORBIDDEN) || name.chars().any(char::is_control) {
        return Err(EINVAL);
    }
    if name.len() > 255 {
        return Err(ENAMETOOLONG);
    }
    Ok(())
}

fn is_link(metadata: &Metadata) -> bool {
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 && metadata.file_type().is_symlink()
}

/// A stable number for a path: Windows names ignore case, so the hash does too.
fn path_number(relative: &Path) -> u64 {
    let text = relative.to_string_lossy().to_lowercase();
    text.bytes()
        .fold(0xCBF2_9CE4_8422_2325u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01B3))
}

fn qid(relative: &Path, metadata: &Metadata) -> Qid {
    let kind = if is_link(metadata) {
        QT_SYMLINK
    } else if metadata.is_dir() {
        QT_DIR
    } else {
        QT_FILE
    };
    Qid {
        kind,
        version: if kind == QT_FILE { metadata.last_write_time() as u32 } else { 0 },
        path: path_number(relative),
    }
}

/// Seconds and nanoseconds since 1970 from a Windows FILETIME.
fn unix_time(filetime: u64) -> (u64, u64) {
    let nanos = filetime.saturating_sub(FILETIME_UNIX) * 100;
    (nanos / 1_000_000_000, nanos % 1_000_000_000)
}

fn system_time(seconds: u64, nanos: u64) -> SystemTime {
    UNIX_EPOCH + Duration::new(seconds, nanos.min(999_999_999) as u32)
}

fn mode(metadata: &Metadata) -> u32 {
    if is_link(metadata) {
        S_IFLNK | 0o777
    } else if metadata.is_dir() {
        S_IFDIR | 0o755
    } else if metadata.file_attributes() & FILE_ATTRIBUTE_READONLY != 0 {
        S_IFREG | 0o444
    } else {
        S_IFREG | 0o644
    }
}

/// Removes `path`, clearing the read-only attribute if that is what stops it, as Linux lets
/// the owner of a directory delete read-only files in it.
fn remove(path: &Path, directory: bool) -> io::Result<()> {
    let attempt = || if directory { fs::remove_dir(path) } else { fs::remove_file(path) };
    match attempt() {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            let mut permissions = fs::symlink_metadata(path)?.permissions();
            if !permissions.readonly() {
                return Err(error);
            }
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            fs::set_permissions(path, permissions)?;
            attempt()
        }
        other => other,
    }
}

impl Server {
    fn new(root: &Path) -> io::Result<Self> {
        let root = fs::canonicalize(root)?;
        if !root.is_dir() {
            return Err(io::Error::new(io::ErrorKind::NotADirectory, format!("{} is not a folder", root.display())));
        }
        Ok(Self {
            root,
            fids: HashMap::new(),
            msize: 8192,
        })
    }

    /// One T-message in, its R-message out.
    fn handle(&mut self, request: &[u8]) -> Vec<u8> {
        let mut reader = Reader(request);
        let header = (|| Ok::<_, u32>((reader.u32()?, reader.u8()?, reader.u16()?)))();
        let Ok((_, kind, tag)) = header else {
            return frame(TLERROR + 1, u16::MAX, &EINVAL.to_le_bytes());
        };
        let mut writer = Writer::default();
        match self.dispatch(kind, &mut reader, &mut writer) {
            Ok(()) => frame(kind + 1, tag, &writer.0),
            Err(code) => frame(TLERROR + 1, tag, &code.to_le_bytes()),
        }
    }

    fn fid(&self, fid: u32) -> Result<&Fid> {
        self.fids.get(&fid).ok_or(EBADF)
    }

    fn fid_mut(&mut self, fid: u32) -> Result<&mut Fid> {
        self.fids.get_mut(&fid).ok_or(EBADF)
    }

    fn host_path(&self, relative: &Path) -> PathBuf {
        self.root.join(relative)
    }

    fn metadata(&self, relative: &Path) -> Result<Metadata> {
        host(fs::symlink_metadata(self.host_path(relative)))
    }

    fn qid_of(&self, relative: &Path) -> Result<Qid> {
        Ok(qid(relative, &self.metadata(relative)?))
    }

    /// `name` in directory fid `fid`, checked.
    fn child(&self, fid: u32, name: &str) -> Result<PathBuf> {
        check_name(name)?;
        let directory = &self.fid(fid)?.path;
        if !self.metadata(directory)?.is_dir() {
            return Err(ENOTDIR);
        }
        Ok(directory.join(name))
    }

    /// Fids under `from` follow a rename to `to`.
    fn renamed(&mut self, from: &Path, to: &Path) {
        for fid in self.fids.values_mut() {
            if let Ok(rest) = fid.path.strip_prefix(from) {
                fid.path = to.join(rest);
            }
        }
    }

    fn dispatch(&mut self, kind: u8, r: &mut Reader, w: &mut Writer) -> Result<()> {
        match kind {
            TVERSION => {
                let msize = r.u32()?;
                let version = r.string()?;
                self.fids.clear();
                self.msize = msize.clamp(4096, MAX_MESSAGE);
                w.u32(self.msize);
                w.string(if version == VERSION { VERSION } else { "unknown" });
            }
            TAUTH => return Err(EOPNOTSUPP),
            TATTACH => {
                let (fid, _afid, _uname, _aname) = (r.u32()?, r.u32()?, r.string()?, r.string()?);
                let uid = r.u32().unwrap_or(0);
                let uid = if uid == u32::MAX { 0 } else { uid };
                let qid = self.qid_of(Path::new(""))?;
                self.fids.insert(fid, Fid { path: PathBuf::new(), uid, open: None });
                w.qid(qid);
            }
            TFLUSH => {}
            TWALK => self.walk(r, w)?,
            TCLUNK => {
                self.fids.remove(&r.u32()?).ok_or(EBADF)?;
            }
            TREMOVE => {
                let fid = self.fids.remove(&r.u32()?).ok_or(EBADF)?;
                if fid.path.as_os_str().is_empty() {
                    return Err(EBUSY);
                }
                let directory = self.metadata(&fid.path)?.is_dir();
                drop(fid.open);
                host(remove(&self.host_path(&fid.path), directory))?;
            }
            TSTATFS => {
                r.u32()?;
                self.statfs(w);
            }
            TLOPEN => {
                let (fid, flags) = (r.u32()?, r.u32()?);
                let path = self.fid(fid)?.path.clone();
                let metadata = self.metadata(&path)?;
                let open = if is_link(&metadata) {
                    return Err(ELOOP);
                } else if metadata.is_dir() {
                    Open::Dir(self.snapshot(&path)?)
                } else {
                    let file = host(self.open_options(flags).open(self.host_path(&path)))?;
                    Open::File { file, append: flags & O_APPEND != 0 }
                };
                self.fid_mut(fid)?.open = Some(open);
                w.qid(qid(&path, &metadata));
                w.u32(0);
            }
            TLCREATE => {
                let (fid, name, flags, _mode, _gid) = (r.u32()?, r.string()?, r.u32()?, r.u32()?, r.u32()?);
                let path = self.child(fid, &name)?;
                let mut options = self.open_options(flags);
                if flags & O_EXCL != 0 {
                    options.create_new(true);
                } else {
                    options.create(true);
                }
                options.write(true);
                let file = host(options.open(self.host_path(&path)))?;
                let qid = self.qid_of(&path)?;
                let entry = self.fid_mut(fid)?;
                entry.path = path;
                entry.open = Some(Open::File { file, append: flags & O_APPEND != 0 });
                w.qid(qid);
                w.u32(0);
            }
            TMKDIR => {
                let (fid, name, _mode, _gid) = (r.u32()?, r.string()?, r.u32()?, r.u32()?);
                let path = self.child(fid, &name)?;
                host(fs::create_dir(self.host_path(&path)))?;
                w.qid(self.qid_of(&path)?);
            }
            TSYMLINK | TMKNOD => return Err(EOPNOTSUPP),
            TREADLINK => {
                let path = &self.fid(r.u32()?)?.path;
                let target = host(fs::read_link(self.host_path(path)))?;
                w.string(&target.to_string_lossy().replace('\\', "/"));
            }
            TLINK => {
                let (directory, fid, name) = (r.u32()?, r.u32()?, r.string()?);
                let target = self.child(directory, &name)?;
                let source = &self.fid(fid)?.path;
                host(fs::hard_link(self.host_path(source), self.host_path(&target)))?;
            }
            TGETATTR => {
                let fid = r.u32()?;
                self.getattr(fid, w)?;
            }
            TSETATTR => self.setattr(r)?,
            TXATTRWALK => {
                let (fid, new_fid, name) = (r.u32()?, r.u32()?, r.string()?);
                if !name.is_empty() {
                    return Err(ENODATA);
                }
                let entry = self.fid(fid)?;
                let clone = Fid { path: entry.path.clone(), uid: entry.uid, open: Some(Open::Xattr) };
                self.fids.insert(new_fid, clone);
                w.u64(0);
            }
            TXATTRCREATE => return Err(EOPNOTSUPP),
            TREADDIR => self.readdir(r, w)?,
            TREAD => self.read(r, w)?,
            TWRITE => self.write(r, w)?,
            TFSYNC => {
                if let Some(Open::File { file, .. }) = &self.fid(r.u32()?)?.open {
                    host(file.sync_all())?;
                }
            }
            TLOCK => {
                // Locks stay inside the guest: no other client shares the folder through 9P.
                r.u32()?;
                w.u8(0);
            }
            TGETLOCK => {
                let (_fid, _kind, start, length, process, client) =
                    (r.u32()?, r.u8()?, r.u64()?, r.u64()?, r.u32()?, r.string()?);
                w.u8(2); // F_UNLCK: nobody holds it.
                w.u64(start);
                w.u64(length);
                w.u32(process);
                w.string(&client);
            }
            TRENAME => {
                let (fid, directory, name) = (r.u32()?, r.u32()?, r.string()?);
                let to = self.child(directory, &name)?;
                let from = self.fid(fid)?.path.clone();
                self.rename(&from, &to)?;
            }
            TRENAMEAT => {
                let (old_directory, old_name, new_directory, new_name) = (r.u32()?, r.string()?, r.u32()?, r.string()?);
                let from = self.child(old_directory, &old_name)?;
                let to = self.child(new_directory, &new_name)?;
                self.rename(&from, &to)?;
            }
            TUNLINKAT => {
                let (directory, name, flags) = (r.u32()?, r.string()?, r.u32()?);
                let path = self.child(directory, &name)?;
                host(remove(&self.host_path(&path), flags & AT_REMOVEDIR != 0))?;
            }
            _ => return Err(EOPNOTSUPP),
        }
        Ok(())
    }

    fn walk(&mut self, r: &mut Reader, w: &mut Writer) -> Result<()> {
        let (fid, new_fid, count) = (r.u32()?, r.u32()?, r.u16()?);
        let names = (0..count).map(|_| r.string()).collect::<Result<Vec<_>>>()?;
        let start = self.fid(fid)?;
        let (mut path, uid) = (start.path.clone(), start.uid);
        let mut qids = Vec::new();
        for name in &names {
            let step = if name == ".." {
                path.parent().map(Path::to_path_buf).unwrap_or_default()
            } else {
                // A link is an end: walking through it would follow it on the host.
                if !path.as_os_str().is_empty() && is_link(&self.metadata(&path)?) {
                    break;
                }
                if check_name(name).is_err() {
                    break;
                }
                path.join(name)
            };
            match self.qid_of(&step) {
                Ok(qid) => {
                    qids.push(qid);
                    path = step;
                }
                Err(code) if qids.is_empty() => return Err(code),
                Err(_) => break,
            }
        }
        if qids.is_empty() && !names.is_empty() {
            return Err(ENOENT);
        }
        if qids.len() == names.len() {
            self.fids.insert(new_fid, Fid { path, uid, open: None });
        }
        w.u16(qids.len() as u16);
        for qid in qids {
            w.qid(qid);
        }
        Ok(())
    }

    fn open_options(&self, flags: u32) -> OpenOptions {
        let mut options = OpenOptions::new();
        match flags & O_ACCMODE {
            O_WRONLY => options.write(true),
            O_RDWR => options.read(true).write(true),
            _ => options.read(true),
        };
        if flags & O_TRUNC != 0 {
            options.write(true).truncate(true);
        }
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        options
    }

    fn snapshot(&self, relative: &Path) -> Result<Vec<(String, Qid)>> {
        let mut entries = vec![(".".to_owned(), self.qid_of(relative)?)];
        let parent = relative.parent().unwrap_or(relative);
        entries.push(("..".to_owned(), self.qid_of(parent)?));
        for entry in host(fs::read_dir(self.host_path(relative)))?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Ok(metadata) = entry.metadata() {
                entries.push((name.clone(), qid(&relative.join(&name), &metadata)));
            }
        }
        Ok(entries)
    }

    fn readdir(&mut self, r: &mut Reader, w: &mut Writer) -> Result<()> {
        let (fid, offset, count) = (r.u32()?, r.u64()?, r.u32()?);
        let limit = count.min(self.msize - IO_HEADER) as usize;
        let path = self.fid(fid)?.path.clone();
        // A new pass over the directory sees its changes.
        if offset == 0 {
            let fresh = self.snapshot(&path)?;
            self.fid_mut(fid)?.open = Some(Open::Dir(fresh));
        }
        let Some(Open::Dir(entries)) = &self.fid(fid)?.open else {
            return Err(EBADF);
        };
        let mut data = Writer::default();
        for (index, (name, qid)) in entries.iter().enumerate().skip(offset as usize) {
            let size = 13 + 8 + 1 + 2 + name.len();
            if data.0.len() + size > limit {
                break;
            }
            data.qid(*qid);
            data.u64(index as u64 + 1);
            data.u8(match qid.kind {
                QT_DIR => 4,
                QT_SYMLINK => 10,
                _ => 8,
            });
            data.string(name);
        }
        w.u32(data.0.len() as u32);
        w.0.extend(data.0);
        Ok(())
    }

    fn read(&mut self, r: &mut Reader, w: &mut Writer) -> Result<()> {
        let (fid, offset, count) = (r.u32()?, r.u64()?, r.u32()?);
        let count = count.min(self.msize - IO_HEADER) as usize;
        let mut data = vec![0u8; count];
        let length = match &self.fid(fid)?.open {
            Some(Open::File { file, .. }) => {
                let mut total = 0;
                while total < count {
                    match host(file.seek_read(&mut data[total..], offset + total as u64))? {
                        0 => break,
                        read => total += read,
                    }
                }
                total
            }
            Some(Open::Xattr) => 0,
            _ => return Err(EBADF),
        };
        w.u32(length as u32);
        w.0.extend(&data[..length]);
        Ok(())
    }

    fn write(&mut self, r: &mut Reader, w: &mut Writer) -> Result<()> {
        let (fid, offset, count) = (r.u32()?, r.u64()?, r.u32()?);
        let data = r.bytes(count as usize)?;
        let Some(Open::File { file, append }) = &self.fid(fid)?.open else {
            return Err(EBADF);
        };
        let mut at = if *append { host(file.metadata())?.len() } else { offset };
        let mut rest = data;
        while !rest.is_empty() {
            let written = host(file.seek_write(rest, at))?;
            if written == 0 {
                return Err(EIO);
            }
            rest = &rest[written..];
            at += written as u64;
        }
        w.u32(count);
        Ok(())
    }

    fn getattr(&self, fid: u32, w: &mut Writer) -> Result<()> {
        let entry = self.fid(fid)?;
        let metadata = self.metadata(&entry.path)?;
        let size = if metadata.is_dir() { 4096 } else { metadata.file_size() };
        w.u64(GETATTR_BASIC);
        w.qid(qid(&entry.path, &metadata));
        w.u32(mode(&metadata));
        w.u32(entry.uid);
        w.u32(entry.uid);
        w.u64(if metadata.is_dir() { 2 } else { 1 });
        w.u64(0); // rdev
        w.u64(size);
        w.u64(4096);
        w.u64(size.div_ceil(512));
        let modified = unix_time(metadata.last_write_time());
        for (seconds, nanos) in [
            unix_time(metadata.last_access_time()),
            modified,
            modified,
            unix_time(metadata.creation_time()),
        ] {
            w.u64(seconds);
            w.u64(nanos);
        }
        w.u64(0); // gen
        w.u64(0); // data_version
        Ok(())
    }

    fn setattr(&mut self, r: &mut Reader) -> Result<()> {
        let (fid, valid, mode, _uid, _gid, size) = (r.u32()?, r.u32()?, r.u32()?, r.u32()?, r.u32()?, r.u64()?);
        let (atime, atime_nanos, mtime, mtime_nanos) = (r.u64()?, r.u64()?, r.u64()?, r.u64()?);
        let entry = self.fid(fid)?;
        let path = self.host_path(&entry.path);
        let metadata = self.metadata(&entry.path)?;
        if is_link(&metadata) {
            return Err(EPERM);
        }
        if valid & SET_SIZE != 0 {
            match &entry.open {
                Some(Open::File { file, .. }) if file.set_len(size).is_ok() => {}
                _ => host(OpenOptions::new().write(true).open(&path).and_then(|file| file.set_len(size)))?,
            }
        }
        if valid & (SET_ATIME | SET_MTIME) != 0 {
            let now = SystemTime::now();
            let mut times = fs::FileTimes::new();
            if valid & SET_ATIME != 0 {
                times = times.set_accessed(if valid & SET_ATIME_SET != 0 { system_time(atime, atime_nanos) } else { now });
            }
            if valid & SET_MTIME != 0 {
                times = times.set_modified(if valid & SET_MTIME_SET != 0 { system_time(mtime, mtime_nanos) } else { now });
            }
            let file = host(
                OpenOptions::new()
                    .access_mode(FILE_WRITE_ATTRIBUTES)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(&path),
            )?;
            host(file.set_times(times))?;
        }
        // Only files carry the read-only bit as Linux means it: no write permission.
        if valid & SET_MODE != 0 && !metadata.is_dir() {
            let mut permissions = metadata.permissions();
            permissions.set_readonly(mode & 0o222 == 0);
            host(fs::set_permissions(&path, permissions))?;
        }
        Ok(())
    }

    fn rename(&mut self, from: &Path, to: &Path) -> Result<()> {
        if from.as_os_str().is_empty() {
            return Err(EBUSY);
        }
        host(fs::rename(self.host_path(from), self.host_path(to)))?;
        self.renamed(from, to);
        Ok(())
    }

    fn statfs(&self, w: &mut Writer) {
        let (mut free, mut total) = (0u64, 0u64);
        let wide: Vec<u16> = self.root.as_os_str().encode_wide_null();
        // SAFETY: a NUL-terminated path and three valid out pointers (one null).
        unsafe {
            windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free,
                &mut total,
                std::ptr::null_mut(),
            )
        };
        const BLOCK: u64 = 4096;
        w.u32(V9FS_MAGIC);
        w.u32(BLOCK as u32);
        w.u64(total / BLOCK);
        w.u64(free / BLOCK);
        w.u64(free / BLOCK);
        w.u64(1 << 24); // files
        w.u64(1 << 23); // free file slots
        w.u64(path_number(&self.root));
        w.u32(255);
    }
}

trait EncodeWideNull {
    fn encode_wide_null(&self) -> Vec<u16>;
}

impl EncodeWideNull for std::ffi::OsStr {
    fn encode_wide_null(&self) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        self.encode_wide().chain(Some(0)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A T-message from its type and body.
    fn request(kind: u8, body: impl FnOnce(&mut Writer)) -> Vec<u8> {
        let mut writer = Writer::default();
        body(&mut writer);
        frame(kind, 1, &writer.0)
    }

    /// Sends a request; returns the answer's type and body.
    fn call(server: &mut Server, kind: u8, body: impl FnOnce(&mut Writer)) -> (u8, Vec<u8>) {
        let answer = server.handle(&request(kind, body));
        let size = u32::from_le_bytes(answer[0..4].try_into().unwrap()) as usize;
        assert_eq!(size, answer.len());
        (answer[4], answer[7..].to_vec())
    }

    fn error(answer: &(u8, Vec<u8>)) -> Option<u32> {
        (answer.0 == TLERROR + 1).then(|| u32::from_le_bytes(answer.1[0..4].try_into().unwrap()))
    }

    struct Share {
        dir: PathBuf,
        server: Server,
    }

    impl Drop for Share {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.dir).ok();
        }
    }

    fn share(name: &str) -> Share {
        let base = std::env::temp_dir().join(format!("virtualmachine-9p-{name}-{}", std::process::id()));
        fs::remove_dir_all(&base).ok();
        let dir = base.join("share");
        fs::create_dir_all(dir.join("docs")).unwrap();
        fs::write(dir.join("docs").join("hello.txt"), b"hello, guest").unwrap();
        fs::write(base.join("secret.txt"), b"outside").unwrap();
        let mut server = Server::new(&dir).unwrap();
        let answer = call(&mut server, TVERSION, |w| {
            w.u32(65536);
            w.string(VERSION);
        });
        assert_eq!(answer.0, TVERSION + 1);
        let answer = call(&mut server, TATTACH, |w| {
            w.u32(0);
            w.u32(u32::MAX);
            w.string("root");
            w.string("");
            w.u32(1000);
        });
        assert_eq!(answer.0, TATTACH + 1);
        assert_eq!(answer.1[0], QT_DIR);
        Share { dir: base, server }
    }

    fn walk(server: &mut Server, fid: u32, new_fid: u32, names: &[&str]) -> (u8, Vec<u8>) {
        call(server, TWALK, |w| {
            w.u32(fid);
            w.u32(new_fid);
            w.u16(names.len() as u16);
            for name in names {
                w.string(name);
            }
        })
    }

    #[test]
    fn codec_round_trip() {
        let message = request(TWALK, |w| {
            w.u32(7);
            w.string("docs");
            w.u64(u64::MAX);
        });
        assert_eq!(&message[0..4], &(message.len() as u32).to_le_bytes());
        let mut reader = Reader(&message);
        assert_eq!(reader.u32(), Ok(message.len() as u32));
        assert_eq!(reader.u8(), Ok(TWALK));
        assert_eq!(reader.u16(), Ok(1));
        assert_eq!(reader.u32(), Ok(7));
        assert_eq!(reader.string().as_deref(), Ok("docs"));
        assert_eq!(reader.u64(), Ok(u64::MAX));
        assert_eq!(reader.u8(), Err(EINVAL));
    }

    #[test]
    fn reads_a_file() {
        let mut share = share("read");
        let server = &mut share.server;
        let answer = walk(server, 0, 1, &["docs", "hello.txt"]);
        assert_eq!(answer.0, TWALK + 1);
        assert_eq!(u16::from_le_bytes([answer.1[0], answer.1[1]]), 2);
        let answer = call(server, TLOPEN, |w| {
            w.u32(1);
            w.u32(0);
        });
        assert_eq!(error(&answer), None);
        let answer = call(server, TREAD, |w| {
            w.u32(1);
            w.u64(7);
            w.u32(100);
        });
        assert_eq!(&answer.1[4..], b"guest");
        let answer = call(server, TGETATTR, |w| {
            w.u32(1);
            w.u64(GETATTR_BASIC);
        });
        let mode = u32::from_le_bytes(answer.1[21..25].try_into().unwrap());
        assert_eq!(mode, S_IFREG | 0o644);
        let uid = u32::from_le_bytes(answer.1[25..29].try_into().unwrap());
        assert_eq!(uid, 1000);
        let size = u64::from_le_bytes(answer.1[49..57].try_into().unwrap());
        assert_eq!(size, 12);
    }

    #[test]
    fn stays_inside_the_share() {
        let mut share = share("escape");
        let server = &mut share.server;
        // `..` at the root stays at the root.
        let answer = walk(server, 0, 1, &["..", "..", "secret.txt"]);
        assert_eq!(answer.0, TWALK + 1);
        assert_eq!(u16::from_le_bytes([answer.1[0], answer.1[1]]), 2);
        assert!(!server.fids.contains_key(&1));
        for name in ["..\\secret.txt", "../secret.txt", "C:", "a:stream", "x*"] {
            assert_eq!(error(&walk(server, 0, 2, &[name])), Some(ENOENT), "{name}");
        }
        let answer = call(server, TLCREATE, |w| {
            w.u32(0);
            w.string("..");
            w.u32(O_RDWR);
            w.u32(0o644);
            w.u32(0);
        });
        assert_eq!(error(&answer), Some(EINVAL));
    }

    #[test]
    fn creates_writes_lists_renames_and_removes() {
        let mut share = share("write");
        let server = &mut share.server;
        walk(server, 0, 1, &["docs"]);
        walk(server, 1, 2, &[]);
        let answer = call(server, TLCREATE, |w| {
            w.u32(2);
            w.string("new.txt");
            w.u32(O_RDWR);
            w.u32(0o644);
            w.u32(0);
        });
        assert_eq!(error(&answer), None);
        let answer = call(server, TWRITE, |w| {
            w.u32(2);
            w.u64(0);
            w.u32(4);
            w.0.extend(b"data");
        });
        assert_eq!(answer.1, 4u32.to_le_bytes());
        call(server, TCLUNK, |w| w.u32(2));
        assert_eq!(fs::read(share_path(&share.dir, "docs/new.txt")).unwrap(), b"data");

        let server = &mut share.server;
        let answer = call(server, TMKDIR, |w| {
            w.u32(1);
            w.string("sub");
            w.u32(0o755);
            w.u32(0);
        });
        assert_eq!(answer.1[0], QT_DIR);
        walk(server, 1, 3, &[]);
        call(server, TLOPEN, |w| {
            w.u32(3);
            w.u32(0);
        });
        let answer = call(server, TREADDIR, |w| {
            w.u32(3);
            w.u64(0);
            w.u32(4096);
        });
        let listing = String::from_utf8_lossy(&answer.1);
        for name in ["hello.txt", "new.txt", "sub"] {
            assert!(listing.contains(name), "{name} listed");
        }
        let answer = call(server, TRENAMEAT, |w| {
            w.u32(1);
            w.string("new.txt");
            w.u32(1);
            w.string("moved.txt");
        });
        assert_eq!(error(&answer), None);
        let answer = call(server, TUNLINKAT, |w| {
            w.u32(1);
            w.string("moved.txt");
            w.u32(0);
        });
        assert_eq!(error(&answer), None);
        let answer = call(server, TUNLINKAT, |w| {
            w.u32(1);
            w.string("sub");
            w.u32(AT_REMOVEDIR);
        });
        assert_eq!(error(&answer), None);
        assert!(!share_path(&share.dir, "docs/moved.txt").exists());
        assert!(!share_path(&share.dir, "docs/sub").exists());
    }

    fn share_path(base: &Path, relative: &str) -> PathBuf {
        base.join("share").join(relative)
    }
}
