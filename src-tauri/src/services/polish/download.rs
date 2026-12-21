//! Resume only descriptor-bound, synced prefixes. No URL or filename comes from IPC.
use super::super::Cancellation;
use super::*;
use crate::services::local_models::{allowed, header, response_offset};
use reqwest::{
    header::{HeaderMap, LOCATION},
    StatusCode, Url,
};
use std::{
    io::{Seek, SeekFrom},
    time::Duration,
};

const NETWORK: &str = "network_failed";
const BAD: &str = "download_invalid";
const SPACE: &str = "insufficient_space";
const LOG: &str = "echo-partial.json";
const CHUNK: usize = 64 * 1024;
const CHECKPOINT: u64 = 8 * 1024 * 1024;
const RELEASE: &str = "https://github.com/ggml-org/llama.cpp/releases/download/b13171/";

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Prefix {
    pin: String,
    size: u64,
    stamp: Stamp,
    bytes: u64,
    digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    key: ModelId,
    parent: Id,
    directory: Id,
    files: [Prefix; 2],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::services::polish) struct Partial {
    receipt: Receipt,
    stamp: Stamp,
    // Physical lengths can include an uncommitted tail. The receipt's byte
    // counts alone govern hashing, progress and range requests.
    lengths: [u64; 2],
}

impl Partial {
    pub fn bytes(&self) -> u64 {
        self.receipt.files.iter().map(|p| p.bytes).sum()
    }
    pub fn needs_archive(&self) -> bool {
        self.receipt.files[1].bytes != 0
    }
}

fn verify_file(folder: &File, leaf: &str, file: &File, expected: Stamp, bytes: u64) -> Result<()> {
    let meta = file.metadata().map_err(|_| IO)?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
        || ((meta.dev(), meta.ino()), meta.ctime(), meta.ctime_nsec()) != expected
        || stamp(folder, leaf)? != expected
        || meta.len() != bytes
    {
        return Err(CHANGED);
    }
    Ok(())
}

fn digest(hash: &Sha256) -> String {
    format!("{:x}", hash.clone().finalize())
}

fn hash_bytes(file: &mut File, bytes: u64, live: &dyn Fn() -> bool) -> Result<Sha256> {
    let mut hash = Sha256::new();
    let mut buf = vec![0; CHUNK];
    let mut left = bytes as usize;
    while left > 0 {
        if !live() {
            return Err("busy");
        }
        let n = left.min(CHUNK);
        file.read_exact(&mut buf[..n]).map_err(|_| INVALID)?;
        hash.update(&buf[..n]);
        left -= n;
    }
    Ok(hash)
}

fn prefix_hash(
    folder: &File,
    leaf: &str,
    p: &Prefix,
    length: u64,
    live: &dyn Fn() -> bool,
) -> Result<Sha256> {
    let mut file = regular(folder, leaf)?;
    verify_file(folder, leaf, &file, p.stamp, length)?;
    let hash = hash_bytes(&mut file, p.bytes, live)?;
    verify_file(folder, leaf, &file, p.stamp, length)?;
    if digest(&hash) != p.digest || (p.bytes == p.size && p.digest != p.pin) {
        return Err(BAD);
    }
    Ok(hash)
}

impl Store {
    fn pins(&self) -> [Entry; 2] {
        [self.model, self.archive]
    }

    fn read_partial(&self, parent: &File, folder: &File) -> Result<Partial> {
        let meta = folder.metadata().map_err(|_| IO)?;
        if meta.mode() & 0o077 != 0 || meta.uid() != uid() {
            return Err(INVALID);
        }
        inventory(folder, [self.model.0, self.archive.0, LOG])?;
        let before = stamp(folder, LOG)?;
        let file = regular(folder, LOG)?;
        let len = file.metadata().map_err(|_| IO)?.len();
        if len > 4096 {
            return Err(INVALID);
        }
        let mut receipt: Receipt =
            serde_json::from_reader((&file).take(4097)).map_err(|_| INVALID)?;
        verify_file(folder, LOG, &file, before, len)?;
        if receipt.parent != id(parent)?
            || receipt.directory != id(folder)?
            || receipt.key != self.key
        {
            return Err(CHANGED);
        }
        let mut lengths = [0; 2];
        for (i, ((leaf, size, pin), p)) in
            self.pins().into_iter().zip(&mut receipt.files).enumerate()
        {
            if p.size != size || p.pin != pin || p.bytes > size {
                return Err(INVALID);
            }
            let file = regular(folder, leaf)?;
            let observed = stamp(folder, leaf)?;
            let length = file.metadata().map_err(|_| IO)?.len();
            if observed.0 != p.stamp.0 || !(p.bytes..=size).contains(&length) {
                return Err(CHANGED);
            }
            // A write or truncation can change ctime before the next checkpoint.
            // Bind the observed stamp to the proof and rehash on any cache miss.
            verify_file(folder, leaf, &file, observed, length)?;
            p.stamp = observed;
            lengths[i] = length;
        }
        Ok(Partial {
            receipt,
            lengths,
            stamp: before,
        })
    }

    pub fn partial(
        &self,
        cached: Option<&Partial>,
        live: &dyn Fn() -> bool,
    ) -> Result<Option<Partial>> {
        let Some(parent) = self.parent()? else {
            return Ok(None);
        };
        let Some(folder) = optional(&parent, self.key.partial())? else {
            return Ok(None);
        };
        let proof = self.read_partial(&parent, &folder)?;
        if Some(&proof) != cached {
            for (i, (entry, p)) in self
                .pins()
                .into_iter()
                .zip(&proof.receipt.files)
                .enumerate()
            {
                prefix_hash(&folder, entry.0, p, proof.lengths[i], live)?;
            }
            self.check_partial(&proof)?;
        }
        Ok(Some(proof))
    }

    fn check_partial(&self, proof: &Partial) -> Result<Stage> {
        let parent = self.parent()?.ok_or(CHANGED)?;
        let folder = dir(&parent, self.key.partial()).map_err(|_| CHANGED)?;
        if self.read_partial(&parent, &folder)? != *proof {
            return Err(CHANGED);
        }
        let mut stage = Stage {
            parent,
            folder,
            leaf: self.key.partial().into(),
            keep: true,
            owned: Vec::new(),
            frozen: Vec::new(),
        };
        for (entry, p) in self.pins().into_iter().zip(&proof.receipt.files) {
            stage.owned.push((entry.0, p.stamp.0));
            stage.frozen.push(p.stamp);
        }
        stage.owned.push((LOG, proof.stamp.0));
        stage.frozen.push(proof.stamp);
        stage.check_entries()?;
        Ok(stage)
    }

    pub fn retained(&self, proof: &Partial) -> Result<()> {
        self.check_partial(proof).map(drop)
    }

    pub fn isolate_partial(&self, proof: &Partial) -> Result<Stage> {
        let mut stage = self.check_partial(proof)?;
        let temp = uuid::Uuid::new_v4().to_string();
        stage.publish(&temp)?;
        if !stage.bound() || self.read_partial(&stage.parent, &stage.folder).as_ref() != Ok(proof) {
            let _ = rename(&stage.parent, &stage.leaf, self.key.partial());
            return Err(CHANGED);
        }
        Ok(stage)
    }

    fn new_partial(&self, parent: File) -> Result<Partial> {
        let mut stage = Stage::new(parent)?;
        let mut create = |(leaf, size, pin): Entry| -> Result<Prefix> {
            stage.create(leaf)?.sync_all().map_err(|_| IO)?;
            Ok(Prefix {
                pin: pin.into(),
                size,
                stamp: stamp(&stage.folder, leaf)?,
                bytes: 0,
                digest: digest(&Sha256::new()),
            })
        };
        let files = [create(self.model)?, create(self.archive)?];
        let receipt = Receipt {
            key: self.key,
            parent: id(&stage.parent)?,
            directory: id(&stage.folder)?,
            files,
        };
        let file = stage.create(LOG)?;
        serde_json::to_writer(&file, &receipt).map_err(|_| IO)?;
        file.sync_all().map_err(|_| IO)?;
        stage.freeze()?;
        let proof = self.read_partial(&stage.parent, &stage.folder)?;
        stage.folder.sync_all().map_err(|_| IO)?;
        stage.publish(self.key.partial())?;
        stage.parent.sync_all().map_err(|_| IO)?;
        self.check_partial(&proof)?;
        stage.retain();
        Ok(proof)
    }

    fn space(&self, parent: &File, needed: u64) -> Result<()> {
        #[cfg(test)]
        if let Some(available) = self.transport.available {
            return (available >= needed).then_some(()).ok_or(SPACE);
        }
        let mut stat = std::mem::MaybeUninit::uninit();
        // SAFETY: The directory stays open and a successful fstatvfs initializes stat.
        let stats = unsafe {
            if libc::fstatvfs(parent.as_raw_fd(), stat.as_mut_ptr()) != 0 {
                return Err(IO);
            }
            stat.assume_init()
        };
        let free = (stats.f_bavail as u64).saturating_mul(stats.f_frsize);
        (free >= needed).then_some(()).ok_or(SPACE)
    }

    // Only a sealed, fully verified stage from a previous interrupted install
    // can be reclaimed. Never traverse or delete unknown directory contents.
    fn reclaim(&self, parent: &File, live: &dyn Fn() -> bool) -> Result<()> {
        let leaf = self.key.prepared();
        if let Some(folder) = optional(parent, leaf)? {
            let proof = self.proof(parent, &folder)?;
            for entry in self.entries() {
                transfer(&folder, entry, None, live, &mut |_| {})?;
            }
            if !live() {
                return Err("busy");
            }
            self.isolate_verified(dir_current(parent)?, folder, leaf, &proof)?
                .remove()?;
        }
        Ok(())
    }

    fn download_root(&self) -> Result<File> {
        if self.parent()?.is_none() {
            let root = base(&self.root)?;
            // SAFETY: The descriptor and constant basename remain live throughout mkdirat.
            if unsafe { libc::mkdirat(root.as_raw_fd(), c"polish".as_ptr(), 0o700) } != 0 {
                return Err(IO);
            }
        }
        let parent = self.parent()?.ok_or(CHANGED)?;
        if optional(&parent, self.key.install())?.is_some() {
            return Err(CHANGED);
        }
        Ok(parent)
    }
}

struct Writer<'a> {
    store: &'a Store,
    stage: Stage,
    proof: &'a mut Partial,
    index: usize,
    file: File,
    hash: Sha256,
}

impl Writer<'_> {
    fn check(&self) -> Result<()> {
        if !self.stage.bound()
            || id(&self.store.parent()?.ok_or(CHANGED)?)? != self.proof.receipt.parent
        {
            return Err(CHANGED);
        }
        let p = &self.proof.receipt.files[self.index];
        let leaf = self.store.pins()[self.index].0;
        verify_file(
            &self.stage.folder,
            leaf,
            &self.file,
            p.stamp,
            self.proof.lengths[self.index],
        )
    }

    fn refresh(&mut self) -> Result<()> {
        let p = &mut self.proof.receipt.files[self.index];
        let leaf = self.store.pins()[self.index].0;
        p.stamp = stamp(&self.stage.folder, leaf)?;
        if p.stamp.0 != self.stage.owned[self.index].1 {
            return Err(CHANGED);
        }
        self.proof.lengths[self.index] = p.bytes;
        self.stage.frozen[self.index] = p.stamp;
        self.check()
    }

    fn discard_tail(&mut self) -> Result<()> {
        self.stage.check_entries()?;
        self.check()?;
        let bytes = self.proof.receipt.files[self.index].bytes;
        self.file.set_len(bytes).map_err(|_| IO)?;
        self.file.seek(SeekFrom::Start(bytes)).map_err(|_| IO)?;
        self.refresh()
    }

    fn restart(&mut self) -> Result<()> {
        // Commit zero before destructive truncation. Either crash window leaves
        // the old contents as an ignorable tail, never a short trusted prefix.
        self.proof.receipt.files[self.index].bytes = 0;
        self.hash = Sha256::new();
        self.sync()?;
        self.discard_tail()
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.check()?;
        self.file.write_all(bytes).map_err(|_| IO)?;
        self.hash.update(bytes);
        self.proof.receipt.files[self.index].bytes += bytes.len() as u64;
        self.refresh()
    }

    fn sync(&mut self) -> Result<()> {
        self.check()?;
        self.file.sync_all().map_err(|_| IO)?;
        self.proof.receipt.files[self.index].digest = digest(&self.hash);

        // Keep the scratch receipt outside the exact partial inventory. A torn
        // write cannot affect the active receipt. Swap preserves both inodes
        // until we identify the displaced receipt for cleanup.
        let mut scratch = Stage::new(dir_current(&self.stage.parent)?)?;
        let log = scratch.create(LOG)?;
        serde_json::to_writer(&log, &self.proof.receipt).map_err(|_| IO)?;
        log.sync_all().map_err(|_| IO)?;
        scratch.freeze()?;
        self.stage.check_entries()?;
        self.check()?;
        let leaf = name(LOG);
        // SAFETY: Both directories and the constant basename live through the swap.
        if unsafe {
            libc::renameatx_np(
                scratch.folder.as_raw_fd(),
                leaf.as_ptr(),
                self.stage.folder.as_raw_fd(),
                leaf.as_ptr(),
                libc::RENAME_SWAP,
            )
        } != 0
        {
            return Err(IO);
        }
        let displaced = stamp(&scratch.folder, LOG)?;
        let current = stamp(&self.stage.folder, LOG)?;
        if displaced.0 != self.proof.stamp.0 || current.0 != id(&log)? {
            return Err(CHANGED);
        }
        scratch.owned[0].1 = displaced.0;
        scratch.frozen[0] = displaced;
        self.proof.stamp = current;
        self.stage.owned[2].1 = current.0;
        self.stage.frozen[2] = current;
        self.stage.folder.sync_all().map_err(|_| IO)?;
        self.store.check_partial(self.proof)?;
        Ok(())
    }
}

#[cfg(test)]
#[derive(Clone, Default)]
pub(in crate::services::polish) struct Mock {
    pub available: Option<u64>,
    pub replies: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<Response>>>,
    pub calls: std::sync::Arc<std::sync::Mutex<Vec<(String, u64)>>>,
}

pub(in crate::services::polish) struct Response {
    pub status: StatusCode,
    pub headers: HeaderMap,
    #[cfg(test)]
    pub chunks: std::collections::VecDeque<Option<bytes::Bytes>>,
    #[cfg(not(test))]
    body: reqwest::Response,
}

impl Response {
    async fn chunk(&mut self) -> Result<Option<bytes::Bytes>> {
        #[cfg(test)]
        match self.chunks.pop_front() {
            Some(None) => std::future::pending().await,
            Some(bytes) => Ok(bytes),
            None => Ok(None),
        }
        #[cfg(not(test))]
        self.body.chunk().await.map_err(|_| NETWORK)
    }
}

fn approved(url: &Url, archive: bool) -> bool {
    if !archive {
        return allowed(url);
    }
    url.scheme() == "https"
        && matches!(
            url.host_str(),
            Some("github.com" | "release-assets.githubusercontent.com")
        )
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

impl Store {
    async fn request(&self, archive: bool, offset: u64, cancel: &Cancellation) -> Result<Response> {
        #[cfg(not(test))]
        let client = reqwest::Client::builder()
            .https_only(true)
            .no_proxy()
            .referer(false)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_gzip()
            .no_deflate()
            .no_brotli()
            .no_zstd()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| NETWORK)?;
        let source = if archive {
            format!("{RELEASE}{}", ARCHIVE.0)
        } else {
            self.key.url()
        };
        let mut url = Url::parse(&source).map_err(|_| BAD)?;
        for _ in 0..=5 {
            if cancel.cancelled() {
                return Err("busy");
            }
            if !approved(&url, archive) {
                return Err(BAD);
            }
            #[cfg(test)]
            let response = {
                self.transport
                    .calls
                    .lock()
                    .unwrap()
                    .push((url.to_string(), offset));
                self.transport
                    .replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .ok_or(NETWORK)?
            };
            #[cfg(not(test))]
            let response = {
                use reqwest::header::{ACCEPT_ENCODING, RANGE};
                let mut get = client.get(url.clone()).header(ACCEPT_ENCODING, "identity");
                if offset != 0 {
                    get = get.header(RANGE, format!("bytes={offset}-"));
                }
                let body = get.send().await.map_err(|_| NETWORK)?;
                Response {
                    status: body.status(),
                    headers: body.headers().clone(),
                    body,
                }
            };
            if !matches!(response.status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                return Ok(response);
            }
            let location = header(&response.headers, LOCATION)
                .map_err(|_| BAD)?
                .ok_or(BAD)?;
            url = url.join(location).map_err(|_| BAD)?;
        }
        Err(BAD)
    }
}

struct Transfer<'a> {
    store: &'a Store,
    cancel: &'a Cancellation,
    progress: &'a dyn Fn(bool, u64, u64),
    total: u64,
    staging: u64,
}

impl Transfer<'_> {
    fn receive(&self, proof: &mut Partial, index: usize) -> Result<()> {
        let stage = self.store.check_partial(proof)?;
        let leaf = self.store.pins()[index].0;
        let p = &proof.receipt.files[index];
        let hash = prefix_hash(&stage.folder, leaf, p, proof.lengths[index], &|| {
            !self.cancel.cancelled()
        })?;
        let (size, offset) = (p.size, p.bytes);
        if size == offset {
            return Ok(());
        }
        let mut file = open(&stage.folder, leaf, libc::O_WRONLY, 0).map_err(|_| CHANGED)?;
        file.seek(SeekFrom::Start(offset)).map_err(|_| IO)?;
        let mut writer = Writer {
            store: self.store,
            stage,
            proof,
            index,
            file,
            hash,
        };
        if writer.proof.lengths[index] > offset {
            if self.cancel.cancelled() {
                return Err("busy");
            }
            writer.discard_tail()?;
        }
        let mut dirty = 0;
        let result = tauri::async_runtime::block_on(async {
            let mut cancel = self.cancel.0.subscribe();
            let mut stopped = std::pin::pin!(cancel.wait_for(|v| *v));
            let mut stream = std::pin::pin!(async {
                let mut response = self.store.request(index == 1, offset, self.cancel).await?;
                let mut count = response_offset(response.status, &response.headers, offset, size)
                    .map_err(|error| match error {
                    crate::services::local_models::Error::Http => NETWORK,
                    _ => BAD,
                })?;
                if count != offset {
                    self.store.space(
                        &writer.stage.parent,
                        self.staging + self.total - writer.proof.bytes() + offset,
                    )?;
                    if self.cancel.cancelled() {
                        return Err("busy");
                    }
                    writer.restart()?;
                    (self.progress)(false, writer.proof.bytes(), self.total);
                }
                while let Some(chunk) = response.chunk().await? {
                    if chunk.len() as u64 > size - count {
                        return Err(BAD);
                    }
                    for part in chunk.chunks(CHUNK) {
                        if self.cancel.cancelled() {
                            return Err("busy");
                        }
                        writer.write(part)?;
                        count += part.len() as u64;
                        dirty += part.len() as u64;
                        if dirty >= CHECKPOINT && count < size {
                            writer.sync()?;
                            dirty = 0;
                        }
                        (self.progress)(false, writer.proof.bytes(), self.total);
                    }
                }
                if count != size {
                    return Err(NETWORK);
                }
                Ok(())
            });
            use std::{
                future::{poll_fn, Future},
                task::Poll,
            };
            tokio::time::timeout(
                Duration::from_secs(3600),
                poll_fn(|cx| {
                    if stopped.as_mut().poll(cx).is_ready() {
                        return Poll::Ready(Err("busy"));
                    }
                    stream.as_mut().poll(cx)
                }),
            )
            .await
            .map_err(|_| NETWORK)?
        });
        if dirty != 0 {
            let p = &writer.proof.receipt.files[index];
            // A corrupt completed transfer must never become a trusted resume point.
            if p.bytes == size && (digest(&writer.hash) != p.pin || result == Err(BAD)) {
                writer.restart()?;
                return Err(BAD);
            }
            writer.sync()?;
        }
        result
    }
}

impl Store {
    pub fn download(
        &self,
        retained: &mut Option<Partial>,
        reuse: Option<(&Store, &Identity)>,
        cancel: &Cancellation,
        progress: impl Fn(bool, u64, u64),
    ) -> Result<(Stage, Identity, Partial)> {
        let live = || !cancel.cancelled();
        let parent = self.download_root()?;
        let expected = retained.as_ref();
        if self.partial(expected, &live)?.as_ref() != expected {
            return Err(CHANGED);
        }
        let reuse = reuse.filter(|(other, proof)| {
            !expected.is_some_and(Partial::needs_archive) && other.check(proof).is_ok()
        });
        let total = self.model.1 + if reuse.is_none() { self.archive.1 } else { 0 };
        let staging = self.entries().map(|e| e.1).sum::<u64>();
        let have = expected.map_or(0, Partial::bytes);
        progress(false, have, total);
        self.reclaim(&parent, &live)?;
        self.space(&parent, staging + total - have)?;
        if !live() {
            return Err("busy");
        }
        if expected.is_none() {
            *retained = Some(self.new_partial(parent)?);
        }
        let proof = retained.as_mut().ok_or(CHANGED)?;
        let transfer_op = Transfer {
            store: self,
            cancel,
            progress: &progress,
            total,
            staging,
        };
        transfer_op.receive(proof, 0)?;
        if reuse.is_none() {
            transfer_op.receive(proof, 1)?;
        }
        progress(true, proof.bytes(), total);
        if !live() {
            return Err("busy");
        }
        let source = self.check_partial(proof)?;
        let mut stage = Stage::new(dir_current(&source.parent)?)?;
        transfer(
            &source.folder,
            self.model,
            Some(&mut stage),
            &live,
            &mut |_| {},
        )?;
        if let Some((other, identity)) = reuse {
            let folder = other.check(identity)?;
            for &entry in self.runtime {
                transfer(&folder, entry, Some(&mut stage), &live, &mut |_| {})?;
            }
            other.check(identity)?;
        } else {
            let mut archive = regular(&source.folder, self.archive.0)?;
            let prefix = &proof.receipt.files[1];
            verify_file(
                &source.folder,
                self.archive.0,
                &archive,
                prefix.stamp,
                prefix.bytes,
            )?;
            let hash = hash_bytes(&mut archive, self.archive.1, &live)?;
            if digest(&hash) != self.archive.2 {
                return Err(BAD);
            }
            verify_file(
                &source.folder,
                self.archive.0,
                &archive,
                prefix.stamp,
                prefix.bytes,
            )?;
            archive.rewind().map_err(|_| IO)?;
            archive::extract(archive, self.runtime, &mut stage, &live)?;
        }
        self.check_partial(proof)?;
        let (mut stage, identity) = self.seal(stage, &live)?;
        stage.publish(self.key.prepared())?;
        Ok((stage, identity, proof.clone()))
    }
}

#[cfg(test)]
impl Mock {
    pub fn push(
        &self,
        status: u16,
        chunks: Vec<Option<bytes::Bytes>>,
        headers: &[(&'static str, &str)],
    ) {
        let mut response = Response {
            status: StatusCode::from_u16(status).unwrap(),
            headers: HeaderMap::new(),
            chunks: chunks.into(),
        };
        for &(key, value) in headers {
            response.headers.append(key, value.parse().unwrap());
        }
        self.replies.lock().unwrap().push_back(response);
    }
}

#[cfg(test)]
impl Store {
    pub fn mock_archive(&mut self) -> bytes::Bytes {
        let bytes = archive::fixture(self.runtime, "");
        self.archive = (
            ARCHIVE.0,
            bytes.len() as u64,
            Box::leak(format!("{:x}", Sha256::digest(&bytes)).into_boxed_str()),
        );
        bytes.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn redirect_policies_remain_separate() {
        for (url, hf, release) in [
            ("https://github.com/file", false, true),
            (
                "https://release-assets.githubusercontent.com/file",
                false,
                true,
            ),
            ("https://huggingface.co/file", true, false),
            ("https://us.aws.cdn.hf.co/file", true, false),
            ("http://github.com/file", false, false),
            ("https://user@github.com/file", false, false),
            ("https://github.com:444/file", false, false),
            ("https://other.example/file", false, false),
        ] {
            let url = Url::parse(url).unwrap();
            assert_eq!(approved(&url, false), hf);
            assert_eq!(approved(&url, true), release);
        }
    }

    #[test]
    fn only_validated_hops_are_requested_and_ranges_are_preserved() {
        let temp = tempfile::tempdir_in("/private/tmp").unwrap();
        let store = Store::new(temp.path().into()).for_model(ModelId::S1);
        let mock = &store.transport;
        let cancel = Cancellation::default();
        let request = || tauri::async_runtime::block_on(store.request(false, 3, &cancel));
        mock.push(
            302,
            vec![],
            &[("location", "https://us.aws.cdn.hf.co/file")],
        );
        mock.push(307, vec![], &[("location", "https://github.com/file")]);
        assert_eq!(request().err(), Some(BAD));
        let calls = mock.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0], (ModelId::S1.url(), 3));
        assert_eq!(calls[1], ("https://us.aws.cdn.hf.co/file".into(), 3));
        for _ in 0..6 {
            mock.push(302, vec![], &[("location", "/file")]);
        }
        assert_eq!(request().err(), Some(BAD));
        assert_eq!(mock.calls.lock().unwrap().len(), 8);
        cancel.cancel();
        assert_eq!(request().err(), Some("busy"));
        assert_eq!(mock.calls.lock().unwrap().len(), 8);
    }

    #[test]
    fn resume_reclaims_only_verified_sealed_stages() {
        let temp = tempfile::tempdir_in("/private/tmp").unwrap();
        let mut store = Store::new(temp.path().into());
        store.synthetic();
        let archive = store.mock_archive();
        let cancel = Cancellation::default();
        store.transport.push(200, vec![Some("model".into())], &[]);
        store.transport.push(200, vec![Some(archive)], &[]);
        let mut retained = None;
        let (mut abandoned, _, _) = store
            .download(&mut retained, None, &cancel, |_, _, _| {})
            .unwrap();
        abandoned.retain();
        drop(abandoned);
        let path = temp.path().join("polish/prepared-onivo/one.dylib");
        assert!(path.is_file());
        let (mut next, _, _) = store
            .download(&mut retained, None, &cancel, |_, _, _| {})
            .unwrap();
        next.retain();
        drop(next);
        std::fs::write(&path, b"bad").unwrap();
        assert!(store
            .download(&mut retained, None, &cancel, |_, _, _| {})
            .is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"bad");
        assert_eq!(store.transport.calls.lock().unwrap().len(), 2);
    }

    #[test]
    fn space_ranges_restart_and_partial_tampering() {
        let temp = tempfile::tempdir_in("/private/tmp").unwrap();
        let mut store = Store::new(temp.path().into());
        store.synthetic();
        store.transport.available = Some(0);
        let cancel = Cancellation::default();
        let attempt = |store: &Store, proof: Option<&Partial>| {
            store
                .download(&mut proof.cloned(), None, &cancel, |_, _, _| {})
                .err()
        };
        assert_eq!(attempt(&store, None), Some(SPACE));
        assert!(store.transport.calls.lock().unwrap().is_empty());
        store.transport.available = None;
        let mock = &store.transport;
        mock.push(200, vec![Some("mo".into())], &[]);
        assert_eq!(attempt(&store, None), Some(NETWORK));
        let p = store.partial(None, &|| true).unwrap().unwrap();
        assert_eq!(p.bytes(), 2);
        mock.push(206, vec![], &[("content-range", "bytes 1-4/5")]);
        assert_eq!(attempt(&store, Some(&p)), Some(BAD));
        mock.push(
            206,
            vec![Some("del!".into())],
            &[("content-range", "bytes 2-4/5")],
        );
        assert_eq!(attempt(&store, Some(&p)), Some(BAD));
        mock.push(200, vec![Some("other".into())], &[]);
        assert_eq!(attempt(&store, Some(&p)), Some(BAD));
        let empty = store.partial(None, &|| true).unwrap().unwrap();
        assert_eq!(empty.bytes(), 0);
        let path = temp.path().join("polish/partial-onivo/test.gguf");
        std::fs::write(&path, "keep").unwrap();
        assert!(attempt(&store, Some(&empty)).is_some());
        assert!(store.isolate_partial(&empty).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"keep");
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use std::fs;

    #[test]
    fn torn_staged_receipt_preserves_previous_checkpoint_until_atomic_replacement() {
        let temp = tempfile::tempdir_in("/private/tmp").unwrap();
        let mut store = Store::new(temp.path().into());
        store.synthetic();
        let cancel = Cancellation::default();
        let mut proof = None;
        store.transport.push(200, vec![Some("mo".into())], &[]);
        assert_eq!(
            store
                .download(&mut proof, None, &cancel, |_, _, _| {})
                .err(),
            Some(NETWORK)
        );
        let path = temp.path().join("polish/partial-onivo/echo-partial.json");
        let mut previous = File::open(&path).unwrap();
        let saved = fs::read(&path).unwrap();
        let mut interrupted = Stage::new(store.parent().unwrap().unwrap()).unwrap();
        interrupted.create(LOG).unwrap().write_all(b"{").unwrap();
        interrupted.retain();
        let mut reopened = Store::new(temp.path().into());
        reopened.synthetic();
        assert_eq!(reopened.partial(None, &|| true).unwrap(), proof);
        reopened.transport.push(
            206,
            vec![Some("d".into())],
            &[("content-range", "bytes 2-4/5")],
        );
        assert_eq!(
            reopened
                .download(&mut proof, None, &cancel, |_, _, _| {})
                .err(),
            Some(NETWORK)
        );
        let mut old_bytes = Vec::new();
        previous.read_to_end(&mut old_bytes).unwrap();
        assert_eq!(old_bytes, saved);
        assert_eq!(
            reopened.partial(None, &|| true).unwrap().unwrap().bytes(),
            3
        );
        assert_eq!(
            fs::read(temp.path().join("polish").join(&interrupted.leaf).join(LOG)).unwrap(),
            b"{"
        );
    }

    #[test]
    fn interrupted_full_response_restart_forgets_old_offset_before_truncation() {
        let temp = tempfile::tempdir_in("/private/tmp").unwrap();
        let mut store = Store::new(temp.path().into());
        store.synthetic();
        let cancel = Cancellation::default();
        store.transport.push(200, vec![Some("mo".into())], &[]);
        let mut proof = None;
        assert_eq!(
            store
                .download(&mut proof, None, &cancel, |_, _, _| {})
                .err(),
            Some(NETWORK)
        );
        store.transport.push(200, vec![], &[]);
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = store.download(&mut proof, None, &cancel, |_, n, _| {
                if n == 0 {
                    panic!("restart interrupted");
                }
            });
        }));
        assert!(interrupted.is_err());
        let mut reopened = Store::new(temp.path().into());
        reopened.synthetic();
        let mut proof = reopened.partial(None, &|| true).unwrap();
        assert_eq!(proof.as_ref().unwrap().bytes(), 0);
        reopened.transport.push(200, vec![Some("m".into())], &[]);
        assert_eq!(
            reopened
                .download(&mut proof, None, &cancel, |_, _, _| {})
                .err(),
            Some(NETWORK)
        );
        assert_eq!(reopened.transport.calls.lock().unwrap()[0].1, 0);
        assert_eq!(
            reopened.partial(None, &|| true).unwrap().unwrap().bytes(),
            1
        );
    }

    #[test]
    fn recovery_rejects_changed_prefix_shortened_or_swapped_payload_and_stale_remove() {
        for change in ["prefix", "short", "swap", "oversize", "unknown", "stale"] {
            let temp = tempfile::tempdir_in("/private/tmp").unwrap();
            let mut store = Store::new(temp.path().into());
            store.synthetic();
            let cancel = Cancellation::default();
            store.transport.push(200, vec![Some("mo".into())], &[]);
            assert_eq!(
                store.download(&mut None, None, &cancel, |_, _, _| {}).err(),
                Some(NETWORK)
            );
            let path = temp.path().join("polish/partial-onivo/test.gguf");
            fs::write(&path, "mox").unwrap();
            let proof = store.partial(None, &|| true).unwrap().unwrap();
            match change {
                "prefix" => fs::write(&path, "max").unwrap(),
                "short" => fs::write(&path, "m").unwrap(),
                "swap" => {
                    fs::rename(&path, temp.path().join("original")).unwrap();
                    fs::write(&path, "mox").unwrap();
                    fs::set_permissions(
                        &path,
                        fs::metadata(temp.path().join("original"))
                            .unwrap()
                            .permissions(),
                    )
                    .unwrap();
                }
                "oversize" => fs::write(&path, "model!").unwrap(),
                "unknown" => fs::write(path.with_file_name("unknown"), "keep").unwrap(),
                _ => fs::write(&path, "moxx").unwrap(),
            }
            let before = fs::read(&path).unwrap();
            if change != "stale" {
                assert!(store.partial(None, &|| true).is_err());
            }
            assert!(store.isolate_partial(&proof).is_err());
            assert!(store
                .download(&mut Some(proof), None, &cancel, |_, _, _| {})
                .is_err());
            assert_eq!(fs::read(&path).unwrap(), before);
            assert_eq!(store.transport.calls.lock().unwrap().len(), 1);
        }
    }
}
