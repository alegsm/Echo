//! Parse the original UTC Tauri header or Echo's numeric prefix. Never use
//! file modification time, which a new append would refresh.
use super::{MAX_WRITE_BYTES, RETENTION};
use std::{
    collections::{BTreeMap, HashMap},
    io::{self, BufRead, Read},
};

fn number(s: &str) -> Option<u64> {
    if !s.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn utc(date: &str, time: &str, separator: char) -> Option<u64> {
    if date.len() != 10
        || time.len() != 8
        || !date.is_ascii()
        || !time.is_ascii()
        || &date[4..5] != "-"
        || &date[7..8] != "-"
        || !time[2..3].starts_with(separator)
        || !time[5..6].starts_with(separator)
    {
        return None;
    }
    let year = number(&date[..4])?;
    let month = number(&date[5..7])?;
    let day = number(&date[8..])?;
    let hour = number(&time[..2])?;
    let minute = number(&time[3..5])?;
    let second = number(&time[6..])?;
    if year < 1970 || !(1..=12).contains(&month) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let leaps = |y: u64| y / 4 - y / 100 + y / 400;
    let lengths = [
        31,
        28 + leaps(year) - leaps(year - 1),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let index = month as usize - 1;
    if day == 0 || day > lengths[index] {
        return None;
    }
    let days = (year - 1970) * 365 + leaps(year - 1) - leaps(1969)
        + lengths[..index].iter().sum::<u64>()
        + day
        - 1;
    Some((((days * 24 + hour) * 60 + minute) * 60 + second) * 1000)
}

pub(super) fn legacy(name: &str) -> bool {
    let Some(stamp) = name.strip_prefix("Echo_").and_then(|s| {
        s.strip_suffix(".log")
            .or_else(|| s.strip_suffix(".log.bak"))
    }) else {
        return false;
    };
    stamp
        .split_once('_')
        .and_then(|(date, time)| utc(date, time, '-'))
        .is_some()
}

fn field(s: &str) -> Option<(&str, &str)> {
    s.strip_prefix('[')?.split_once(']')
}

fn timestamp(line: &[u8]) -> Option<u64> {
    let (first, rest) = field(std::str::from_utf8(line).ok()?)?;
    if rest.starts_with(' ') {
        return number(first);
    }
    let (time, rest) = field(rest)?;
    let (target, rest) = field(rest)?;
    let (level, rest) = field(rest)?;
    if target.is_empty()
        || target.contains(['[', '\r'])
        || !matches!(level, "INFO" | "ERROR" | "WARN" | "TRACE" | "DEBUG")
        || !rest.starts_with(' ')
    {
        return None;
    }
    utc(first, time, ':')
}

// Entries from inactive and legacy files may be out of order. Bound retained
// payload even when the source is much larger than the rotation budget.
#[derive(Default)]
pub(super) struct Records {
    lines: BTreeMap<(u64, u64), (usize, Vec<u8>)>,
    bytes: usize,
    sequence: u64,
}

impl Records {
    pub(super) fn read(
        &mut self,
        mut source: impl BufRead,
        index: usize,
        now: u64,
        limit: usize,
    ) -> io::Result<()> {
        let mut line = Vec::new();
        loop {
            line.clear();
            let len = source
                .by_ref()
                .take((MAX_WRITE_BYTES + 1) as u64)
                .read_until(b'\n', &mut line)?;
            if len == 0 {
                return Ok(());
            }
            if !line.ends_with(b"\n") {
                source.skip_until(b'\n')?;
                continue;
            }
            if len > MAX_WRITE_BYTES || len > limit {
                continue;
            }
            let Some(stamp) = timestamp(&line) else {
                continue;
            };
            if stamp > now || now - stamp >= RETENTION {
                continue;
            }
            self.sequence += 1;
            self.lines
                .insert((stamp, self.sequence), (index, line.clone()));
            self.bytes += len;
            while self.bytes > limit * 3 {
                if let Some((_, (_, oldest))) = self.lines.pop_first() {
                    self.bytes -= oldest.len();
                }
            }
        }
    }

    // A previous run may have folded an archive successfully but failed to
    // unlink it. Count exact copies so repeated events within it still survive.
    pub(super) fn merge_legacy(&mut self, legacy: Self) -> bool {
        if legacy.lines.is_empty() {
            return false;
        }
        let mut copies = HashMap::new();
        for (_, line) in self.lines.values() {
            *copies.entry(line.as_slice()).or_insert(0usize) += 1;
        }
        let mut additional = Vec::new();
        for ((stamp, _), record) in legacy.lines {
            if let Some(count) = copies.get_mut(record.1.as_slice()) {
                if *count > 0 {
                    *count -= 1;
                    continue;
                }
            }
            self.sequence += 1;
            additional.push(((stamp, self.sequence), record));
        }
        let imported = !additional.is_empty();
        self.lines.extend(additional);
        imported
    }

    pub(super) fn pack(
        mut self,
        limit: usize,
        due_cutoff: Option<u64>,
    ) -> ([Vec<u8>; 3], Option<u64>) {
        if let Some(cutoff) = due_cutoff {
            // Group a burst only when multiple further deadlines fall in
            // the next minute. Leave a lone nearby deadline exact.
            let end = cutoff.saturating_add(60_000);
            if let Some(&(first, _)) = self.lines.keys().next() {
                if first < end
                    && self
                        .lines
                        .range((first + 1, 0)..=(end, u64::MAX))
                        .next()
                        .is_some()
                {
                    self.lines = self.lines.split_off(&(end + 1, 0));
                }
            }
        }
        let mut files = [Vec::new(), Vec::new(), Vec::new()];
        let mut index = 0;
        let mut earliest = None;
        for ((stamp, _), (source, mut line)) in self.lines.into_iter().rev() {
            // A normal expiry leaves the rotation boundaries alone. Startup
            // and imports instead pack the newest records across all files.
            if due_cutoff.is_some() {
                index = source;
            } else if files[index].len() + line.len() > limit {
                index += 1;
                if index == files.len() {
                    break;
                }
            }
            earliest = Some(stamp);
            line.reverse();
            files[index].append(&mut line);
        }
        for file in &mut files {
            file.reverse();
        }
        (files, earliest)
    }
}
