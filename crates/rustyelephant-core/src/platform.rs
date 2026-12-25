//! What the operating system does for the engine, and what takes its place
//! in WebAssembly (wasm32-wasip1). There are no threads, processes or
//! /dev/urandom there, a file has no pread(), and the files of the tz
//! database come with the module (tools/gen_tzdata.py).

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
#[cfg(not(target_os = "wasi"))]
pub fn random_bytes(b: &mut [u8]) -> std::io::Result<()> {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")?.read_exact(b)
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

/// pread() and pwrite()
#[cfg(unix)]
pub use std::os::unix::fs::FileExt;

#[cfg(target_family = "wasm")]
pub trait FileExt {
    fn read_exact_at(&self, buf: &mut [u8], at: u64) -> std::io::Result<()>;
    fn write_all_at(&self, buf: &[u8], at: u64) -> std::io::Result<()>;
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
#[cfg(any(target_family = "wasm", test))]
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
