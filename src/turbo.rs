use super::*;
use futures_util::future::join_all;
use idevice::afc::{errors::AfcError, opcode::LinkType};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
    time::{Duration, Instant},
};
use tokio::io::AsyncSeekExt;

type Result<T> = std::result::Result<T, TransferError>;
const SEGMENT: usize = 16 << 20;

// idevice 0.1.68 uses at most 1 MiB per AFC file operation. Stream a
// larger application block instead of building a second, aggregated Vec.
const AFC_IO_LIMIT: usize = 1 << 20;

async fn read_blocks(
    fd: &mut idevice::afc::file::FileDescriptor<'_>,
    length: usize,
    block: usize,
    mut consume: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let mut remaining = length;
    while remaining > 0 {
        let batch = remaining.min(block);
        let mut pending = batch;
        while pending > 0 {
            let want = pending.min(AFC_IO_LIMIT);
            let bytes = fd.read_n(want).await?;
            if bytes.is_empty() || bytes.len() > want {
                return Err("Invalid AFC read length".into());
            }
            consume(&bytes)?;
            pending -= bytes.len();
        }
        remaining -= batch;
        tokio::task::yield_now().await;
    }
    Ok(())
}

async fn write_blocks(
    fd: &mut idevice::afc::file::FileDescriptor<'_>,
    input: &mut File,
    length: usize,
    block: usize,
    buf: &mut [u8],
    meter: &Meter,
) -> Result<()> {
    let mut remaining = length;
    while remaining > 0 {
        let batch = remaining.min(block);
        let mut pending = batch;
        while pending > 0 {
            let n = pending.min(buf.len());
            input.read_exact(&mut buf[..n])?;
            meter.write(fd, &buf[..n]).await?;
            pending -= n;
        }
        remaining -= batch;
        tokio::task::yield_now().await;
    }
    Ok(())
}
fn write_buffer(block: usize) -> Result<Vec<u8>> {
    let size = block.min(AFC_IO_LIMIT);
    let mut data = Vec::new();
    data.try_reserve_exact(size)?;
    data.resize(size, 0);
    Ok(data)
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Options {
    pub lanes: usize,
    pub block: usize,
    pub private_upload: bool,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            lanes: 4,
            block: 1 << 20,
            private_upload: true,
        }
    }
}

pub(super) enum Job {
    Download(String, PathBuf),
    Upload(PathBuf, String),
}
#[derive(Clone)]
struct Entry {
    local: PathBuf,
    remote: String,
    size: usize,
    stamp: String,
    upload: bool,
}

pub(super) fn safe_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name
            .chars()
            .any(|c| c.is_control() || r#"\/:*?"<>|"#.contains(c))
        && !matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
        && !["LPT", "COM"].iter().any(|p| {
            stem.strip_prefix(p).is_some_and(|s| {
                matches!(
                    s,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        })
}
fn plain(path: &Path) -> Result<fs::Metadata> {
    let m = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if m.file_attributes() & 0x400 != 0 {
            return Err(format!("Reparse point: {}", path.display()).into());
        }
    }
    if m.file_type().is_symlink() {
        return Err("Symbolic link refused".into());
    }
    Ok(m)
}
fn child(base: &str, name: &str) -> Result<String> {
    if !safe_name(name) {
        return Err(format!("Unsupported file name: {name:?}").into());
    }
    Ok(format!("{}/{name}", base.trim_end_matches('/')))
}
async fn stat(c: &mut AfcClient, path: &str) -> Result<Option<FileInfo>> {
    match c.get_file_info(path).await {
        Ok(info) => Ok(Some(info)),
        Err(IdeviceError::Afc(AfcError::ObjectNotFound)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}
async fn plan(c: &mut AfcClient, mut jobs: Vec<Job>) -> Result<Vec<Entry>> {
    let mut files = Vec::new();
    while let Some(job) = jobs.pop() {
        match job {
            Job::Upload(local, parent) => {
                let name = local
                    .file_name()
                    .and_then(|s| s.to_str())
                    .ok_or("Invalid local name")?;
                let remote = child(&parent, name)?;
                let meta = plain(&local)?;
                if meta.is_dir() {
                    match stat(c, &remote).await? {
                        None => c.mk_dir(&remote).await?,
                        Some(i) if i.st_ifmt == "S_IFDIR" => (),
                        _ => return Err(format!("Directory conflict: {remote}").into()),
                    }
                    for item in fs::read_dir(local)? {
                        jobs.push(Job::Upload(item?.path(), remote.clone()));
                    }
                } else if meta.is_file() {
                    files.push(Entry {
                        local,
                        remote,
                        size: meta.len() as usize,
                        stamp: String::new(),
                        upload: true,
                    });
                } else {
                    return Err("Unsupported local file type".into());
                }
            }
            Job::Download(remote, local) => {
                let info = c.get_file_info(&remote).await?;
                match info.st_ifmt.as_str() {
                    "S_IFDIR" => {
                        match fs::create_dir(&local) {
                            Ok(()) => (),
                            Err(e)
                                if e.kind() == io::ErrorKind::AlreadyExists
                                    && plain(&local)?.is_dir() =>
                            {
                                ()
                            }
                            Err(e) => return Err(e.into()),
                        }
                        for name in c.list_dir(&remote).await? {
                            if name == "." || name == ".." {
                                continue;
                            }
                            jobs.push(Job::Download(child(&remote, &name)?, local.join(name)));
                        }
                    }
                    "S_IFREG" => files.push(Entry {
                        local,
                        remote,
                        size: info.size,
                        stamp: info.modified.to_string(),
                        upload: false,
                    }),
                    _ => return Err(format!("Unsupported AFC file type: {remote}").into()),
                }
            }
        }
    }
    Ok(files)
}

// A pass remains visible while its file is being hashed. Concurrent range
// workers share one counter for the local verification of a single download.
pub(super) struct HashPass {
    pub name: String,
    pub phase: &'static str,
    pub total: u64,
    read: AtomicU64,
}
impl HashPass {
    pub fn bytes(&self) -> u64 {
        self.read.load(Relaxed)
    }
    fn consume(&self, data: &[u8], digest: &mut Sha256) {
        digest.update(data);
        self.read.fetch_add(data.len() as u64, Relaxed);
    }
}
#[derive(Default, Clone)]
pub(super) struct Checks(Arc<std::sync::Mutex<Vec<std::sync::Weak<HashPass>>>>);
impl Checks {
    fn begin(&self, path: &str, phase: &'static str, len: usize) -> Arc<HashPass> {
        let pass = Arc::new(HashPass {
            name: path.rsplit('/').next().unwrap_or(path).to_owned(),
            phase,
            total: len as u64,
            read: AtomicU64::new(0),
        });
        let mut active = self.0.lock().unwrap();
        active.retain(|weak| weak.strong_count() > 0);
        active.push(Arc::downgrade(&pass));
        pass
    }
    pub fn current(&self) -> Option<(Arc<HashPass>, usize)> {
        let active = self.0.lock().unwrap();
        let mut live = active.iter().filter_map(std::sync::Weak::upgrade);
        let first = live.next()?;
        Some((first, live.count()))
    }
}
#[derive(Default, Clone)]
struct Meter {
    checks: Checks,
    writers: Arc<AtomicUsize>,
    peak_writers: Arc<AtomicUsize>,
    copied: Arc<AtomicU64>,
    reused: Arc<AtomicU64>,
}
impl Meter {
    async fn write(
        &self,
        fd: &mut idevice::afc::file::FileDescriptor<'_>,
        data: &[u8],
    ) -> Result<()> {
        let active = self.writers.fetch_add(1, Relaxed) + 1;
        self.peak_writers.fetch_max(active, Relaxed);
        let result = fd.write_entire(data).await;
        self.writers.fetch_sub(1, Relaxed);
        result?;
        self.copied(data.len());
        Ok(())
    }
    fn copied(&self, n: usize) {
        self.copied.fetch_add(n as u64, Relaxed);
    }
    fn reused(&self, n: usize) {
        self.reused.fetch_add(n as u64, Relaxed);
    }
}
pub(super) async fn run(
    provider: &UsbmuxdProvider,
    mode: &AfcMode,
    jobs: Vec<Job>,
    opt: Options,
    sender: &UnboundedSender<GuiCommands>,
) -> Result<String> {
    let start = Instant::now();
    let report = |s: String, p: f32| {
        let _ = sender.send(GuiCommands::Afc(GuiAfcCommands::Progress(s, p)));
    };
    report("Scanning files...".into(), 0.0);
    let mut clients = vec![connect_afc(provider, mode).await?];
    let scope = format!("{}:{mode:?}", provider.udid);
    let (mut jobs, downloads): (Vec<_>, Vec<_>) = jobs
        .into_iter()
        .partition(|job| matches!(job, Job::Upload(..)));
    let batch = if opt.private_upload {
        private_batch(&mut clients[0], &mut jobs, &scope).await?
    } else {
        None
    };
    jobs.extend(downloads);
    let files = plan(&mut clients[0], jobs).await?;
    let total: u64 = files.iter().map(|e| e.size as u64).sum();
    let needed = if files.iter().any(|e| e.size > SEGMENT) {
        opt.lanes
    } else {
        opt.lanes.min(files.len())
    };
    for connection in join_all((1..needed).map(|_| connect_afc(provider, mode))).await {
        clients.push(connection?);
    }
    let (mut outgoing, mut incoming): (
        std::collections::VecDeque<_>,
        std::collections::VecDeque<_>,
    ) = files.into_iter().partition(|e| e.upload);
    let mut files = Vec::new();
    while !outgoing.is_empty() || !incoming.is_empty() {
        files.extend(outgoing.pop_front());
        files.extend(incoming.pop_front());
    }
    let mut clients: Vec<_> = clients.into_iter().map(pool_client).collect();
    let meter = Meter::default();
    let _ = sender.send(GuiCommands::Afc(GuiAfcCommands::Checks(
        meter.checks.clone(),
    )));
    let transfer = async {
        for batch in files.chunks(clients.len()) {
            let width = clients.len() / batch.len();
            let tasks = batch
                .iter()
                .zip(clients.chunks_mut(width))
                .map(|(file, lanes)| {
                    let scope = &scope;
                    let meter = &meter;
                    async move {
                        let result = if file.upload {
                            upload(lanes, file, scope, opt.block, meter).await
                        } else {
                            download(lanes, file, scope, opt.block, meter).await
                        };
                        result.map_err(|e| format!("{}: {e}", file.remote))
                    }
                });
            for r in join_all(tasks).await {
                r?;
            }
        }
        Ok::<(), TransferError>(())
    };
    tokio::pin!(transfer);
    let mut interval = tokio::time::interval(Duration::from_millis(500));
    let mut last = Instant::now();
    let mut prev = 0;
    let mut peak = 0.0_f64;
    loop {
        let finished = tokio::select! { r=&mut transfer => {r?; true}, _=interval.tick()=>false };
        let now = Instant::now();
        let copied = meter.copied.load(Relaxed);
        let done = copied + meter.reused.load(Relaxed);
        let dt = now.duration_since(last).as_secs_f64().max(0.001);
        let rate = (copied - prev) as f64 / dt / 1e6;
        if dt >= 0.1 {
            peak = peak.max(rate);
        }
        let avg = copied as f64 / start.elapsed().as_secs_f64().max(0.001) / 1e6;
        let writers = meter.writers.load(Relaxed);
        let peak_writers = meter.peak_writers.load(Relaxed);
        let eta = if done >= total {
            "verifying / publishing".into()
        } else if rate > 0.0 {
            format!("payload ETA {:.0}s", (total - done) as f64 / (rate * 1e6))
        } else {
            "payload ETA —".into()
        };
        if finished {
            let destination = if let Some((state, path)) = &batch {
                fs::remove_file(state.dir.join(format!("{}.ready", state.id)))?;
                fs::remove_file(state.dir.join("stage-id"))?;
                format!(" · device folder {path}")
            } else {
                String::new()
            };

            return Ok(format!(
                "Verified {} files · {:.2}s · new payload avg {avg:.2} MB/s · sampled peak {peak:.2} MB/s · {} bytes reused · peak upload writers {peak_writers}{destination}",
                files.len(),
                start.elapsed().as_secs_f64(),
                meter.reused.load(Relaxed)
            ));
        }
        report(
            format!(
                "{rate:.2} MB/s · avg {avg:.2} · peak {peak:.2} · upload writers {writers}/{peak_writers} (now/peak) · {eta}"
            ),
            (done as f64 / total.max(1) as f64) as f32,
        );
        prev = copied;
        last = now;
    }
}

#[cfg(test)]
fn hash_reader(mut r: impl Read) -> Result<[u8; 32]> {
    let mut h = Sha256::new();
    io::copy(&mut r, &mut h)?;
    Ok(h.finalize().into())
}
fn local_hash(mut reader: impl Read, pass: &HashPass) -> Result<[u8; 32]> {
    let mut digest = Sha256::new();
    let mut buf = vec![0; 128 * 1024];
    loop {
        let n = match reader.read(&mut buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            r => r?,
        };
        if n == 0 {
            break;
        }
        pass.consume(&buf[..n], &mut digest);
    }
    Ok(digest.finalize().into())
}
async fn remote_hash(
    c: &mut AfcClient,
    path: &str,
    len: usize,
    block: usize,
    pass: &HashPass,
) -> Result<[u8; 32]> {
    let i = c.get_file_info(path).await?;
    if i.st_ifmt != "S_IFREG" || i.size != len {
        return Err("File type or length changed".into());
    }
    let mut fd = c.open(path, AfcFopenMode::RdOnly).await?;
    let result = async {
        let mut h = Sha256::new();
        read_blocks(&mut fd, len, block, |bytes| {
            pass.consume(bytes, &mut h);
            Ok(())
        })
        .await?;
        Ok(h.finalize().into())
    }
    .await;
    fd.close().await?;
    if c.get_file_info(path).await?.size != len {
        return Err("Remote file changed during verification".into());
    }
    result
}

// The lock and UUID live outside the source tree. The UUID names a private staging file.
// Never infer ownership from a user-visible filename or adopt a foreign partial.
struct State {
    dir: PathBuf,
    id: uuid::Uuid,
    _lock: File,
}
impl State {
    fn open(e: &Entry, scope: &str, signature: &str) -> Result<Self> {
        let mut key = Sha256::new();
        for field in [
            scope.as_bytes(),
            e.remote.as_bytes(),
            e.local.as_os_str().as_encoded_bytes(),
            signature.as_bytes(),
            if e.upload { b"up" } else { b"down" },
        ] {
            key.update((field.len() as u64).to_le_bytes());
            key.update(field);
        }
        let dir = std::env::temp_dir()
            .join("afc-finder-turbo-v01")
            .join(format!("{:x}", key.finalize()));
        fs::create_dir_all(&dir)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("lock"))?;
        lock.try_lock()
            .map_err(|e| format!("Transfer state is locked: {e}"))?;
        let idpath = dir.join("stage-id");
        let id = match fs::read_to_string(&idpath) {
            Ok(id) => uuid::Uuid::parse_str(&id)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let id = uuid::Uuid::new_v4();
                let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
                write!(tmp, "{id}")?;
                tmp.as_file().sync_all()?;
                tmp.persist_noclobber(idpath)?;
                id
            }
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            dir,
            id,
            _lock: lock,
        })
    }
    fn name(&self) -> String {
        format!(".afcturbo-{}.part", self.id)
    }
}
fn verified(left: [u8; 32], right: [u8; 32]) -> Result<()> {
    if left != right {
        return Err("SHA-256 mismatch; preserved files for inspection".into());
    }
    Ok(())
}

// Reuse the same exclusive batch directory on retry, including after process restart.
async fn private_batch(
    c: &mut AfcClient,
    jobs: &mut [Job],
    scope: &str,
) -> Result<Option<(State, String)>> {
    let Some(Job::Upload(_, parent)) = jobs.first() else {
        return Ok(None);
    };
    let parent = parent.clone();
    let mut paths = Vec::new();
    for job in jobs.iter() {
        match job {
            Job::Upload(p, base) if *base == parent => paths.push(p.clone()),
            _ => return Err("Mixed upload roots".into()),
        }
    }
    paths.sort();
    let mut digest = Sha256::new();
    for path in &paths {
        let bytes = path.as_os_str().as_encoded_bytes();
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    }
    let identity = Entry {
        local: paths[0].clone(),
        remote: parent.clone(),
        size: 0,
        stamp: String::new(),
        upload: true,
    };
    let state = State::open(&identity, scope, &format!("batch-{:x}", digest.finalize()))?;
    let remote = child(&parent, &format!("AFC Turbo {}", state.id))?;
    let ready = state.dir.join(format!("{}.ready", state.id));
    if ready.try_exists()? {
        if !stat(c, &remote)
            .await?
            .is_some_and(|i| i.st_ifmt == "S_IFDIR")
        {
            return Err(format!("Private upload directory missing: {remote}").into());
        }
    } else {
        if stat(c, &remote).await?.is_some() {
            return Err(format!("Private upload directory already exists: {remote}").into());
        }
        c.mk_dir(&remote).await?;
        File::create_new(ready)?.sync_all()?;
    }
    for job in jobs {
        if let Job::Upload(_, base) = job {
            *base = remote.clone();
        }
    }
    Ok(Some((state, remote)))
}

// Serialize checked renames from Turbo instances on this PC even if their
// source files differ. Other device-side writers cannot participate in this lock.
fn lock_publish_path(scope: &str, remote: &str) -> Result<File> {
    let normalized = remote
        .split('/')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("/")
        .to_lowercase();
    let mut key = Sha256::new();
    key.update(scope);
    key.update([0]);
    key.update(normalized);
    let dir = std::env::temp_dir()
        .join("afc-finder-turbo-v01")
        .join("publication-locks");
    fs::create_dir_all(&dir)?;
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(format!("{:x}", key.finalize())))?;
    f.try_lock()
        .map_err(|e| format!("Another transfer is publishing to {remote}: {e}"))?;
    Ok(f)
}

async fn upload(
    clients: &[PoolClient],
    e: &Entry,
    scope: &str,
    block: usize,
    m: &Meter,
) -> Result<()> {
    let mut client = clients[0].lock().await;
    let c = &mut *client;
    let mut input = File::open(&e.local)?;
    let expected = local_hash(
        &mut input,
        &*m.checks.begin(&e.remote, "计算源文件摘要", e.size),
    )?;
    if let Some(info) = stat(c, &e.remote).await? {
        if info.st_ifmt != "S_IFREG" || info.size != e.size {
            return Err("Destination exists".into());
        }
        verified(
            expected,
            remote_hash(
                c,
                &e.remote,
                e.size,
                block,
                &*m.checks.begin(&e.remote, "设备回读校验", e.size),
            )
            .await?,
        )?;
        m.reused(e.size);
        return Ok(());
    }
    let state = State::open(e, scope, &format!("{expected:?}"))?;
    let (parent, _) = e.remote.rsplit_once('/').ok_or("Missing AFC parent")?;
    let part = child(parent, &state.name())?;
    let info = stat(c, &part).await?;
    let fresh = info.is_none();
    let offset = match info {
        None => 0,
        Some(i) if i.st_ifmt == "S_IFREG" && i.size <= e.size => i.size,
        _ => return Err("Unexpected upload staging file".into()),
    };
    let layout = state.dir.join("offset-layout");
    let mut completed_layout = None;
    // Fully staged files from older releases can be published without opening
    // a write handle. Incomplete sparse files may already have the final size.
    let mut already_verified = false;
    if !fresh && offset == e.size {
        already_verified = remote_hash(
            c,
            &part,
            e.size,
            block,
            &*m.checks.begin(&e.remote, "设备回读校验", e.size),
        )
        .await?
            == expected;
    }
    if already_verified {
        m.reused(e.size);
        if layout.try_exists()? {
            completed_layout = Some(uuid::Uuid::parse_str(&fs::read_to_string(&layout)?)?);
        }
    } else if (layout.try_exists()? || (fresh && clients.len() > 1)) && e.size > SEGMENT {
        // Old append-only partials keep their original prefix validation.
        // A new staging file always receives a fresh checkpoint namespace.
        let generation = if fresh {
            let id = uuid::Uuid::new_v4();
            let mut tmp = tempfile::NamedTempFile::new_in(&state.dir)?;
            write!(tmp, "{id}")?;
            tmp.as_file().sync_all()?;
            tmp.persist(&layout)?;
            c.open(&part, AfcFopenMode::Rw).await?.close().await?;
            id
        } else {
            uuid::Uuid::parse_str(&fs::read_to_string(&layout)?)?
        };
        drop(client);
        write_ranges(clients, e, &part, &state.dir, generation, block, m).await?;
        completed_layout = Some(generation);
        client = clients[0].lock().await;
    } else {
        input.rewind()?;
        if offset > 0 {
            verified(
                local_hash(
                    (&mut input).take(offset as u64),
                    &*m.checks.begin(&e.remote, "读取本地续传前缀", offset),
                )?,
                remote_hash(
                    c,
                    &part,
                    offset,
                    block,
                    &*m.checks.begin(&e.remote, "核对设备续传前缀", offset),
                )
                .await?,
            )?;
            m.reused(offset);
        }
        let mut fd = c.open(&part, AfcFopenMode::Append).await?;
        let result: Result<()> = async {
            let mut buf = write_buffer(block)?;
            write_blocks(&mut fd, &mut input, e.size - offset, block, &mut buf, m).await?;
            Ok(())
        }
        .await;
        fd.close().await?;
        result?;
    }
    let c = &mut *client;
    if !already_verified {
        verified(
            expected,
            remote_hash(
                c,
                &part,
                e.size,
                block,
                &*m.checks.begin(&e.remote, "设备回读校验", e.size),
            )
            .await?,
        )?;
    }
    // MakeLink(existing, new) fails if the destination exists. Rename can replace it.
    match c.link(&part, &e.remote, LinkType::Hardlink).await {
        Ok(()) => c.remove(&part).await?,
        Err(IdeviceError::Afc(AfcError::OpNotSupported)) => {
            let publish: Result<()> = async {
                let _guard = lock_publish_path(scope, &e.remote)?;
                if stat(c, &e.remote).await?.is_some() {
                    return Err(format!("Destination appeared: {}", e.remote).into());
                }
                c.rename(&part, &e.remote).await?;
                Ok(())
            }
            .await;
            publish.map_err(|err| format!("Publish failed: {err}. Staging path: {part}"))?;
        }
        Err(err) => {
            return Err(format!(
                "Cannot publish without replacement: {err}. Verified staging file: {part}"
            )
            .into());
        }
    }
    if let Some(generation) = completed_layout {
        for index in 0..e.size.div_ceil(SEGMENT) {
            let _ = fs::remove_file(state.dir.join(format!("{generation}-{index}.written")));
        }
        let _ = fs::remove_file(layout);
    }
    Ok(())
}

// Each lane owns a separate AFC file descriptor and a local source cursor.
// Never use append or truncating open modes for positional writes.
async fn write_ranges(
    clients: &[PoolClient],
    entry: &Entry,
    part: &str,
    directory: &Path,
    generation: uuid::Uuid,
    block: usize,
    meter: &Meter,
) -> Result<()> {
    let count = entry.size.div_ceil(SEGMENT);
    let width = clients.len().min(count);
    let lanes = clients
        .iter()
        .take(width)
        .enumerate()
        .map(|(lane, client)| async move {
            let mut input = File::open(&entry.local)?;
            let mut client = client.lock().await;
            let mut fd = client.open(part, AfcFopenMode::Rw).await?;
            let result: Result<()> = async {
                let mut buf = write_buffer(block)?;
                for index in (lane..count).step_by(width) {
                    let (start, len) = bounds(index, entry.size);
                    let receipt = directory.join(format!("{generation}-{index}.written"));
                    if receipt.try_exists()? {
                        // The mandatory whole-file remote SHA-256 below also covers reused ranges.
                        meter.reused(len);
                        continue;
                    }
                    input.seek(SeekFrom::Start(start as u64))?;
                    if fd.seek(SeekFrom::Start(start as u64)).await? != start as u64 {
                        return Err("AFC write seek returned the wrong offset".into());
                    }
                    write_blocks(&mut fd, &mut input, len, block, &mut buf, meter).await?;
                    File::create_new(receipt)?.sync_all()?;
                }
                Ok(())
            }
            .await;
            fd.close().await?;
            result
        });
    // Wait for every writer to close before verification or another retry.
    for result in join_all(lanes).await {
        result?;
    }
    Ok(())
}

fn bounds(index: usize, len: usize) -> (usize, usize) {
    let start = index * SEGMENT;
    (start, len.saturating_sub(start).min(SEGMENT))
}
type PoolClient = Arc<tokio::sync::Mutex<AfcClient>>;
fn pool_client(c: AfcClient) -> PoolClient {
    Arc::new(tokio::sync::Mutex::new(c))
}

async fn download(
    clients: &mut [PoolClient],
    e: &Entry,
    scope: &str,
    block: usize,
    m: &Meter,
) -> Result<()> {
    if e.local.try_exists()? {
        if !plain(&e.local)?.is_file() || fs::metadata(&e.local)?.len() != e.size as u64 {
            return Err("Destination exists".into());
        }
        verified(
            local_hash(
                File::open(&e.local)?,
                &*m.checks.begin(&e.remote, "本地整文件校验", e.size),
            )?,
            remote_hash(
                &mut *clients[0].lock().await,
                &e.remote,
                e.size,
                block,
                &*m.checks.begin(&e.remote, "设备回读校验", e.size),
            )
            .await?,
        )?;
        m.reused(e.size);
        return Ok(());
    }
    let state = State::open(e, scope, &format!("{}:{}", e.size, e.stamp))?;
    let part = e.local.with_file_name(state.name());
    match File::create_new(&part) {
        Ok(f) => {
            f.set_len(e.size as u64)?;
            f.sync_all()?;
        }
        Err(err)
            if err.kind() == io::ErrorKind::AlreadyExists
                && plain(&part)?.is_file()
                && fs::metadata(&part)?.len() == e.size as u64 =>
        {
            ()
        }
        Err(err) => return Err(err.into()),
    }
    let next = Arc::new(AtomicUsize::new(0));
    let resumed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let count = e.size.div_ceil(SEGMENT);
    let local_pass = m.checks.begin(&e.remote, "下载分段回读校验", e.size);
    let mut workers = tokio::task::JoinSet::new();
    for client in clients.iter().take(count) {
        let client = Arc::clone(client);
        let next = next.clone();
        let directory = state.dir.clone();
        let id = state.id;
        let part = part.clone();
        let e = e.clone();
        let m = m.clone();
        let resumed = resumed.clone();
        let local_pass = local_pass.clone();
        workers.spawn(async move {
            let mut c = client.lock().await;
            let mut output = OpenOptions::new().read(true).write(true).open(part)?;
            let mut fd = c.open(&e.remote, AfcFopenMode::RdOnly).await?;
            let result: Result<()> = async {
                loop {
                    let idx = next.fetch_add(1, Relaxed);
                    if idx >= count {
                        break;
                    }
                    let (start, len) = bounds(idx, e.size);
                    let receipt = directory.join(format!("{id}-{idx}.sha256"));
                    output.seek(SeekFrom::Start(start as u64))?;
                    if receipt.try_exists()? {
                        let digest = local_hash((&mut output).take(len as u64), &local_pass)?;
                        if digest.as_slice() != fs::read(receipt)? {
                            return Err("Damaged checkpoint; staging file preserved".into());
                        }
                        resumed.store(true, Relaxed);
                        m.reused(len);
                        continue;
                    }
                    if fd.seek(SeekFrom::Start(start as u64)).await? != start as u64 {
                        return Err("AFC seek returned wrong offset".into());
                    }
                    let mut digest = Sha256::new();
                    read_blocks(&mut fd, len, block, |bytes| {
                        output.write_all(bytes)?;
                        digest.update(bytes);
                        m.copied(bytes.len());
                        Ok(())
                    })
                    .await?;
                    output.sync_data()?;
                    output.seek(SeekFrom::Start(start as u64))?;
                    let digest: [u8; 32] = digest.finalize().into();
                    verified(
                        digest,
                        local_hash((&mut output).take(len as u64), &local_pass)?,
                    )?;
                    let mut tmp = tempfile::NamedTempFile::new_in(&directory)?;
                    tmp.write_all(&digest)?;
                    tmp.as_file().sync_all()?;
                    tmp.persist_noclobber(receipt)?;
                }
                Ok(())
            }
            .await;
            fd.close().await?;
            result
        });
    }
    let mut errors = Vec::new();
    while let Some(outcome) = workers.join_next().await {
        match outcome {
            Ok(Ok(())) => (),
            Ok(Err(e)) => errors.push(e.to_string()),
            Err(e) => errors.push(e.to_string()),
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("; ").into());
    }
    drop(local_pass);
    let mut control = clients[0].lock().await;
    if resumed.load(Relaxed) {
        verified(
            local_hash(
                File::open(&part)?,
                &*m.checks.begin(&e.remote, "本地整文件校验", e.size),
            )?,
            remote_hash(
                &mut control,
                &e.remote,
                e.size,
                block,
                &*m.checks.begin(&e.remote, "设备回读校验", e.size),
            )
            .await?,
        )?;
    }
    let current = control.get_file_info(&e.remote).await?;
    if current.st_ifmt != "S_IFREG"
        || current.size != e.size
        || current.modified.to_string() != e.stamp
    {
        return Err("Source changed".into());
    }
    publish_local(&part, &e.local)?;
    for idx in 0..count {
        fs::remove_file(state.dir.join(format!("{}-{idx}.sha256", state.id)))?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "turbo_tests.rs"]
mod tests;

#[cfg(windows)]
fn publish_local(part: &Path, dest: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let wide = |p: &Path| {
        p.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let source = wide(part);
    let target = wide(dest);
    // Both strings are NUL-terminated and live throughout the call. Zero flags
    // prohibit replacement and cross-volume copying; the paths are siblings.
    if unsafe {
        windows_sys::Win32::Storage::FileSystem::MoveFileExW(source.as_ptr(), target.as_ptr(), 0)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
#[cfg(not(windows))]
fn publish_local(part: &Path, dest: &Path) -> io::Result<()> {
    fs::hard_link(part, dest)?;
    fs::remove_file(part)
}
