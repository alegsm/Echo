//! Decode a single pinned gzip stream. Never pass an archive path to the filesystem.
use super::*;
use flate2::bufread::GzDecoder;
use std::{
    collections::HashSet,
    io::{BufRead, BufReader},
};

const BAD: &str = "download_invalid";
const PAYLOAD: u64 = 44_905_494;
const COUNT: usize = 62;
const ROOT: &str = "llama-b13171/";
const BLOCK: usize = 512;

fn field(bytes: &[u8]) -> Result<&str> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    if bytes[end..].iter().any(|&b| b != 0) {
        return Err(BAD);
    }
    std::str::from_utf8(&bytes[..end]).map_err(|_| BAD)
}

pub(super) fn extract(
    file: File,
    runtime: &[Entry],
    stage: &mut Stage,
    live: &dyn Fn() -> bool,
) -> Result<()> {
    let mut gzip = GzDecoder::new(BufReader::new(file));
    let mut names = HashSet::new();
    let mut remaining = PAYLOAD;
    let mut buffer = vec![0; 64 * 1024];
    for _ in 0..COUNT {
        if !live() {
            return Err("busy");
        }
        let mut raw = [0; BLOCK];
        gzip.read_exact(&mut raw).map_err(|_| BAD)?;
        let h = tar::Header::from_byte_slice(&raw);
        let sum: u32 = raw[..148]
            .iter()
            .chain(&raw[156..])
            .map(|&b| u32::from(b))
            .sum();
        if h.cksum().map_err(|_| BAD)? != sum + 8 * 32 || raw[345..].iter().any(|&b| b != 0) {
            return Err(BAD);
        }
        let name = field(&raw[..100])?.strip_prefix(ROOT).ok_or(BAD)?;
        let link = field(&raw[157..257])?;
        let size = h.entry_size().map_err(|_| BAD)?;
        let kind = h.entry_type();
        if !names.insert(name.to_owned()) {
            return Err(BAD);
        }
        if name.is_empty() && kind.is_dir() && size == 0 && link.is_empty() {
            continue;
        }
        if name.is_empty()
            || matches!(name, "." | "..")
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_+".contains(&b))
        {
            return Err(BAD);
        }
        let pin = runtime.iter().copied().find(|e| e.0 == name);
        if let Some((leaf, 0, target)) = pin {
            if !kind.is_symlink() || link != target || size != 0 {
                return Err(BAD);
            }
            stage.link(leaf, target)?;
            continue;
        }
        if !kind.is_file() || !link.is_empty() || pin.is_some_and(|e| e.1 != size) {
            return Err(BAD);
        }
        remaining = remaining.checked_sub(size).ok_or(BAD)?;
        let mut dest = pin.map(|e| stage.create(e.0)).transpose()?;
        let mut hash = Sha256::new();
        let mut left = size as usize;
        while left > 0 {
            if !live() {
                return Err("busy");
            }
            let n = left.min(buffer.len());
            gzip.read_exact(&mut buffer[..n]).map_err(|_| BAD)?;
            if let Some(out) = &mut dest {
                hash.update(&buffer[..n]);
                out.write_all(&buffer[..n]).map_err(|_| IO)?;
            }
            left -= n;
        }
        if let Some(out) = dest {
            if format!("{:x}", hash.finalize()) != pin.unwrap().2 {
                return Err(BAD);
            }
            out.sync_all().map_err(|_| IO)?;
        }
        let pad = (BLOCK - size as usize % BLOCK) % BLOCK;
        gzip.read_exact(&mut buffer[..pad]).map_err(|_| BAD)?;
        if buffer[..pad].iter().any(|&b| b != 0) {
            return Err(BAD);
        }
    }
    if remaining != 0 || runtime.iter().any(|e| !names.contains(e.0)) {
        return Err(BAD);
    }
    // Require the two end blocks, bounded zero record padding, CRC and physical EOF.
    let mut tail = Vec::new();
    (&mut gzip)
        .take(64 * 1024 + 1)
        .read_to_end(&mut tail)
        .map_err(|_| BAD)?;
    if tail.len() < 2 * BLOCK
        || !tail.len().is_multiple_of(BLOCK)
        || tail.iter().any(|&b| b != 0)
        || !gzip.into_inner().fill_buf().map_err(|_| BAD)?.is_empty()
    {
        return Err(BAD);
    }
    Ok(())
}

#[cfg(test)]
pub(in crate::services::polish) fn fixture(entries: &[Entry], defect: &str) -> Vec<u8> {
    use flate2::{write::GzEncoder, Compression};
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let mut left = PAYLOAD;
    for i in 0..COUNT {
        let mut header = tar::Header::new_gnu();
        let (mut name, size, target) = if let Some(&pin) = entries.get(i) {
            pin
        } else {
            ("other", if i == COUNT - 1 { left } else { 1 }, "")
        };
        if i == 0 && defect == "missing" {
            name = "replacement";
        }
        let path = if name == "other" {
            format!("{ROOT}other-{i}")
        } else {
            format!("{ROOT}{name}")
        };
        header.set_path(path).unwrap();
        header.set_size(size);
        left -= size;
        if size == 0 {
            header.set_entry_type(tar::EntryType::Symlink);
            header
                .set_link_name(if defect == "link" {
                    "../escape"
                } else {
                    target
                })
                .unwrap();
        }
        if i == 0 {
            match defect {
                "traversal" => {
                    header.as_mut_bytes()[ROOT.len()..ROOT.len() + 3].copy_from_slice(b"../")
                }
                "duplicate" => header.set_path(format!("{ROOT}one.dylib")).unwrap(),
                "type" => header.set_entry_type(tar::EntryType::Fifo),
                "overflow" => header.set_size(PAYLOAD + 1),
                _ => {}
            }
        }
        header.set_cksum();
        let bytes: &[u8] = match name {
            "llama-server" | "replacement" => b"synthetic runner",
            "one.dylib" => b"lib",
            _ => b"",
        };
        tar.append(&header, bytes.chain(io::repeat(0)).take(size))
            .unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

#[cfg(test)]
#[test]
fn bounded_archive_requires_exact_members_and_complete_gzip() {
    let temp = tempfile::tempdir_in("/private/tmp").unwrap();
    let mut store = Store::new(temp.path().into());
    store.synthetic();
    let mut entries = store.runtime.to_vec();
    for i in 0..33 {
        entries.push((
            Box::leak(format!("extra-{i}").into_boxed_str()),
            0,
            "one.dylib",
        ));
    }
    for defect in [
        "",
        "missing",
        "duplicate",
        "link",
        "type",
        "traversal",
        "overflow",
        "truncated",
        "suffix",
    ] {
        let mut data = fixture(&entries, defect);
        if defect == "truncated" {
            data.pop();
        }
        if defect == "suffix" {
            data.push(0);
        }
        let path = temp.path().join("test.gz");
        std::fs::write(&path, data).unwrap();
        let mut stage = Stage::new(base(temp.path()).unwrap()).unwrap();
        let result = extract(File::open(path).unwrap(), &entries, &mut stage, &|| true);
        assert_eq!(result.is_ok(), defect.is_empty(), "{defect}");
        if result.is_ok() {
            inventory(&stage.folder, entries.iter().map(|e| e.0)).unwrap();
        }
    }
}
