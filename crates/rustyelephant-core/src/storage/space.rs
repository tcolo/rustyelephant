//! Tablespaces: which directory the file of a tree is in.
//!
//! `trees/<id>.data` is the file, or a symbolic link to
//! `pg_tblspc/<tablespace>/<DIRECTORY>/<id>.data`, and `pg_tblspc/<tablespace>`
//! is in turn a link to the tablespace's location, as in PostgreSQL. So
//! nothing else has to know about it: what opens a tree, a checkpoint and
//! recovery use the first name.
//!
//! The file moves after the commit of the command that asks for it. Only a
//! checkpoint writes to the files, so while one is kept from starting, a file
//! can be copied beside all others. Then a link to the copy replaces it, in
//! one step. If the server ends before that, Database::open() finds the
//! difference to the catalog and moves the file then.

use super::btree::{Btrees, TreeId};
use super::{Storage, Txn, io_err, toast};
use crate::error::{PgError, PgResult};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// TABLESPACE_VERSION_DIRECTORY
pub const DIRECTORY: &str = "PG_19_rustyelephant";

#[cfg(unix)]
fn link(target: &Path, at: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, at)
}

#[cfg(not(unix))]
fn link(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "no symbolic links"))
}

fn sync_dir(p: &Path) {
    if let Ok(d) = fs::File::open(p) {
        let _ = d.sync_all();
    }
}

/// Where the links in `trees` point to
fn target(space: u32, tree: TreeId) -> PathBuf {
    Path::new("../pg_tblspc").join(space.to_string()).join(DIRECTORY).join(format!("{tree}.data"))
}

/// The tablespace of the file with this name in `trees`; 0: it is there itself
fn space_of(path: &Path) -> u32 {
    let space = || fs::read_link(path).ok()?.components().nth(2)?.as_os_str().to_str()?.parse().ok();
    space().unwrap_or(0)
}

/// Remove the file of a tree, wherever it is
pub(super) fn remove(path: &Path) {
    if let (Ok(to), Some(dir)) = (fs::read_link(path), path.parent()) {
        let _ = fs::remove_file(dir.join(to));
    }
    let _ = fs::remove_file(path);
}

/// The TOAST tree of a table is made when it gets its first value, beside the
/// table's file
pub(super) fn beside(dir: &Path, tree: TreeId) {
    if tree & toast::TOAST == 0 {
        return;
    }
    let space = space_of(&Btrees::tree_path(dir, tree & !toast::TOAST));
    let path = Btrees::tree_path(dir, tree);
    if space != 0 && fs::symlink_metadata(&path).is_err() {
        let _ = link(&target(space, tree), &path);
    }
}

fn failed(what: &str, path: &Path, e: std::io::Error) -> PgError {
    let why = e.to_string();
    let why = why.split(" (os error").next().unwrap_or(&why);
    PgError::new("58030", format!("could not {what} \"{}\": {why}", path.display()))
}

/// A whole file, written to the disk
fn copy(from: &Path, to: &Path) -> PgResult<fs::File> {
    let mut out = fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(to).map_err(|e| failed("create file", to, e))?;
    let mut old = fs::File::open(from).map_err(|e| failed("open file", from, e))?;
    std::io::copy(&mut old, &mut out).map_err(|e| failed("write to file", to, e))?;
    out.sync_all().map_err(|e| failed("write to file", to, e))?;
    Ok(out)
}

impl Storage {
    /// After the commit, the tree's file goes to this tablespace (0: that of
    /// the database)
    pub fn place(&self, txn: &Txn, tree: TreeId, space: u32) {
        txn.done.borrow_mut().placed.push((tree, space));
    }

    /// The tablespace that the file of a tree is in now
    pub fn space_of(&self, tree: TreeId) -> u32 {
        self.directory().map_or(0, |d| space_of(&Btrees::tree_path(&d, tree)))
    }

    /// Move the files of trees to their tablespaces
    pub fn settle(&self, list: &[(TreeId, u32)]) {
        for (i, &(tree, space)) in list.iter().enumerate() {
            if list[i + 1..].iter().any(|l| l.0 == tree) {
                continue;
            }
            for t in [tree, tree | toast::TOAST] {
                if let Err(e) = self.move_file(t, space) {
                    eprintln!("LOG:  the file of relation {tree} stays where it is until the next start: {}", e.message);
                }
            }
        }
    }

    fn move_file(&self, tree: TreeId, space: u32) -> PgResult<()> {
        let Some(dir) = self.directory() else { return Ok(()) };
        let _one = self.checkpointing.lock().unwrap_or_else(|p| p.into_inner());
        if !self.share().bt.has_tree(tree) {
            return Ok(());
        }
        let path = Btrees::tree_path(&dir, tree);
        let now = space_of(&path);
        if now == space {
            return Ok(());
        }
        let trees = dir.join("trees");
        let new = trees.join(format!("{tree}.move"));
        let _ = fs::remove_file(&new);
        let old = fs::read_link(&path).ok().map(|p| trees.join(p));
        let file = if space == 0 {
            copy(&path, &new)?
        } else {
            let to = target(space, tree);
            let file = copy(&path, &trees.join(&to))?;
            if let Some(d) = trees.join(&to).parent() {
                sync_dir(d);
            }
            link(&to, &new).map_err(|e| failed("create symbolic link", &new, e))?;
            file
        };
        let mut g = self.lock();
        // (it may be gone meanwhile)
        let Some(t) = g.bt.trees.get_mut(&tree) else {
            drop(g);
            remove(&new);
            return Ok(());
        };
        fs::rename(&new, &path).map_err(io_err)?;
        t.file.file = Some(Arc::new(file));
        drop(g);
        sync_dir(&trees);
        if let Some(p) = old {
            let _ = fs::remove_file(p);
        }
        Ok(())
    }

    /// At the start: remove what a move that did not end has left in the
    /// tablespaces
    pub fn tidy_spaces(&self) {
        let Some(dir) = self.directory() else { return };
        let trees = dir.join("trees");
        for f in fs::read_dir(&trees).into_iter().flatten().flatten() {
            if f.file_name().to_str().is_some_and(|n| n.ends_with(".move")) {
                let _ = fs::remove_file(f.path());
            }
        }
        for s in fs::read_dir(dir.join("pg_tblspc")).into_iter().flatten().flatten() {
            let Some(space) = s.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
            for f in fs::read_dir(s.path().join(DIRECTORY)).into_iter().flatten().flatten() {
                let Some(tree) = f.file_name().to_str().and_then(|n| n.strip_suffix(".data")?.parse::<TreeId>().ok()) else { continue };
                if space_of(&Btrees::tree_path(&dir, tree)) != space {
                    let _ = fs::remove_file(f.path());
                }
            }
        }
    }

    /// create_tablespace_directories(): in PostgreSQL it is the same, but for
    /// a database that is only in memory the directory just has to be there
    pub fn create_space(&self, space: u32, location: &str) -> PgResult<()> {
        let wrong = |m: String| PgError::new("58P01", m);
        if !location.is_empty() {
            match fs::metadata(location) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(wrong(format!("directory \"{location}\" does not exist"))),
                Err(e) => return Err(failed("set permissions on directory", Path::new(location), e)),
            }
        }
        let Some(dir) = self.directory() else { return Ok(()) };
        let all = dir.join("pg_tblspc");
        let at = all.join(space.to_string());
        fs::create_dir_all(if location.is_empty() { &at } else { &all }).map_err(|e| failed("create directory", &at, e))?;
        let own = if location.is_empty() { at.join(DIRECTORY) } else { Path::new(location).join(DIRECTORY) };
        match fs::create_dir(&own) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err(PgError::new("55006", format!("directory \"{}\" already in use as a tablespace", own.display()))),
            Err(e) => return Err(failed("create directory", &own, e)),
        }
        if !location.is_empty()
            && let Err(e) = link(Path::new(location), &at)
        {
            let _ = fs::remove_dir(&own);
            return Err(failed("create symbolic link", &at, e));
        }
        sync_dir(&own);
        sync_dir(&all);
        sync_dir(&dir);
        Ok(())
    }

    /// destroy_tablespace_directories(): false if there are still files
    pub fn drop_space(&self, space: u32) -> PgResult<bool> {
        let Some(dir) = self.directory() else { return Ok(true) };
        let at = dir.join("pg_tblspc").join(space.to_string());
        let own = at.join(DIRECTORY);
        match fs::remove_dir(&own) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) if fs::read_dir(&own).is_ok_and(|mut d| d.next().is_some()) => return Ok(false),
            Err(e) => return Err(failed("remove directory", &own, e)),
        }
        if fs::remove_file(&at).is_err() {
            let _ = fs::remove_dir(&at);
        }
        Ok(true)
    }

    /// calculate_tablespace_size(), for the files of these trees or, for the
    /// tablespace 0, of all that are in no other one
    pub fn space_size(&self, space: u32) -> i64 {
        let Some(dir) = self.directory() else { return 0 };
        let of = |p: PathBuf| fs::read_dir(p).into_iter().flatten().flatten().filter_map(|f| f.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len() as i64).sum::<i64>();
        // (the metadata of a link is its own)
        of(if space == 0 { dir.join("trees") } else { dir.join("pg_tblspc").join(space.to_string()).join(DIRECTORY) })
    }

    /// The directories there are, for those that no tablespace has any more
    pub fn spaces(&self) -> BTreeSet<u32> {
        let Some(dir) = self.directory() else { return BTreeSet::new() };
        fs::read_dir(dir.join("pg_tblspc")).into_iter().flatten().flatten().filter_map(|s| s.file_name().to_str()?.parse().ok()).collect()
    }
}
