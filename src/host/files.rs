//! `files` bindings: a key/value view of one directory per binding.
//!
//! Every path goes through a `cap_std::fs::Dir`, which refuses anything that
//! resolves outside the directory (`..`, absolute paths, symlinks).

use crate::{
    config::{Binding, Config},
    host::net::{self, BoxBody, BoxError},
};
use anyhow::{bail, Context as _, Result};
use cap_std::{ambient_authority, fs::Dir};
use futures_util::StreamExt;
use http_body_util::StreamBody;
use hyper::body::Frame;
use std::{
    collections::HashMap,
    ffi::OsString,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc,
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::Semaphore;
use tokio_util::io::ReaderStream;

/// Marks uploads in progress; such names are not keys.
const TEMP_PREFIX: &str = ".upload-";
/// Files a service may have open for reading at once. Descriptors are shared
/// by the whole process.
const MAX_OPEN: usize = 64;
/// Directories are created and walked level by level, each costing stack and
/// descriptors: a client-sized key must not be unbounded.
const MAX_KEY_BYTES: usize = 1024;
const MAX_KEY_DEPTH: usize = 32;
const MAX_LISTED: usize = 1000;
const MAX_VISITED: usize = 20_000;

#[derive(Clone)]
pub struct Store {
    dir: Arc<Dir>,
    open: Arc<Semaphore>,
}

pub struct Info {
    pub size: u64,
    /// Milliseconds since the epoch.
    pub modified: u64,
}

pub struct Listing {
    pub objects: Vec<(String, Info)>,
    pub truncated: bool,
}

fn info(metadata: &cap_std::fs::Metadata) -> Info {
    let modified = metadata
        .modified()
        .ok()
        .and_then(|t| t.into_std().duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64);
    Info {
        size: metadata.len(),
        modified,
    }
}

fn check(key: &str) -> Result<()> {
    if key.is_empty() || key.ends_with('/') || key.contains('\0') {
        bail!("invalid file key: {key:?}");
    }
    if key.len() > MAX_KEY_BYTES || key.split('/').count() > MAX_KEY_DEPTH {
        bail!("file key too long: at most {MAX_KEY_BYTES} bytes and {MAX_KEY_DEPTH} levels");
    }
    if key.split('/').any(is_temporary) {
        bail!("file keys cannot use the reserved prefix `{TEMP_PREFIX}`");
    }
    Ok(())
}

/// Ignoring case, as the filesystem may.
fn is_temporary(name: &str) -> bool {
    name.get(..TEMP_PREFIX.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(TEMP_PREFIX))
}

fn missing(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        std::fs::create_dir_all(path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        let dir = Dir::open_ambient_dir(path, ambient_authority())
            .with_context(|| format!("cannot open {}", path.display()))?;
        Ok(Self {
            dir: Arc::new(dir),
            open: Arc::new(Semaphore::new(MAX_OPEN)),
        })
    }

    /// The content of `key` as a stream, `None` if there is no such file. The
    /// file is held open, so replacing it does not affect this reader.
    pub fn get(&self, key: &str) -> Result<Option<(Info, BoxBody)>> {
        check(key)?;
        // Checked before opening: opening a FIFO would block.
        match self.dir.metadata(key) {
            Ok(m) if m.is_file() => {}
            Ok(_) => return Ok(None),
            Err(e) if missing(&e) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let Ok(permit) = self.open.clone().try_acquire_owned() else {
            bail!("too many files open for reading");
        };
        let file = self.dir.open(key)?;
        let info = info(&file.metadata()?);
        let file = tokio::fs::File::from_std(file.into_std());
        let reader = ReaderStream::with_capacity(file, 64 * 1024);
        // The descriptor and the permit are dropped at the end of the file.
        let frames = futures_util::stream::unfold(Some((reader, permit)), |state| async move {
            let (mut reader, permit) = state?;
            let chunk = reader.next().await?;
            let frame = chunk.map(Frame::data).map_err(BoxError::from);
            Some((frame, Some((reader, permit))))
        });
        let body = net::boxed(StreamBody::new(Box::pin(frames.fuse())));
        Ok(Some((info, body)))
    }

    /// Starts writing `key`. Nothing is visible until [`Writer::commit`].
    pub fn create(&self, key: &str) -> Result<Writer> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        check(key)?;
        let path = Path::new(key);
        let name = path.file_name().context("invalid file key")?.to_owned();
        let dir = match path.parent().filter(|p| !p.as_os_str().is_empty()) {
            Some(parent) => {
                self.dir.create_dir_all(parent)?;
                self.dir.open_dir(parent)?
            }
            None => self.dir.try_clone()?,
        };
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.subsec_nanos();
        let temp = format!("{TEMP_PREFIX}{nanos}-{}", COUNTER.fetch_add(1, Relaxed));
        let mut options = cap_std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        let file = dir.open_with(&temp, &options)?;
        Ok(Writer {
            dir,
            temp,
            name,
            file,
            size: 0,
            committed: false,
        })
    }

    pub fn delete(&self, key: &str) -> Result<bool> {
        check(key)?;
        match self.dir.remove_file(key) {
            Ok(()) => Ok(true),
            Err(e) if missing(&e) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Files whose key starts with `prefix`, in key order. Symbolic links are
    /// not listed.
    pub fn list(&self, prefix: &str) -> Result<Listing> {
        let mut found = Vec::new();
        let mut truncated = false;
        let mut visited = 0;
        // Paths, not open directories: those would all hold a descriptor.
        let mut pending = vec![String::new()];
        'walk: while let Some(base) = pending.pop() {
            let entries = if base.is_empty() {
                self.dir.entries()
            } else {
                self.dir.read_dir(&base)
            };
            let entries = match entries {
                Ok(entries) => entries,
                // Removed since it was found.
                Err(e) if missing(&e) => continue,
                Err(e) => return Err(e.into()),
            };
            for entry in entries {
                visited += 1;
                if visited > MAX_VISITED {
                    truncated = true;
                    break 'walk;
                }
                let entry = entry?;
                // Names that are not UTF-8 cannot be keys.
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if is_temporary(&name) {
                    continue;
                }
                let key = format!("{base}{name}");
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    let below = format!("{key}/");
                    if below.starts_with(prefix) || prefix.starts_with(&below) {
                        pending.push(below);
                    }
                } else if kind.is_file() && key.starts_with(prefix) {
                    found.push((key, info(&entry.metadata()?)));
                }
            }
        }
        found.sort_by(|a, b| a.0.cmp(&b.0));
        truncated |= found.len() > MAX_LISTED;
        found.truncate(MAX_LISTED);
        Ok(Listing {
            objects: found,
            truncated,
        })
    }
}

/// A file being written next to its destination; removed unless committed.
pub struct Writer {
    dir: Dir,
    temp: String,
    name: OsString,
    file: cap_std::fs::File,
    size: u64,
    committed: bool,
}

impl Writer {
    pub fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.file.write_all(bytes)?;
        self.size += bytes.len() as u64;
        Ok(())
    }

    /// Atomically replaces the destination and returns the size written.
    pub fn commit(mut self) -> Result<u64> {
        self.file.sync_all()?;
        self.dir.rename(&self.temp, &self.dir, &self.name)?;
        self.committed = true;
        Ok(self.size)
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.dir.remove_file(&self.temp);
        }
    }
}

/// Refuses a database bound twice, and a files directory through which a
/// service could reach something else: another binding's files, a database, a
/// bundle, or the directory of the configuration (or of the compiled
/// executable). Databases and directories must exist already.
pub fn check_isolation(config: &Config, base: &Path) -> Result<()> {
    let resolve = |path: &Path| {
        let path = base.join(path);
        path.canonicalize()
            .with_context(|| format!("cannot resolve {}", path.display()))
    };
    let mut stores: Vec<(String, PathBuf)> = Vec::new();
    let mut databases: HashMap<PathBuf, &str> = HashMap::new();
    let mut protected = vec![(
        "the configuration directory".to_owned(),
        resolve(Path::new(""))?,
    )];
    for service in &config.services {
        // Bundles are not on disk in a compiled executable.
        if let Ok(entry) = base.join(&service.entry).canonicalize() {
            protected.push((format!("the bundle of `{}`", service.name), entry));
        }
        for (name, binding) in &service.bindings {
            let owner = format!("binding `{name}` of `{}`", service.name);
            match binding {
                Binding::Files(path) => stores.push((owner, resolve(path)?)),
                Binding::Sqlite(path) => {
                    let path = resolve(path)?;
                    match databases.insert(path.clone(), &service.name) {
                        Some(other) if other != service.name => bail!(
                            "services `{other}` and `{}` cannot share a database file",
                            service.name
                        ),
                        Some(_) => {
                            bail!("service `{}` binds the same database twice", service.name)
                        }
                        None => protected.push((owner, path)),
                    }
                }
                _ => {}
            }
        }
    }
    for (i, (owner, dir)) in stores.iter().enumerate() {
        if let Some((what, _)) = protected.iter().find(|(_, p)| p.starts_with(dir)) {
            bail!("files {owner} would expose {what}; give it a directory of its own");
        }
        if let Some((other, _)) = stores[..i]
            .iter()
            .find(|(_, d)| d.starts_with(dir) || dir.starts_with(d))
        {
            bail!("files {owner} overlaps {other}");
        }
    }
    Ok(())
}
