//! Laufwerke finden und MXF-Ordner mit Prüfsummen erfassen.
use crate::exchange::*;
use std::collections::HashMap;

#[derive(Serialize, Deserialize)]
struct Cached {
    size: u64,
    mtime: u128,
    hash: String,
    /// header kind; missing in caches from before 2026-11-26 – then the header is read once
    #[serde(default)]
    kind: Option<FileKind>,
}

/// "Ordner/Datei" -> zuletzt berechneter Hash
type Cache = HashMap<String, Cached>;

pub struct ScanResult {
    pub manifest: Manifest,
    pub warnings: Vec<String>,
}

/// Alle eingehängten Laufwerke (auch Netzlaufwerke) mit "Avid MediaFiles/MXF".
pub fn find_volumes() -> Vec<PathBuf> {
    crate::find_volumes()
}

/// Ablage für Prüfsummen-Cache, Laufwerks-Zuordnungen und letztes Manifest (Unterordner "Exchange" der App-Daten).
pub fn app_dir() -> Option<PathBuf> {
    let (var, sub) = if cfg!(windows) {
        ("APPDATA", "MediaFiles Check")
    } else {
        ("HOME", "Library/Application Support/MediaFiles Check")
    };
    std::env::var_os(var).map(|base| PathBuf::from(base).join(sub).join("Exchange"))
}

/// Der Name, den auch Avid für Ordner wie "Mac Studio von Alex.1" nimmt; der Hostname enthält oft das Netzwerk (".fritz.box").
pub fn computer_name() -> String {
    if let Some(n) = crate::lab_computer() {
        return n;
    }
    let mac = std::process::Command::new("scutil").args(["--get", "ComputerName"]).output().ok();
    match mac.filter(|o| o.status.success()) {
        Some(o) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        None => gethostname::gethostname().to_string_lossy().split('.').next().unwrap_or_default().to_string(),
    }
}

/// shortcut: unter Windows ist das der Laufwerksbuchstabe; Volume-Label per GetVolumeInformation in Phase 4.
pub fn volume_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

fn save_cache(path: &Path, cache: &Cache) -> io::Result<()> {
    fs::create_dir_all(path.parent().unwrap())?;
    write_atomic(path, &serde_json::to_vec(cache)?)
}

fn entries(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let with_path = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", dir.display()));
    let mut v = fs::read_dir(dir).map_err(with_path)?.map(|e| e.map(|e| e.path())).collect::<io::Result<Vec<_>>>().map_err(with_path)?;
    v.sort();
    Ok(v)
}

fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "cancelled")
}

/// Like `hash_file`, but a big file on a slow drive does not hold up Pause and Cancel; `read` gets the bytes of
/// every chunk (progress inside a big file – per file the time left jumped, user 2026-11-28).
fn hash_gated(path: &Path, gate: &crate::Gate, read: &mut dyn FnMut(u64)) -> io::Result<String> {
    use std::io::Read;
    let (mut f, mut h, mut buf) = (File::open(path)?, blake3::Hasher::new(), vec![0u8; 1 << 20]);
    loop {
        if gate.cancelled() {
            return Err(cancelled());
        }
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                h.update(&buf[..n]);
                read(n as u64);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
    }
    Ok(h.finalize().to_hex().to_string())
}

fn file_name(p: &Path) -> String {
    p.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// A drive as the central scan listed it: its MXF folders with their files (name, size, modification date in ns).
pub struct ListedVolume {
    pub path: PathBuf,
    pub folders: Vec<ListedFolder>,
}

pub struct ListedFolder {
    pub name: String,
    /// both database files present
    pub has_db: bool,
    pub files: Vec<(String, u64, u128)>,
}

/// Builds the `ListedVolume`s from the central scan's listing (drive, then its files, then their folder).
#[derive(Default)]
pub struct Lister {
    pub volumes: Vec<ListedVolume>,
    files: Vec<(String, u64, u128)>,
}

impl Lister {
    pub fn drive(&mut self, path: &Path) {
        self.volumes.push(ListedVolume { path: path.to_path_buf(), folders: vec![] });
    }

    pub fn file(&mut self, name: String, size: u64, mtime: u128) {
        self.files.push((name, size, mtime));
    }

    /// The files given since the last folder belong to this one.
    pub fn folder(&mut self, name: &str, has_db: bool) {
        let mut files = std::mem::take(&mut self.files);
        // in name order like a listing of our own
        files.sort();
        if let Some(v) = self.volumes.last_mut() {
            v.folders.push(ListedFolder { name: name.to_string(), has_db, files });
        }
    }
}

/// Size and date of every file whose checksum is cached for `volume` ("folder/file"): the listing tells from them
/// which files will be hashed (time left of the whole scan).
pub fn known_hashes(cache_dir: Option<&Path>, volume: &str) -> HashMap<String, (u64, u128)> {
    cache_dir
        .map(|d| d.join(format!("{volume}.json")))
        .and_then(|p| fs::read(p).ok())
        .and_then(|b| serde_json::from_slice::<Cache>(&b).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|(k, c)| (k, (c.size, c.mtime)))
        .collect()
}

/// Erfasst alle MXF-Dateien. Ohne `full` wird nur neu gehasht, was sich laut Größe/Änderungsdatum verändert hat;
/// mit `full` wird alles gehasht und stille Veränderungen (Beschädigung) werden gemeldet.
/// progress gets (bytes hashed, bytes to hash, "Volume/Ordner") – hashing is what takes the time.
/// Cancelled through `gate`: error of kind Interrupted, no manifest (the checksums so far stay in the cache).
/// Lists the drives itself (tests, CLI); the central scan hands over its own listing to `scan_listed`.
pub fn scan(volumes: &[PathBuf], full: bool, cache_dir: Option<&Path>, progress: &mut dyn FnMut(u64, u64, &str), gate: &crate::Gate) -> io::Result<ScanResult> {
    let mut warnings = vec![];
    let mut listed = vec![];
    for vol in volumes {
        let mut folders = vec![];
        for dir in entries(&mxf_dir(vol))? {
            let folder_name = file_name(&dir);
            if !dir.is_dir() || folder_name.starts_with('.') {
                continue;
            }
            let mut folder = ListedFolder { name: folder_name.clone(), has_db: false, files: vec![] };
            let mut db = [false; 2];
            for path in entries(&dir)? {
                let n = file_name(&path);
                if n.starts_with('.') {
                    continue;
                }
                if path.is_dir() {
                    if !n.eq_ignore_ascii_case("Creating") {
                        warnings.push(format!("{}/{folder_name}/{n}: unexpected subfolder, ignored", volume_name(vol)));
                    }
                    continue;
                }
                if let Some(i) = DB_FILES.iter().position(|d| d.eq_ignore_ascii_case(&n)) {
                    db[i] = true;
                    continue;
                }
                if !n.to_lowercase().ends_with(".mxf") {
                    continue;
                }
                match fs::metadata(&path) {
                    Ok(meta) => {
                        let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
                        folder.files.push((n, meta.len(), mtime));
                    }
                    Err(e) => warnings.push(format!("{}/{folder_name}/{n}: unreadable ({e})", volume_name(vol))),
                }
            }
            folder.has_db = db[0] && db[1];
            folders.push(folder);
        }
        listed.push(ListedVolume { path: vol.clone(), folders });
    }
    let mut r = scan_listed(&listed, full, cache_dir, progress, gate)?;
    warnings.append(&mut r.warnings);
    r.warnings = warnings;
    Ok(r)
}

/// Checksums for drives already listed (no drive is listed again – over network and Mountpoint drives every listing
/// took hours, user 2026-11-28). Only files not in the cache (size + date) are read.
pub fn scan_listed(volumes: &[ListedVolume], full: bool, cache_dir: Option<&Path>, progress: &mut dyn FnMut(u64, u64, &str), gate: &crate::Gate) -> io::Result<ScanResult> {
    let mut manifest = Manifest {
        format: FORMAT.into(),
        version: 1,
        system: computer_name(),
        created: now_secs(),
        volumes: vec![],
    };
    let mut warnings = vec![];
    let cache_of = |name: &str| -> Cache {
        cache_dir.map(|d| d.join(format!("{name}.json"))).and_then(|p| fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    };
    // how many bytes need hashing, for the progress and the time left
    let mut to_hash = 0u64;
    for vol in volumes {
        let cache = cache_of(&volume_name(&vol.path));
        for f in &vol.folders {
            for (n, size, mtime) in &f.files {
                let known = cache.get(&format!("{}/{n}", f.name)).is_some_and(|c| c.size == *size && c.mtime == *mtime);
                if full || !known {
                    to_hash += size;
                }
            }
        }
    }
    let mut hashed = 0u64;

    for vol in volumes {
        let name = volume_name(&vol.path);
        let cache_path = cache_dir.map(|d| d.join(format!("{name}.json")));
        let mut cache: Cache = cache_of(&name);
        let mut seen = std::collections::HashSet::new();
        let mut last_save = std::time::Instant::now();
        let mut folders = vec![];

        for f in &vol.folders {
            let folder_name = f.name.clone();
            let dir = mxf_dir(&vol.path).join(&folder_name);
            let place = format!("{name}/{folder_name}");
            progress(hashed, to_hash, &place);
            let mut folder = Folder { name: folder_name.clone(), has_db: f.has_db, files: vec![] };

            for (n, size, mtime) in &f.files {
                let (n, size, mtime) = (n.clone(), *size, *mtime);
                let path = dir.join(&n);
                let rel = format!("{folder_name}/{n}");
                if gate.cancelled() {
                    if let Some(p) = &cache_path {
                        save_cache(p, &cache)?;
                    }
                    return Err(cancelled());
                }
                let cached = cache.get(&rel).filter(|c| c.size == size && c.mtime == mtime);
                let hash = match cached {
                    Some(c) if !full => c.hash.clone(),
                    _ => match {
                        let before = hashed;
                        let h = hash_gated(&path, gate, &mut |n| {
                            hashed = (hashed + n).min(to_hash);
                            progress(hashed, to_hash, &place);
                        });
                        // the file's size as listed, even if it changed while being read
                        hashed = (before + size).min(to_hash);
                        progress(hashed, to_hash, &place);
                        h
                    } {
                        Ok(h) => {
                            if cached.is_some_and(|c| c.hash != h) {
                                warnings.push(format!("{name}/{rel}: content changed without a new modification date – file is probably damaged"));
                            }
                            h
                        }
                        // cancelled in the middle of a file: the next round of the loop stops
                        Err(_) if gate.is_cancelled() => continue,
                        Err(e) => {
                            warnings.push(format!("{name}/{rel}: unreadable ({e})"));
                            continue;
                        }
                    },
                };
                // only the header (a few kB): known from the cache unless the file changed
                let kind = cached.and_then(|c| c.kind).filter(|_| !full).unwrap_or_else(|| FileKind::of(&path));
                cache.insert(rel.clone(), Cached { size, mtime, hash: hash.clone(), kind: Some(kind) });
                seen.insert(rel);
                folder.files.push(FileEntry { name: n, size, hash, kind: Some(kind) });
            }
            folders.push(folder);
            // Zwischenstand sichern: nach einem Absturz muss nur der Rest neu gehasht werden.
            if let Some(p) = &cache_path
                && last_save.elapsed().as_secs() >= 30
            {
                save_cache(p, &cache)?;
                last_save = std::time::Instant::now();
            }
        }

        if let Some(p) = &cache_path {
            cache.retain(|k, _| seen.contains(k));
            save_cache(p, &cache)?;
        }
        manifest.volumes.push(Volume { name, path: vol.path.display().to_string(), folders });
    }
    Ok(ScanResult { manifest, warnings })
}
