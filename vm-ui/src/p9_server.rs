//! Pure-Rust 9P2000.L TCP server for native Linux `/mnt/c` (and other Windows drive) mounts.
//!
//! Linux guest mounts via:
//!   mount -t 9p -o trans=tcp,port=5640,version=9p2000.L,aname=C,msize=65536 10.0.2.2 /mnt/c

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

pub const P9_ADDR: &str = "127.0.0.1:5640";
const DEFAULT_MSIZE: u32 = 131_072;

// 9P2000.L message types
const RLERROR: u8 = 7;
const TSTATFS: u8 = 8;
const RSTATFS: u8 = 9;
const TLOPEN: u8 = 12;
const RLOPEN: u8 = 13;
const TLCREATE: u8 = 14;
const RLCREATE: u8 = 15;
const TSYMLINK: u8 = 16;
const RSYMLINK: u8 = 17;
const TRENAME: u8 = 20;
const RRENAME: u8 = 21;
const TREADLINK: u8 = 22;
const RREADLINK: u8 = 23;
const TGETATTR: u8 = 24;
const RGETATTR: u8 = 25;
const TSETATTR: u8 = 26;
const RSETATTR: u8 = 27;
const TREADDIR: u8 = 40;
const RREADDIR: u8 = 41;
const TFSYNC: u8 = 50;
const RFSYNC: u8 = 51;
const TLOCK: u8 = 52;
const RLOCK: u8 = 53;
const TGETLOCK: u8 = 54;
const RGETLOCK: u8 = 55;
const TMKDIR: u8 = 72;
const RMKDIR: u8 = 73;
const TRENAMEAT: u8 = 74;
const RRENAMEAT: u8 = 75;
const TUNLINKAT: u8 = 76;
const RUNLINKAT: u8 = 77;
const TVERSION: u8 = 100;
const RVERSION: u8 = 101;
const TATTACH: u8 = 104;
const RATTACH: u8 = 105;
const TFLUSH: u8 = 108;
const RFLUSH: u8 = 109;
const TWALK: u8 = 110;
const RWALK: u8 = 111;
const TREAD: u8 = 116;
const RREAD: u8 = 117;
const TWRITE: u8 = 118;
const RWRITE: u8 = 119;
const TCLUNK: u8 = 120;
const RCLUNK: u8 = 121;
const TREMOVE: u8 = 122;
const RREMOVE: u8 = 123;

// Linux errno values
const ENOENT: u32 = 2;
const EIO: u32 = 5;
const EBADF: u32 = 9;
const EACCES: u32 = 13;
const EEXIST: u32 = 17;
const ENOTDIR: u32 = 20;
const EISDIR: u32 = 21;
const EINVAL: u32 = 22;
const ENOTEMPTY: u32 = 39;
const EOPNOTSUPP: u32 = 95;

// Linux open flags (x86_64)
const O_ACCMODE: u32 = 0o3;
const O_WRONLY: u32 = 0o1;
const O_RDWR: u32 = 0o2;
const O_CREAT: u32 = 0o100;
const O_TRUNC: u32 = 0o1000;
const O_APPEND: u32 = 0o2000;

// Linux stat mode bits
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;

// Qid types
const QTDIR: u8 = 0x80;
const QTSYMLINK: u8 = 0x02;
const QTFILE: u8 = 0x00;

// Dir entry types
const DT_DIR: u8 = 4;
const DT_REG: u8 = 8;
const DT_LNK: u8 = 10;

// P9_SETATTR_SIZE
const P9_SETATTR_SIZE: u32 = 0x0000_0008;
// AT_REMOVEDIR
const AT_REMOVEDIR: u32 = 0x200;

pub fn spawn_p9_server() {
    thread::spawn(|| {
        let Ok(listener) = TcpListener::bind(P9_ADDR) else {
            return;
        };
        for stream in listener.incoming().flatten() {
            let _ = stream.set_nodelay(true);
            thread::spawn(move || handle_connection(stream));
        }
    });
}

struct FidEntry {
    root: PathBuf,
    path: PathBuf,
    file: Option<File>,
}

struct WireReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> WireReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn u8(&mut self) -> Result<u8, u32> {
        if self.pos + 1 > self.buf.len() {
            return Err(EINVAL);
        }
        let v = self.buf[self.pos];
        self.pos += 1;
        Ok(v)
    }
    fn u16(&mut self) -> Result<u16, u32> {
        if self.pos + 2 > self.buf.len() {
            return Err(EINVAL);
        }
        let v = u16::from_le_bytes([self.buf[self.pos], self.buf[self.pos + 1]]);
        self.pos += 2;
        Ok(v)
    }
    fn u32(&mut self) -> Result<u32, u32> {
        if self.pos + 4 > self.buf.len() {
            return Err(EINVAL);
        }
        let v = u32::from_le_bytes(self.buf[self.pos..self.pos + 4].try_into().unwrap());
        self.pos += 4;
        Ok(v)
    }
    fn u64(&mut self) -> Result<u64, u32> {
        if self.pos + 8 > self.buf.len() {
            return Err(EINVAL);
        }
        let v = u64::from_le_bytes(self.buf[self.pos..self.pos + 8].try_into().unwrap());
        self.pos += 8;
        Ok(v)
    }
    fn string(&mut self) -> Result<String, u32> {
        let len = self.u16()? as usize;
        if self.pos + len > self.buf.len() {
            return Err(EINVAL);
        }
        let s = String::from_utf8_lossy(&self.buf[self.pos..self.pos + len]).to_string();
        self.pos += len;
        Ok(s)
    }
    fn bytes(&mut self, len: usize) -> Result<&'a [u8], u32> {
        if self.pos + len > self.buf.len() {
            return Err(EINVAL);
        }
        let slice = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(slice)
    }
}

struct WireWriter {
    buf: Vec<u8>,
}

impl WireWriter {
    fn new(msg_type: u8, tag: u16) -> Self {
        let mut buf = Vec::with_capacity(128);
        buf.extend_from_slice(&0u32.to_le_bytes()); // placeholder size
        buf.push(msg_type);
        buf.extend_from_slice(&tag.to_le_bytes());
        Self { buf }
    }
    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn string(&mut self, s: &str) {
        let b = s.as_bytes();
        self.u16(b.len().min(u16::MAX as usize) as u16);
        self.buf.extend_from_slice(&b[..b.len().min(u16::MAX as usize)]);
    }
    fn qid(&mut self, q: [u8; 13]) {
        self.buf.extend_from_slice(&q);
    }
    fn finish(mut self) -> Vec<u8> {
        let len = self.buf.len() as u32;
        self.buf[0..4].copy_from_slice(&len.to_le_bytes());
        self.buf
    }
}

fn io_err_to_errno(e: &io::Error) -> u32 {
    match e.kind() {
        ErrorKind::NotFound => ENOENT,
        ErrorKind::PermissionDenied => EACCES,
        ErrorKind::AlreadyExists => EEXIST,
        ErrorKind::InvalidInput => EINVAL,
        _ => {
            if let Some(code) = e.raw_os_error() {
                match code {
                    2 | 3 => ENOENT,
                    5 => EACCES,
                    80 | 183 => EEXIST,
                    145 => ENOTEMPTY,
                    267 => ENOTDIR,
                    _ => EIO,
                }
            } else {
                EIO
            }
        }
    }
}

fn path_to_ino(path: &Path) -> u64 {
    let mut h = DefaultHasher::new();
    path.to_string_lossy().to_lowercase().hash(&mut h);
    let v = h.finish();
    if v == 0 { 1 } else { v }
}

fn make_qid(path: &Path, meta: &fs::Metadata) -> [u8; 13] {
    let mut out = [0u8; 13];
    let ft = meta.file_type();
    out[0] = if ft.is_dir() {
        QTDIR
    } else if ft.is_symlink() {
        QTSYMLINK
    } else {
        QTFILE
    };
    let mtime_ver = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0);
    out[1..5].copy_from_slice(&mtime_ver.to_le_bytes());
    out[5..13].copy_from_slice(&path_to_ino(path).to_le_bytes());
    out
}

fn sys_time_to_unix(t: io::Result<SystemTime>) -> (u64, u64) {
    t.ok()
        .and_then(|st| st.duration_since(UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos() as u64))
        .unwrap_or((0, 0))
}

fn resolve_aname(aname: &str) -> PathBuf {
    let trimmed = aname.trim().trim_start_matches('/');
    if trimmed.is_empty() {
        return PathBuf::from(r"C:\");
    }
    if let [b] = trimmed.as_bytes()
        && b.is_ascii_alphabetic()
    {
        let ch = (*b as char).to_ascii_uppercase();
        return PathBuf::from(format!(r"{ch}:\"));
    }
    let p = PathBuf::from(trimmed);
    if p.exists() {
        p
    } else {
        PathBuf::from(r"C:\")
    }
}

fn drive_space_blocks(root: &Path) -> (u64, u64, u64) {
    let root_norm = root.to_string_lossy().to_ascii_uppercase();
    let disks = sysinfo::Disks::new_with_refreshed_list();
    for disk in &disks {
        let mp = disk.mount_point().to_string_lossy().to_ascii_uppercase();
        if root_norm.starts_with(&mp) || mp.starts_with(&root_norm) {
            let total = disk.total_space();
            let avail = disk.available_space();
            if total > 0 {
                return (total / 4096, avail / 4096, avail / 4096);
            }
        }
    }
    (25 * 1024 * 1024, 12 * 1024 * 1024, 12 * 1024 * 1024)
}

fn safe_join(root: &Path, base: &Path, name: &str) -> Result<PathBuf, u32> {
    if name == "." {
        return Ok(base.to_path_buf());
    }
    if name == ".." {
        if base == root {
            return Ok(root.to_path_buf());
        }
        return Ok(base.parent().unwrap_or(root).to_path_buf());
    }
    if name.contains('/') || name.contains('\\') || name.is_empty() {
        return Err(EINVAL);
    }
    let next = base.join(name);
    // Ensure we don't escape root via weird components
    for comp in next.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(EACCES);
        }
    }
    Ok(next)
}

fn handle_connection(mut stream: TcpStream) {
    let mut msize: u32 = DEFAULT_MSIZE;
    let mut fids: HashMap<u32, FidEntry> = HashMap::new();

    loop {
        let mut hdr = [0u8; 7];
        if stream.read_exact(&mut hdr).is_err() {
            break;
        }
        let total_size = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        let msg_type = hdr[4];
        let tag = u16::from_le_bytes([hdr[5], hdr[6]]);
        if !(7..=16 * 1024 * 1024).contains(&total_size) {
            break;
        }
        let mut body = vec![0u8; total_size - 7];
        if stream.read_exact(&mut body).is_err() {
            break;
        }

        let resp = match dispatch(msg_type, tag, &body, &mut msize, &mut fids) {
            Ok(bytes) => bytes,
            Err(errno) => {
                let mut w = WireWriter::new(RLERROR, tag);
                w.u32(errno);
                w.finish()
            }
        };

        if stream.write_all(&resp).is_err() {
            break;
        }
    }
}

fn dispatch(
    msg_type: u8,
    tag: u16,
    body: &[u8],
    msize: &mut u32,
    fids: &mut HashMap<u32, FidEntry>,
) -> Result<Vec<u8>, u32> {
    let mut r = WireReader::new(body);

    match msg_type {
        TVERSION => {
            let client_msize = r.u32()?;
            let _ver = r.string()?;
            *msize = client_msize.clamp(4096, 1024 * 1024);
            fids.clear();
            let mut w = WireWriter::new(RVERSION, tag);
            w.u32(*msize);
            w.string("9P2000.L");
            Ok(w.finish())
        }
        TATTACH => {
            let fid = r.u32()?;
            let _afid = r.u32()?;
            let _uname = r.string()?;
            let aname = r.string()?;
            let _n_uname = r.u32().unwrap_or(0);
            let root = resolve_aname(&aname);
            let meta = fs::metadata(&root).map_err(|e| io_err_to_errno(&e))?;
            let qid = make_qid(&root, &meta);
            fids.insert(
                fid,
                FidEntry {
                    root: root.clone(),
                    path: root,
                    file: None,
                },
            );
            let mut w = WireWriter::new(RATTACH, tag);
            w.qid(qid);
            Ok(w.finish())
        }
        TWALK => {
            let fid = r.u32()?;
            let newfid = r.u32()?;
            let nwname = r.u16()? as usize;
            let (root, mut cur) = {
                let entry = fids.get(&fid).ok_or(EBADF)?;
                (entry.root.clone(), entry.path.clone())
            };
            if nwname == 0 {
                fids.insert(
                    newfid,
                    FidEntry {
                        root,
                        path: cur,
                        file: None,
                    },
                );
                let mut w = WireWriter::new(RWALK, tag);
                w.u16(0);
                return Ok(w.finish());
            }
            let mut qids = Vec::with_capacity(nwname);
            for i in 0..nwname {
                let name = r.string()?;
                let next = safe_join(&root, &cur, &name)?;
                match fs::symlink_metadata(&next) {
                    Ok(meta) => {
                        qids.push(make_qid(&next, &meta));
                        cur = next;
                    }
                    Err(e) => {
                        if i == 0 {
                            return Err(io_err_to_errno(&e));
                        }
                        break;
                    }
                }
            }
            if qids.len() == nwname {
                fids.insert(
                    newfid,
                    FidEntry {
                        root,
                        path: cur,
                        file: None,
                    },
                );
            }
            let mut w = WireWriter::new(RWALK, tag);
            w.u16(qids.len() as u16);
            for q in qids {
                w.qid(q);
            }
            Ok(w.finish())
        }
        TLOPEN => {
            let fid = r.u32()?;
            let flags = r.u32()?;
            let entry = fids.get_mut(&fid).ok_or(EBADF)?;
            let meta = fs::metadata(&entry.path).map_err(|e| io_err_to_errno(&e))?;
            let qid = make_qid(&entry.path, &meta);
            if !meta.is_dir() {
                let acc = flags & O_ACCMODE;
                let mut opts = OpenOptions::new();
                match acc {
                    O_WRONLY => {
                        opts.write(true);
                    }
                    O_RDWR => {
                        opts.read(true).write(true);
                    }
                    _ => {
                        opts.read(true);
                    }
                }
                if (flags & O_TRUNC) != 0 {
                    opts.truncate(true);
                }
                if (flags & O_APPEND) != 0 {
                    opts.append(true);
                }
                if (flags & O_CREAT) != 0 {
                    opts.create(true);
                }
                let f = opts.open(&entry.path).map_err(|e| io_err_to_errno(&e))?;
                entry.file = Some(f);
            }
            let mut w = WireWriter::new(RLOPEN, tag);
            w.qid(qid);
            w.u32((*msize).saturating_sub(24));
            Ok(w.finish())
        }
        TLCREATE => {
            let fid = r.u32()?;
            let name = r.string()?;
            let flags = r.u32()?;
            let _mode = r.u32()?;
            let _gid = r.u32()?;
            let entry = fids.get_mut(&fid).ok_or(EBADF)?;
            let target = safe_join(&entry.root, &entry.path, &name)?;
            let mut opts = OpenOptions::new();
            opts.create(true).read(true).write(true);
            if (flags & O_TRUNC) != 0 {
                opts.truncate(true);
            }
            if (flags & O_APPEND) != 0 {
                opts.append(true);
            }
            let f = opts.open(&target).map_err(|e| io_err_to_errno(&e))?;
            let meta = f.metadata().map_err(|e| io_err_to_errno(&e))?;
            let qid = make_qid(&target, &meta);
            entry.path = target;
            entry.file = Some(f);
            let mut w = WireWriter::new(RLCREATE, tag);
            w.qid(qid);
            w.u32((*msize).saturating_sub(24));
            Ok(w.finish())
        }
        TREAD => {
            let fid = r.u32()?;
            let offset = r.u64()?;
            let count = r.u32()?.min((*msize).saturating_sub(24));
            let entry = fids.get_mut(&fid).ok_or(EBADF)?;
            if entry.file.is_none() {
                let f = File::open(&entry.path).map_err(|e| io_err_to_errno(&e))?;
                entry.file = Some(f);
            }
            let f = entry.file.as_mut().ok_or(EBADF)?;
            f.seek(SeekFrom::Start(offset))
                .map_err(|e| io_err_to_errno(&e))?;
            let mut data = vec![0u8; count as usize];
            let n = f.read(&mut data).map_err(|e| io_err_to_errno(&e))?;
            let mut w = WireWriter::new(RREAD, tag);
            w.u32(n as u32);
            w.buf.extend_from_slice(&data[..n]);
            Ok(w.finish())
        }
        TWRITE => {
            let fid = r.u32()?;
            let offset = r.u64()?;
            let count = r.u32()? as usize;
            let data = r.bytes(count)?;
            let entry = fids.get_mut(&fid).ok_or(EBADF)?;
            if entry.file.is_none() {
                let f = OpenOptions::new()
                    .write(true)
                    .open(&entry.path)
                    .map_err(|e| io_err_to_errno(&e))?;
                entry.file = Some(f);
            }
            let f = entry.file.as_mut().ok_or(EBADF)?;
            f.seek(SeekFrom::Start(offset))
                .map_err(|e| io_err_to_errno(&e))?;
            let n = f.write(data).map_err(|e| io_err_to_errno(&e))?;
            let mut w = WireWriter::new(RWRITE, tag);
            w.u32(n as u32);
            Ok(w.finish())
        }
        TREADDIR => {
            let fid = r.u32()?;
            let offset = r.u64()?;
            let max_count = r.u32()?.min((*msize).saturating_sub(24)) as usize;
            let entry = fids.get(&fid).ok_or(EBADF)?;
            let mut items: Vec<(String, [u8; 13], u8)> = Vec::new();
            if let Ok(meta) = fs::metadata(&entry.path) {
                items.push((".".to_string(), make_qid(&entry.path, &meta), DT_DIR));
                let parent = if entry.path == entry.root {
                    entry.root.clone()
                } else {
                    entry.path.parent().unwrap_or(&entry.root).to_path_buf()
                };
                let pmeta = fs::metadata(&parent).unwrap_or(meta);
                items.push(("..".to_string(), make_qid(&parent, &pmeta), DT_DIR));
            }
            let rd = fs::read_dir(&entry.path).map_err(|e| io_err_to_errno(&e))?;
            for dent in rd.flatten() {
                let name = dent.file_name().to_string_lossy().to_string();
                let path = dent.path();
                if let Ok(meta) = fs::symlink_metadata(&path) {
                    let ft = meta.file_type();
                    let dtype = if ft.is_dir() {
                        DT_DIR
                    } else if ft.is_symlink() {
                        DT_LNK
                    } else {
                        DT_REG
                    };
                    items.push((name, make_qid(&path, &meta), dtype));
                }
            }

            let mut out_data = Vec::new();
            for (idx, (name, qid, dtype)) in items.into_iter().enumerate() {
                let next_off = (idx as u64) + 1;
                if next_off <= offset {
                    continue;
                }
                let name_bytes = name.as_bytes();
                let rec_len = 13 + 8 + 1 + 2 + name_bytes.len();
                if out_data.len() + rec_len > max_count {
                    break;
                }
                out_data.extend_from_slice(&qid);
                out_data.extend_from_slice(&next_off.to_le_bytes());
                out_data.push(dtype);
                out_data.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
                out_data.extend_from_slice(name_bytes);
            }

            let mut w = WireWriter::new(RREADDIR, tag);
            w.u32(out_data.len() as u32);
            w.buf.extend_from_slice(&out_data);
            Ok(w.finish())
        }
        TGETATTR => {
            let fid = r.u32()?;
            let _req_mask = r.u64()?;
            let entry = fids.get(&fid).ok_or(EBADF)?;
            let meta = fs::symlink_metadata(&entry.path).map_err(|e| io_err_to_errno(&e))?;
            let qid = make_qid(&entry.path, &meta);
            let ft = meta.file_type();
            let (mode, nlink) = if ft.is_dir() {
                (S_IFDIR | 0o755, 2u64)
            } else if ft.is_symlink() {
                (S_IFLNK | 0o777, 1u64)
            } else {
                let ro = meta.permissions().readonly();
                (S_IFREG | if ro { 0o444 } else { 0o755 }, 1u64)
            };
            let size = if ft.is_dir() { 4096 } else { meta.len() };
            let blocks = size.div_ceil(512);
            let (atime_s, atime_ns) = sys_time_to_unix(meta.accessed());
            let (mtime_s, mtime_ns) = sys_time_to_unix(meta.modified());
            let (btime_s, btime_ns) = sys_time_to_unix(meta.created());

            let mut w = WireWriter::new(RGETATTR, tag);
            w.u64(0x0000_07ff); // P9_STATS_BASIC
            w.qid(qid);
            w.u32(mode);
            w.u32(0); // uid
            w.u32(0); // gid
            w.u64(nlink);
            w.u64(0); // rdev
            w.u64(size);
            w.u64(4096); // blksize
            w.u64(blocks);
            w.u64(atime_s);
            w.u64(atime_ns);
            w.u64(mtime_s);
            w.u64(mtime_ns);
            w.u64(mtime_s); // ctime_sec
            w.u64(mtime_ns); // ctime_nsec
            w.u64(btime_s);
            w.u64(btime_ns);
            w.u64(0); // gen
            w.u64(0); // data_version
            Ok(w.finish())
        }
        TSETATTR => {
            let fid = r.u32()?;
            let valid = r.u32()?;
            let _mode = r.u32()?;
            let _uid = r.u32()?;
            let _gid = r.u32()?;
            let size = r.u64()?;
            let _atime_s = r.u64()?;
            let _atime_ns = r.u64()?;
            let _mtime_s = r.u64()?;
            let _mtime_ns = r.u64()?;
            let entry = fids.get_mut(&fid).ok_or(EBADF)?;
            if (valid & P9_SETATTR_SIZE) != 0 {
                let f = OpenOptions::new()
                    .write(true)
                    .open(&entry.path)
                    .map_err(|e| io_err_to_errno(&e))?;
                f.set_len(size).map_err(|e| io_err_to_errno(&e))?;
            }
            Ok(WireWriter::new(RSETATTR, tag).finish())
        }
        TREADLINK => {
            let fid = r.u32()?;
            let entry = fids.get(&fid).ok_or(EBADF)?;
            let target = fs::read_link(&entry.path).map_err(|e| io_err_to_errno(&e))?;
            let target_str = target.to_string_lossy().replace('\\', "/");
            let mut w = WireWriter::new(RREADLINK, tag);
            w.string(&target_str);
            Ok(w.finish())
        }
        TSYMLINK => {
            let dfid = r.u32()?;
            let name = r.string()?;
            let symtgt = r.string()?;
            let _gid = r.u32()?;
            let entry = fids.get(&dfid).ok_or(EBADF)?;
            let link_path = safe_join(&entry.root, &entry.path, &name)?;
            let win_tgt = symtgt.replace('/', r"\");
            #[cfg(windows)]
            {
                let target_is_dir = entry.path.join(&win_tgt).is_dir();
                let res = if target_is_dir {
                    std::os::windows::fs::symlink_dir(&win_tgt, &link_path)
                } else {
                    std::os::windows::fs::symlink_file(&win_tgt, &link_path)
                };
                res.map_err(|e| io_err_to_errno(&e))?;
            }
            let meta = fs::symlink_metadata(&link_path).map_err(|e| io_err_to_errno(&e))?;
            let mut w = WireWriter::new(RSYMLINK, tag);
            w.qid(make_qid(&link_path, &meta));
            Ok(w.finish())
        }
        TMKDIR => {
            let dfid = r.u32()?;
            let name = r.string()?;
            let _mode = r.u32()?;
            let _gid = r.u32()?;
            let entry = fids.get(&dfid).ok_or(EBADF)?;
            let target = safe_join(&entry.root, &entry.path, &name)?;
            fs::create_dir(&target).map_err(|e| io_err_to_errno(&e))?;
            let meta = fs::metadata(&target).map_err(|e| io_err_to_errno(&e))?;
            let mut w = WireWriter::new(RMKDIR, tag);
            w.qid(make_qid(&target, &meta));
            Ok(w.finish())
        }
        TUNLINKAT => {
            let dfid = r.u32()?;
            let name = r.string()?;
            let flags = r.u32()?;
            let entry = fids.get(&dfid).ok_or(EBADF)?;
            let target = safe_join(&entry.root, &entry.path, &name)?;
            if (flags & AT_REMOVEDIR) != 0 {
                fs::remove_dir(&target).map_err(|e| io_err_to_errno(&e))?;
            } else if target.is_dir() {
                return Err(EISDIR);
            } else {
                fs::remove_file(&target).map_err(|e| io_err_to_errno(&e))?;
            }
            Ok(WireWriter::new(RUNLINKAT, tag).finish())
        }
        TREMOVE => {
            let fid = r.u32()?;
            let entry = fids.remove(&fid).ok_or(EBADF)?;
            drop(entry.file);
            if entry.path.is_dir() {
                fs::remove_dir(&entry.path).map_err(|e| io_err_to_errno(&e))?;
            } else {
                fs::remove_file(&entry.path).map_err(|e| io_err_to_errno(&e))?;
            }
            Ok(WireWriter::new(RREMOVE, tag).finish())
        }
        TRENAMEAT => {
            let olddfid = r.u32()?;
            let oldname = r.string()?;
            let newdfid = r.u32()?;
            let newname = r.string()?;
            let old_p = {
                let e = fids.get(&olddfid).ok_or(EBADF)?;
                safe_join(&e.root, &e.path, &oldname)?
            };
            let new_p = {
                let e = fids.get(&newdfid).ok_or(EBADF)?;
                safe_join(&e.root, &e.path, &newname)?
            };
            fs::rename(&old_p, &new_p).map_err(|e| io_err_to_errno(&e))?;
            Ok(WireWriter::new(RRENAMEAT, tag).finish())
        }
        TRENAME => {
            let fid = r.u32()?;
            let dfid = r.u32()?;
            let name = r.string()?;
            let new_p = {
                let d = fids.get(&dfid).ok_or(EBADF)?;
                safe_join(&d.root, &d.path, &name)?
            };
            let entry = fids.get_mut(&fid).ok_or(EBADF)?;
            entry.file = None;
            fs::rename(&entry.path, &new_p).map_err(|e| io_err_to_errno(&e))?;
            entry.path = new_p;
            Ok(WireWriter::new(RRENAME, tag).finish())
        }
        TSTATFS => {
            let fid = r.u32()?;
            let root = fids
                .get(&fid)
                .map(|e| e.root.as_path())
                .unwrap_or_else(|| Path::new(r"C:\"));
            let (blocks, bfree, bavail) = drive_space_blocks(root);
            let mut w = WireWriter::new(RSTATFS, tag);
            w.u32(0x0102_1997); // V9FS_MAGIC
            w.u32(4096); // bsize
            w.u64(blocks);
            w.u64(bfree);
            w.u64(bavail);
            w.u64(1_000_000); // files
            w.u64(900_000); // ffree
            w.u64(0x5754_4c39); // fsid
            w.u32(255); // namelen
            Ok(w.finish())
        }
        TFSYNC => {
            let fid = r.u32()?;
            if let Some(entry) = fids.get(&fid)
                && let Some(f) = &entry.file {
                    let _ = f.sync_all();
                }
            Ok(WireWriter::new(RFSYNC, tag).finish())
        }
        TLOCK => {
            let mut w = WireWriter::new(RLOCK, tag);
            w.u8(0); // P9_LOCK_SUCCESS
            Ok(w.finish())
        }
        TGETLOCK => {
            let _fid = r.u32()?;
            let _type = r.u8()?;
            let start = r.u64()?;
            let length = r.u64()?;
            let proc_id = r.u32()?;
            let client_id = r.string()?;
            let mut w = WireWriter::new(RGETLOCK, tag);
            w.u8(2); // F_UNLCK
            w.u64(start);
            w.u64(length);
            w.u32(proc_id);
            w.string(&client_id);
            Ok(w.finish())
        }
        TFLUSH => Ok(WireWriter::new(RFLUSH, tag).finish()),
        TCLUNK => {
            let fid = r.u32()?;
            fids.remove(&fid);
            Ok(WireWriter::new(RCLUNK, tag).finish())
        }
        _ => Err(EOPNOTSUPP),
    }
}
