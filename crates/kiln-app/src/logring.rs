//! The Logcat console's ring: compact rows, bounded by count and by bytes.

use std::collections::VecDeque;

use kiln_android::logcat::Entry;

/// Spec "Logcat": 200,000 entries per device...
pub const MAX_ROWS: usize = 200_000;
/// ...and at most 16 MB. With ~110 bytes of tag and message per line both can't hold; memory wins.
pub const MAX_BYTES: usize = 16 << 20;

/// One logcat line, 40 bytes plus its text. The uid is dropped: nothing filters on it.
pub struct LogRow {
    pub epoch_ms: u64,
    // Not drawn yet (the design has no pid column); kept for a pid filter after an app restart.
    #[expect(dead_code)]
    pub pid: u32,
    #[expect(dead_code)]
    pub tid: u32,
    pub level: u8,
    /// A later line of a joined message (a stack trace): drawn without time and tag.
    pub cont: bool,
    tag_len: u16,
    /// Tag, then message.
    text: Box<str>,
}

impl LogRow {
    pub fn new(e: Entry) -> Self {
        let mut tag_len = e.tag.len().min(u16::MAX as usize);
        while !e.tag.is_char_boundary(tag_len) {
            tag_len -= 1;
        }
        let mut text = String::with_capacity(tag_len + e.msg.len());
        text.push_str(&e.tag[..tag_len]);
        text.push_str(&e.msg);
        Self {
            epoch_ms: (e.epoch * 1000.).round().max(0.) as u64,
            pid: e.pid,
            tid: e.tid,
            level: u8::try_from(e.level).unwrap_or(b'?'),
            cont: false,
            tag_len: tag_len as u16,
            text: text.into_boxed_str(),
        }
    }

    pub fn tag(&self) -> &str {
        &self.text[..self.tag_len as usize]
    }

    pub fn msg(&self) -> &str {
        &self.text[self.tag_len as usize..]
    }

    /// Heap bytes of the text, rounded up to malloc's 16-byte quantum. The row itself is
    /// counted through the queue's capacity, which only grows.
    fn cost(&self) -> usize {
        self.text.len().next_multiple_of(16)
    }
}

#[derive(Default)]
pub struct LogRing {
    rows: VecDeque<LogRow>,
    bytes: usize,
    pub dropped: u64,
}

impl LogRing {
    /// Append, dropping the oldest rows until both limits hold again.
    pub fn push(&mut self, row: LogRow) {
        self.bytes += row.cost();
        self.rows.push_back(row);
        while self.rows.len() > MAX_ROWS || self.footprint() > MAX_BYTES {
            let Some(old) = self.rows.pop_front() else { break };
            self.bytes -= old.cost();
            self.dropped += 1;
        }
    }

    /// One row per line of a joined message, so the console keeps uniform rows.
    pub fn push_entry(&mut self, e: Entry) {
        if !e.msg.contains('\n') {
            return self.push(LogRow::new(e));
        }
        let lines: Vec<String> = e.msg.lines().map(str::to_string).collect();
        for (i, msg) in lines.into_iter().enumerate() {
            let mut row = LogRow::new(Entry { msg, uid: String::new(), tag: e.tag.clone(), ..e });
            row.cont = i > 0;
            self.push(row);
        }
    }

    /// What the ring holds in memory: every slot of the queue plus the text it points to.
    fn footprint(&self) -> usize {
        self.rows.capacity() * size_of::<LogRow>() + self.bytes
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn get(&self, ix: usize) -> Option<&LogRow> {
        self.rows.get(ix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(i: usize) -> Entry {
        // ~110 bytes of tag + message, like the measured emulator stream.
        Entry { epoch: 1797267612.157, uid: "u0_a149".into(), pid: 2020, tid: 2021, level: 'I', tag: "ActivityTaskManager".into(), msg: format!("{i:08} {}", "x".repeat(82)) }
    }

    #[test]
    fn row_is_compact_and_round_trips() {
        assert_eq!(size_of::<LogRow>(), 40);
        let r = LogRow::new(entry(7));
        assert_eq!(r.tag(), "ActivityTaskManager");
        assert!(r.msg().starts_with("00000007 x"));
        assert_eq!((r.epoch_ms, r.level), (1797267612157, b'I'));
    }

    #[test]
    fn bounded_by_bytes_and_rows() {
        let mut ring = LogRing::default();
        for i in 0..MAX_ROWS {
            ring.push(LogRow::new(entry(i)));
        }
        assert!(ring.footprint() <= MAX_BYTES);
        assert!(ring.dropped > 0);
        assert_eq!(ring.len() as u64 + ring.dropped, MAX_ROWS as u64);
        assert!(ring.get(0).unwrap().msg().starts_with(&format!("{:08}", ring.dropped)));

        // Tiny rows hit the row limit first.
        let mut ring = LogRing::default();
        for _ in 0..MAX_ROWS + 5 {
            ring.push(LogRow::new(Entry { tag: "T".into(), msg: String::new(), ..entry(0) }));
        }
        assert_eq!((ring.len(), ring.dropped), (MAX_ROWS, 5));
    }

    /// Footprint of a full ring. `cargo test -p kiln-app footprint -- --ignored --nocapture --test-threads 1`
    #[test]
    #[ignore]
    fn footprint_compact_ring() {
        let me = std::process::id();
        let before = kiln_proc::footprint(me).unwrap();
        let mut ring = LogRing::default();
        for i in 0..MAX_ROWS {
            ring.push(LogRow::new(entry(i)));
        }
        let after = kiln_proc::footprint(me).unwrap();
        println!("compact ring: {} rows, +{:.1} MB footprint", ring.len(), (after as f64 - before as f64) / 1048576.);
    }

    #[test]
    #[ignore]
    fn footprint_entry_ring() {
        let me = std::process::id();
        let before = kiln_proc::footprint(me).unwrap();
        let ring: VecDeque<Entry> = (0..MAX_ROWS).map(entry).collect();
        let after = kiln_proc::footprint(me).unwrap();
        println!("Entry ring: {} rows, +{:.1} MB footprint", ring.len(), (after as f64 - before as f64) / 1048576.);
    }

    #[test]
    fn joined_message_becomes_rows() {
        let mut ring = LogRing::default();
        ring.push_entry(Entry { msg: "boom\n\tat a.B.c(B.kt:3)".into(), ..entry(0) });
        assert_eq!(ring.len(), 2);
        assert!(!ring.get(0).unwrap().cont && ring.get(1).unwrap().cont);
        assert_eq!((ring.get(1).unwrap().tag(), ring.get(1).unwrap().msg()), ("ActivityTaskManager", "\tat a.B.c(B.kt:3)"));
    }
}
