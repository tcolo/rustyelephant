//! What the operating system does for the engine, where Linux, macOS and
//! Windows do it in their own ways, and what takes its place in WebAssembly
//! (wasm32-wasip1). There are no threads, processes or
//! /dev/urandom there, a file has no pread(), and the files of the tz
//! database come with the module (tools/gen_tzdata.py), as they do on Windows,
//! which has none.

/// The process's number
pub fn pid() -> u32 {
    #[cfg(target_family = "wasm")]
    return 1;
    #[cfg(not(target_family = "wasm"))]
    std::process::id()
}

/// Where temporary files go when there is no data directory
pub fn temp_dir() -> std::path::PathBuf {
    #[cfg(target_family = "wasm")]
    return "/tmp".into();
    #[cfg(not(target_family = "wasm"))]
    std::env::temp_dir()
}

/// Random bytes for secrets
#[cfg(unix)]
pub fn random_bytes(b: &mut [u8]) -> std::io::Result<()> {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")?.read_exact(b)
}

#[cfg(windows)]
pub fn random_bytes(b: &mut [u8]) -> std::io::Result<()> {
    #[link(name = "bcryptprimitives", kind = "raw-dylib")]
    unsafe extern "system" {
        fn ProcessPrng(buf: *mut u8, len: usize) -> i32;
    }
    // SAFETY: it writes b.len() bytes
    match unsafe { ProcessPrng(b.as_mut_ptr(), b.len()) } {
        0 => Err(std::io::Error::last_os_error()),
        _ => Ok(()),
    }
}

#[cfg(target_os = "wasi")]
pub fn random_bytes(b: &mut [u8]) -> std::io::Result<()> {
    #[link(wasm_import_module = "wasi_snapshot_preview1")]
    unsafe extern "C" {
        fn random_get(buf: *mut u8, len: usize) -> u16;
    }
    // SAFETY: the host writes b.len() bytes
    match unsafe { random_get(b.as_mut_ptr(), b.len()) } {
        0 => Ok(()),
        e => Err(std::io::Error::from_raw_os_error(e.into())),
    }
}

/// The memory of the machine in bytes, if it can be told
pub fn machine_memory() -> Option<usize> {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn sysctlbyname(name: *const std::ffi::c_char, old: *mut std::ffi::c_void, old_len: *mut usize, new: *mut std::ffi::c_void, new_len: usize) -> i32;
        }
        let (mut n, mut len) = (0u64, size_of::<u64>());
        // SAFETY: hw.memsize is 64 bits, and there is room for them
        let r = unsafe { sysctlbyname(c"hw.memsize".as_ptr(), (&raw mut n).cast(), &mut len, std::ptr::null_mut(), 0) };
        (r == 0).then_some(n as usize)
    }
    #[cfg(windows)]
    {
        /// MEMORYSTATUSEX
        #[repr(C)]
        #[derive(Default)]
        struct Status {
            length: u32,
            load: u32,
            total: u64,
            rest: [u64; 6],
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GlobalMemoryStatusEx(status: *mut Status) -> i32;
        }
        let mut s = Status { length: size_of::<Status>() as u32, ..Default::default() };
        // SAFETY: the length says how much it may write
        (unsafe { GlobalMemoryStatusEx(&mut s) } != 0).then_some(s.total as usize)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let info = std::fs::read_to_string("/proc/meminfo").ok()?;
        let kb = info.lines().find_map(|l| l.strip_prefix("MemTotal:")?.trim().strip_suffix(" kB")?.trim().parse::<usize>().ok())?;
        Some(kb << 10)
    }
}

/// What popen() runs a command with
pub fn shell(command: &str) -> std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut c = std::process::Command::new("cmd.exe");
        // (cmd has its own rules for quotes: as system() does it)
        c.raw_arg("/s /c \"").raw_arg(command).raw_arg("\"");
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = std::process::Command::new("/bin/sh");
        c.arg("-c").arg(command);
        c
    }
}

/// pread() and pwrite()
#[cfg(unix)]
pub use std::os::unix::fs::FileExt;

#[cfg(not(unix))]
pub trait FileExt {
    fn read_exact_at(&self, buf: &mut [u8], at: u64) -> std::io::Result<()>;
    fn write_all_at(&self, buf: &[u8], at: u64) -> std::io::Result<()>;
}

/// These move the file's position, too: who uses them writes with them only
#[cfg(windows)]
impl FileExt for std::fs::File {
    fn read_exact_at(&self, mut buf: &mut [u8], mut at: u64) -> std::io::Result<()> {
        while !buf.is_empty() {
            match std::os::windows::fs::FileExt::seek_read(self, buf, at) {
                Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => (buf, at) = (&mut buf[n..], at + n as u64),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn write_all_at(&self, mut buf: &[u8], mut at: u64) -> std::io::Result<()> {
        while !buf.is_empty() {
            match std::os::windows::fs::FileExt::seek_write(self, buf, at) {
                Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
                Ok(n) => (buf, at) = (&buf[n..], at + n as u64),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// With seek(): no other thread can come between. The position is put back,
/// since temporary files are written on where they end.
#[cfg(target_family = "wasm")]
impl FileExt for std::fs::File {
    fn read_exact_at(&self, buf: &mut [u8], at: u64) -> std::io::Result<()> {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = self;
        let was = f.stream_position()?;
        f.seek(SeekFrom::Start(at))?;
        let r = f.read_exact(buf);
        f.seek(SeekFrom::Start(was))?;
        r
    }

    fn write_all_at(&self, buf: &[u8], at: u64) -> std::io::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = self;
        let was = f.stream_position()?;
        f.seek(SeekFrom::Start(at))?;
        let r = f.write_all(buf);
        f.seek(SeekFrom::Start(was))?;
        r
    }
}

/// The tz database, by the names of its files
#[cfg(any(target_family = "wasm", windows))]
pub mod tz {
    /// number of zones u32; for each, sorted by name: length of the name u8,
    /// name, offset u32 and length u32 of its TZif file in the rest
    static DATA: &[u8] = include_bytes!("tzdata.bin");

    fn number(at: usize) -> usize {
        u32::from_le_bytes(DATA[at..at + 4].try_into().expect("4 bytes")) as usize
    }

    fn entries() -> impl Iterator<Item = (&'static str, usize, usize)> {
        let mut at = 4;
        (0..number(0)).map(move |_| {
            let end = at + 1 + DATA[at] as usize;
            let name = std::str::from_utf8(&DATA[at + 1..end]).expect("a zone's name");
            at = end + 8;
            (name, number(end), number(end + 4))
        })
    }

    pub fn names() -> impl Iterator<Item = &'static str> {
        entries().map(|e| e.0)
    }

    pub fn file(name: &str) -> Option<&'static [u8]> {
        entries().find(|e| e.0 == name).map(|(_, at, len)| &DATA[at..at + len])
    }
}
