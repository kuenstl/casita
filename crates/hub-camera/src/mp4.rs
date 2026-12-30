//! Writes MP4: the pieces that browsers play live and that recordings are
//! collected in, and the finished recording, in which a player can jump
//! about. Nothing is decoded; the camera's frames are only packed.

use std::collections::VecDeque;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::Range;

use bytes::Bytes;

/// No table of contents comes near this.
const MAX_TABLE_BYTES: u64 = 16 * 1024 * 1024;
/// The only track there is.
const TRACK: u32 = 1;
/// "This frame needs others", and the same said the other way round.
const NOT_KEY: u32 = 0x101_0000;
const KEY: u32 = 0x200_0000;
/// Units per second for the length of the whole.
const MOVIE_CLOCK: u32 = 1000;

/// What a player has to know about a video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Format {
    /// As browsers name it, e.g. `avc1.4d001e`.
    pub codec: String,
    pub width: u16,
    pub height: u16,
    /// Units per second in which frames are timed.
    pub clock: u32,
    /// The description of the video as it stands in an MP4 (`avc1`, `hvc1`).
    entry: Vec<u8>,
}

/// A picture as the camera sends it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub data: Vec<u8>,
    /// When it is shown, in units of [`Format::clock`].
    pub time: i64,
    /// Whether decoding can begin here.
    pub key: bool,
}

/// A piece of video: some frames that follow on the piece before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub bytes: Bytes,
    /// Starts with a key frame, so that decoding can begin here.
    pub key: bool,
    pub frames: u32,
}

fn boxed(name: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
    let size = 8 + parts.iter().map(|part| part.len()).sum::<usize>();
    let mut whole = Vec::with_capacity(size);
    whole.extend_from_slice(&(size as u32).to_be_bytes());
    whole.extend_from_slice(name);
    for part in parts {
        whole.extend_from_slice(part);
    }
    whole
}

fn numbers(all: &[u32]) -> Vec<u8> {
    all.iter().flat_map(|n| n.to_be_bytes()).collect()
}

fn number(bytes: &[u8], at: usize) -> Option<u32> {
    let field = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(field.try_into().ok()?))
}

/// Where the box called `name` lies directly inside `content`, head included.
fn locate(content: &[u8], name: &[u8; 4]) -> Option<Range<usize>> {
    let mut at = 0;
    loop {
        let size = number(content, at)? as usize;
        let end = at.checked_add(size).filter(|end| *end <= content.len())?;
        if size < 8 {
            return None;
        }
        if content[at + 4..at + 8] == *name {
            return Some(at..end);
        }
        at = end;
    }
}

/// The content of the box at the end of `path`.
fn find<'a>(mut content: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> {
    for name in path {
        content = &content[locate(content, name)?][8..];
    }
    Some(content)
}

/// ISO/IEC 14496-15, annex E: profile, compatible profiles with their bits
/// in reverse, tier and level, then the constraints without zeros at the end.
fn hevc_name(settings: &[u8]) -> Option<String> {
    let (profile, level) = (*settings.get(1)?, *settings.get(12)?);
    let space = ["", "A", "B", "C"][usize::from(profile >> 6)];
    let tier = if profile & 0x20 == 0 { 'L' } else { 'H' };
    let compatible = number(settings, 2)?.reverse_bits();
    let mut name = format!(
        "hvc1.{space}{}.{compatible:X}.{tier}{level}",
        profile & 0x1f
    );
    let constraints = &settings[6..12];
    let used = constraints
        .iter()
        .rposition(|byte| *byte != 0)
        .map_or(0, |last| last + 1);
    for byte in &constraints[..used] {
        name.push_str(&format!(".{byte:X}"));
    }
    Some(name)
}

impl Format {
    /// From the description of the video as it stands in an MP4. `None` for
    /// a format browsers are not offered.
    pub fn new(entry: Vec<u8>, clock: u32) -> Option<Self> {
        /// Of a description, before the boxes in it: size, picture size etc.
        const HEAD: usize = 8 + 78;
        let settings = |name| find(entry.get(HEAD..)?, &[name]);
        let codec = match entry.get(4..8)? {
            b"avc1" => {
                let [_, profile, limits, level, ..] = settings(b"avcC")? else {
                    return None;
                };
                format!("avc1.{profile:02x}{limits:02x}{level:02x}")
            }
            // Safari does not play `hev1`.
            b"hvc1" => hevc_name(settings(b"hvcC")?)?,
            _ => return None,
        };
        let size = number(&entry, 32)?;
        Some(Self {
            codec,
            width: (size >> 16) as u16,
            height: size as u16,
            clock,
            entry,
        })
    }

    /// What a player needs before the first piece.
    pub fn init(&self) -> Bytes {
        let empty = numbers(&[0, 0]);
        let tables = [
            boxed(b"stts", &[&empty]),
            boxed(b"stsc", &[&empty]),
            boxed(b"stsz", &[&numbers(&[0, 0, 0])]),
            boxed(b"stco", &[&empty]),
        ]
        .concat();
        let head = Head {
            formats: boxed(b"stsd", &[&numbers(&[0, 1]), &self.entry]),
            size: numbers(&[u32::from(self.width) << 16, u32::from(self.height) << 16]),
            clock: self.clock,
        };
        let pieces = boxed(b"trex", &[&numbers(&[0, TRACK, 1, 0, 0, 0])]);
        [
            boxed(b"ftyp", &[b"iso5", &numbers(&[512]), b"iso5iso6mp41"]),
            head.moov(0, &tables, &boxed(b"mvex", &[&pieces])),
        ]
        .concat()
        .into()
    }
}

/// What the live and the finished MP4 say the same way.
struct Head {
    /// The `stsd` box: the video's format.
    formats: Vec<u8>,
    /// Width and height, each in 65536ths.
    size: Vec<u8>,
    clock: u32,
}

impl Head {
    fn moov(&self, length: u32, tables: &[u8], more: &[u8]) -> Vec<u8> {
        /// Neither turned nor scaled.
        const MATRIX: [u32; 9] = [0x1_0000, 0, 0, 0, 0x1_0000, 0, 0, 0, 0x4000_0000];
        let matrix = numbers(&MATRIX);
        let clock = u64::from(self.clock.max(1));
        let shown = (u64::from(length) * u64::from(MOVIE_CLOCK) / clock) as u32;
        let mvhd = [
            numbers(&[0, 0, 0, MOVIE_CLOCK, shown, 0x1_0000, 0x100_0000, 0, 0]),
            matrix.clone(),
            numbers(&[0, 0, 0, 0, 0, 0, TRACK + 1]),
        ];
        // Shown, and part of the film.
        let tkhd = [
            numbers(&[3, 0, 0, TRACK, 0, shown, 0, 0, 0, 0]),
            matrix,
            self.size.clone(),
        ];
        // In an undetermined language.
        let mdhd = numbers(&[0, 0, 0, self.clock, length, 0x55c4_0000]);
        let hdlr = [&numbers(&[0, 0])[..], b"vide", &[0; 12], b"video\0"].concat();
        // The frames are in this file.
        let dref = [numbers(&[0, 1]), boxed(b"url ", &[&numbers(&[1])])].concat();
        let minf = boxed(
            b"minf",
            &[
                &boxed(b"vmhd", &[&numbers(&[1, 0, 0])]),
                &boxed(b"dinf", &[&boxed(b"dref", &[&dref])]),
                &boxed(b"stbl", &[&self.formats, tables]),
            ],
        );
        let mdia = boxed(
            b"mdia",
            &[&boxed(b"mdhd", &[&mdhd]), &boxed(b"hdlr", &[&hdlr]), &minf],
        );
        let trak = boxed(b"trak", &[&boxed(b"tkhd", &[&tkhd.concat()]), &mdia]);
        boxed(b"moov", &[&boxed(b"mvhd", &[&mvhd.concat()]), &trak, more])
    }
}

/// Gives frames the times at which they are decoded. They arrive in the
/// order for that, but only say when they are shown, and a camera may look
/// ahead: 0, 3, 1, 2. Browsers take uneven steps between decoding times for
/// a break in the video, so these are the same times in order (0, 1, 2, 3),
/// moved back as far as it takes.
#[derive(Debug, Default)]
struct Clockwork {
    /// Frames whose turn has not come, and the times of all of them in order.
    waiting: VecDeque<(i64, Frame)>,
    times: Vec<i64>,
    /// The latest times seen, to notice a frame that comes after a later one.
    recent: VecDeque<i64>,
    /// How many frames are held back: none until the camera looks ahead.
    ahead: usize,
    moved: i64,
    last: Option<i64>,
}

impl Clockwork {
    /// More than H.264 and H.265 allow.
    const LOOK_BACK: usize = 17;

    /// Takes a frame and the time it is shown. Returns the one whose turn it
    /// is, with the time it is decoded.
    fn push(&mut self, shown: i64, frame: Frame) -> Option<(i64, Frame)> {
        let later = self.recent.iter().filter(|time| **time > shown).count();
        self.ahead = self.ahead.max(later);
        if self.recent.len() == Self::LOOK_BACK {
            self.recent.pop_front();
        }
        self.recent.push_back(shown);
        self.waiting.push_back((shown, frame));
        let at = self.times.partition_point(|time| *time <= shown);
        self.times.insert(at, shown);
        (self.waiting.len() > self.ahead)
            .then(|| self.pop())
            .flatten()
    }

    fn pop(&mut self) -> Option<(i64, Frame)> {
        let (_, frame) = self.waiting.pop_front()?;
        let mut decoded = self.times.remove(0) + self.moved;
        if let Some(last) = self.last.filter(|last| decoded <= *last) {
            // The first time the camera looks ahead, or two frames at once.
            let next = last + self.step();
            self.moved += next - decoded;
            decoded = next;
        }
        self.last = Some(decoded);
        Some((decoded, frame))
    }

    /// The time between two frames.
    fn step(&self) -> i64 {
        let mut times: Vec<i64> = self.recent.iter().copied().collect();
        times.sort_unstable();
        let steps = times.windows(2).map(|pair| pair[1] - pair[0]);
        steps.filter(|step| *step > 0).min().unwrap_or(1)
    }
}

/// Packs frames into pieces.
#[derive(Debug)]
pub struct Packer {
    /// In units of the clock. A key frame always starts a new piece.
    length: i64,
    first: Option<i64>,
    clockwork: Clockwork,
    /// With the time each is decoded.
    waiting: Vec<(i64, Frame)>,
    pieces: u32,
}

impl Packer {
    /// Pieces are about half a second long.
    pub fn new(format: &Format) -> Self {
        Self {
            length: i64::from(format.clock / 2),
            first: None,
            clockwork: Clockwork::default(),
            waiting: Vec::new(),
            pieces: 0,
        }
    }

    /// Takes the next frame. Returns the piece before it, if that is
    /// complete: how long a frame lasts is only known from the one after.
    pub fn push(&mut self, frame: Frame) -> Option<Piece> {
        let first = *self.first.get_or_insert(frame.time);
        let (decoded, frame) = self.clockwork.push(frame.time - first, frame)?;
        self.add(decoded, frame)
    }

    fn add(&mut self, decoded: i64, frame: Frame) -> Option<Piece> {
        let begun = self.waiting.first().map(|(at, _)| *at);
        let complete = begun.is_some_and(|at| frame.key || decoded - at >= self.length);
        let piece = complete.then(|| self.pack(decoded));
        self.waiting.push((decoded, frame));
        piece
    }

    /// The frames that no piece has yet, the last with a made-up length.
    pub fn finish(&mut self) -> Option<Piece> {
        let (last, _) = self.waiting.last()?;
        let end = last + self.length / 5;
        Some(self.pack(end))
    }

    fn pack(&mut self, end: i64) -> Piece {
        let frames = std::mem::take(&mut self.waiting);
        let (start, key) = frames.first().map_or((end, false), |(at, f)| (*at, f.key));
        let first = self.first.unwrap_or(0);
        self.pieces += 1;
        let ends = frames.iter().skip(1).map(|(at, _)| *at).chain([end]);
        let rows: Vec<u32> = frames
            .iter()
            .zip(ends)
            .flat_map(|((at, frame), end)| {
                [
                    (end - at) as u32,
                    frame.data.len() as u32,
                    if frame.key { KEY } else { NOT_KEY },
                    // Shown earlier than decoded is negative.
                    (frame.time - first - at) as i32 as u32,
                ]
            })
            .collect();
        let moof = |offset: u32| {
            // Offsets count from here; each frame says all about itself.
            let run = [0x0100_0f01, frames.len() as u32, offset];
            let track = [
                boxed(b"tfhd", &[&numbers(&[0x2_0000, TRACK])]),
                boxed(b"tfdt", &[&numbers(&[0x100_0000]), &start.to_be_bytes()]),
                boxed(b"trun", &[&numbers(&run), &numbers(&rows)]),
            ];
            let head = boxed(b"mfhd", &[&numbers(&[0, self.pieces])]);
            boxed(b"moof", &[&head, &boxed(b"traf", &[&track.concat()])])
        };
        let mut bytes = moof(moof(0).len() as u32 + 8);
        let data: usize = frames.iter().map(|(_, frame)| frame.data.len()).sum();
        bytes.reserve(8 + data);
        bytes.extend_from_slice(&(data as u32 + 8).to_be_bytes());
        bytes.extend_from_slice(b"mdat");
        for (_, frame) in &frames {
            bytes.extend_from_slice(&frame.data);
        }
        Piece {
            bytes: bytes.into(),
            key,
            frames: frames.len() as u32,
        }
    }
}

/// What a file of pieces says about one frame.
struct Listed {
    length: u32,
    size: u32,
    key: bool,
    /// Shown so much later than decoded.
    delay: u32,
}

/// The frames of one piece, and where they begin, counted from its table.
fn listed(moof: &[u8]) -> Option<(u32, Vec<Listed>)> {
    let track = find(moof, &[b"traf"])?;
    let (head, run) = (find(track, &[b"tfhd"])?, find(track, &[b"trun"])?);
    let mut at = 8;
    let given = number(head, 0)?;
    let mut default = |bit: u32, length: usize| {
        let value = (given & bit != 0).then(|| number(head, at));
        at += if value.is_some() { length } else { 0 };
        value.flatten()
    };
    default(0x1, 8);
    default(0x2, 4);
    let (length, size, flags) = (default(0x8, 4), default(0x10, 4), default(0x20, 4));

    let given = number(run, 0)?;
    let count = number(run, 4)?;
    let mut at = 8;
    let mut next = |bit: u32| -> Option<Option<u32>> {
        if given & bit == 0 {
            return Some(None);
        }
        at += 4;
        Some(Some(number(run, at - 4)?))
    };
    let offset = next(0x1)??;
    let mut first_flags = next(0x4)?;
    // Whoever says nothing about each frame could claim any number of them.
    if given & 0xf00 == 0 && count > 1000 {
        return None;
    }
    let mut frames = Vec::new();
    for _ in 0..count {
        let (own_length, own_size) = (next(0x100)?, next(0x200)?);
        let own_flags = next(0x400)?;
        let flags = first_flags.take().or(own_flags).or(flags).unwrap_or(0);
        frames.push(Listed {
            length: own_length.or(length)?,
            size: own_size.or(size)?,
            key: flags & 0x1_0000 == 0,
            delay: next(0x800)?.unwrap_or(0),
        });
    }
    Some((offset, frames))
}

/// `(how many, value)` for each stretch of equal values.
fn stretches(values: impl Iterator<Item = u32>) -> Vec<u32> {
    let mut all: Vec<u32> = Vec::new();
    for value in values {
        match all.as_mut_slice() {
            [.., count, last] if *last == value => *count += 1,
            _ => all.extend([1, value]),
        }
    }
    all
}

fn unusable(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// Turns a file of pieces into one with a single table of contents at its
/// beginning, so that playing starts at once and can start anywhere. What a
/// power cut left incomplete at the end is dropped.
pub fn finish(mut pieces: impl Read + Seek, whole: impl Write) -> io::Result<()> {
    let end = pieces.seek(SeekFrom::End(0))?;
    let mut moov = None;
    let mut table: Option<(u64, Vec<u8>)> = None;
    let mut frames: Vec<Listed> = Vec::new();
    // Position, number of frames.
    let mut chunks: Vec<(u64, u64, u32)> = Vec::new();
    let mut at = 0;
    while at + 8 <= end {
        pieces.seek(SeekFrom::Start(at))?;
        let mut head = [0u8; 8];
        pieces.read_exact(&mut head)?;
        let [a, b, c, d, name @ ..] = head;
        let size = u64::from(u32::from_be_bytes([a, b, c, d]));
        if size < 8 || at + size > end {
            break;
        }
        if name == *b"moov" || name == *b"moof" {
            if size > MAX_TABLE_BYTES {
                return Err(unusable("a table of contents of absurd size"));
            }
            let mut content = vec![0; size as usize - 8];
            pieces.read_exact(&mut content)?;
            if name == *b"moov" {
                moov = Some(content);
            } else {
                table = Some((at, content));
            }
        } else if name == *b"mdat"
            && let Some((from, moof)) = table.take()
        {
            let (offset, mut piece) = listed(&moof).ok_or_else(|| unusable("a broken piece"))?;
            let start = from + u64::from(offset);
            let length = piece.iter().map(|frame| u64::from(frame.size)).sum();
            if start < at || start + length > at + size {
                return Err(unusable("a piece that points elsewhere"));
            }
            chunks.push((start, length, piece.len() as u32));
            frames.append(&mut piece);
        }
        at += size;
    }
    let moov = moov.ok_or_else(|| unusable("no video format"))?;
    if frames.is_empty() {
        return Err(unusable("no pictures"));
    }
    let (head, tables) = contents(&moov, &frames, &chunks).ok_or_else(|| unusable("no format"))?;
    let length = frames.iter().map(|f| u64::from(f.length)).sum::<u64>();
    let length = u32::try_from(length).map_err(|_| unusable("too long"))?;

    let ftyp = boxed(b"ftyp", &[b"isom", &numbers(&[512]), b"isomiso2mp41"]);
    let moov = |first: u64| -> Option<Vec<u8>> {
        let mut positions = vec![0, chunks.len() as u32];
        let mut position = first;
        for (_, length, _) in &chunks {
            positions.push(u32::try_from(position).ok()?);
            position += length;
        }
        u32::try_from(position).ok()?;
        let stco = boxed(b"stco", &[&numbers(&positions)]);
        Some(head.moov(length, &[&tables[..], &stco].concat(), b""))
    };
    let too_large = || unusable("too large");
    // The positions depend on the size of the table they are in.
    let first = moov(0).ok_or_else(too_large)?.len() + ftyp.len() + 8;
    let moov = moov(first as u64).ok_or_else(too_large)?;
    let data: u64 = chunks.iter().map(|(_, length, _)| length).sum();

    let mut whole = BufWriter::new(whole);
    whole.write_all(&ftyp)?;
    whole.write_all(&moov)?;
    whole.write_all(&(data as u32 + 8).to_be_bytes())?;
    whole.write_all(b"mdat")?;
    for (start, length, _) in chunks {
        pieces.seek(SeekFrom::Start(start))?;
        let copied = io::copy(&mut pieces.by_ref().take(length), &mut whole)?;
        if copied != length {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
    whole.flush()
}

/// What stays the same, and all tables but the positions.
fn contents(moov: &[u8], frames: &[Listed], chunks: &[(u64, u64, u32)]) -> Option<(Head, Vec<u8>)> {
    let track = find(moov, &[b"trak"])?;
    let tkhd = find(track, &[b"tkhd"])?;
    let mdhd = find(track, &[b"mdia", b"mdhd"])?;
    let stbl = find(track, &[b"mdia", b"minf", b"stbl"])?;
    let head = Head {
        formats: stbl[locate(stbl, b"stsd")?].to_vec(),
        size: tkhd.get(tkhd.len().checked_sub(8)?..)?.to_vec(),
        // Version 1 has longer dates before it.
        clock: number(mdhd, if *mdhd.first()? == 1 { 20 } else { 12 })?,
    };

    let table = |name, version: u32, rows: &[u32], each: usize| {
        let head = numbers(&[version << 24, (rows.len() / each) as u32]);
        boxed(name, &[&head, &numbers(rows)])
    };
    let mut tables = table(b"stts", 0, &stretches(frames.iter().map(|f| f.length)), 2);
    if frames.iter().any(|frame| frame.delay != 0) {
        let delays = stretches(frames.iter().map(|f| f.delay));
        tables.extend(table(b"ctts", 1, &delays, 2));
    }
    let keys = (1..).zip(frames).filter(|(_, frame)| frame.key);
    let keys: Vec<u32> = keys.map(|(at, _)| at).collect();
    tables.extend(table(b"stss", 0, &keys, 1));
    let sizes: Vec<u32> = frames.iter().map(|frame| frame.size).collect();
    tables.extend(boxed(
        b"stsz",
        &[&numbers(&[0, 0, sizes.len() as u32]), &numbers(&sizes)],
    ));
    // From which chunk on so many frames are in each.
    let mut rows: Vec<u32> = Vec::new();
    for (at, (_, _, count)) in (1..).zip(chunks) {
        if rows.last_chunk::<2>().is_none_or(|[last, _]| last != count) {
            rows.extend([at, *count, 1]);
        }
    }
    tables.extend(table(b"stsc", 0, &rows, 3));
    Some((head, tables))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Cursor;

    use super::*;

    fn entry(name: &[u8; 4], settings: &[u8; 4], content: &[u8]) -> Vec<u8> {
        let mut head = [0; 78];
        head[24..28].copy_from_slice(&[2, 128, 1, 104]);
        boxed(name, &[&head, &boxed(settings, &[content])])
    }

    pub fn format() -> Format {
        Format::new(entry(b"avc1", b"avcC", &[1, 0x4d, 0, 0x1e]), 1000).unwrap()
    }

    /// `(time, key)`; each has its number as content, once more than it says.
    fn pack(frames: &[(i64, bool)]) -> Vec<Piece> {
        let mut packer = Packer::new(&format());
        let frames = (1..).zip(frames).map(|(n, (time, key))| Frame {
            data: vec![n; usize::from(n)],
            time: *time,
            key: *key,
        });
        let mut pieces: Vec<Piece> = frames.filter_map(|frame| packer.push(frame)).collect();
        pieces.extend(packer.finish());
        pieces
    }

    fn rows(piece: &Piece) -> Vec<(u32, u32, bool, i32)> {
        let moof = find(&piece.bytes, &[b"moof"]).unwrap();
        let (offset, frames) = listed(moof).unwrap();
        assert_eq!(offset as usize, moof.len() + 16);
        let row = |f: &Listed| (f.length, f.size, f.key, f.delay as i32);
        frames.iter().map(row).collect()
    }

    #[test]
    fn a_piece_ends_after_half_a_second_or_before_a_key_frame() {
        let pieces = pack(&[
            (7000, true),
            (7250, false),
            (7500, false),
            (7600, true),
            (7700, false),
        ]);
        let about: Vec<_> = pieces.iter().map(|p| (p.key, p.frames)).collect();
        assert_eq!(about, [(true, 2), (false, 1), (true, 2)]);
        assert_eq!(rows(&pieces[0]), [(250, 1, true, 0), (250, 2, false, 0)]);
        assert_eq!(rows(&pieces[1]), [(100, 3, false, 0)]);
        // Counted from the first frame.
        let moof = find(&pieces[2].bytes, &[b"moof", b"traf", b"tfdt"]).unwrap();
        assert_eq!(moof[4..], 600i64.to_be_bytes());
        assert!(pieces[2].bytes.ends_with(&[4, 4, 4, 4, 5, 5, 5, 5, 5]));
    }

    #[test]
    fn frames_shown_in_another_order_are_decoded_at_even_steps() {
        let mut packer = Packer::new(&format());
        // As a camera that looks two frames ahead sends them.
        let order = [
            0, 3, 1, 2, 6, 4, 5, 9, 7, 8, 12, 10, 11, 15, 13, 14, 18, 16, 17,
        ];
        let mut times = Vec::new();
        for (at, n) in order.into_iter().enumerate() {
            let frame = Frame {
                data: vec![n],
                time: 5000 + i64::from(n) * 40,
                key: at == 0,
            };
            if let Some(piece) = packer.push(frame) {
                let moof = find(&piece.bytes, &[b"moof"]).unwrap();
                let tfdt = find(moof, &[b"traf", b"tfdt"]).unwrap();
                let mut decoded = i64::from_be_bytes(tfdt[4..].try_into().unwrap());
                for (length, _, _, delay) in rows(&piece) {
                    times.push((decoded, decoded + i64::from(delay)));
                    decoded += i64::from(length);
                }
            }
        }
        assert!(times.len() >= 10, "{times:?}");
        // Every frame is shown when it says.
        let shown: Vec<_> = times.iter().map(|(_, shown)| *shown).collect();
        let said: Vec<_> = order.iter().map(|n| i64::from(*n) * 40).collect();
        assert_eq!(shown, said[..shown.len()]);
        // A step of more than twice the one before is a break to a browser.
        // Once it is known how far the camera looks ahead, all are the same.
        let steps: Vec<_> = times.windows(2).map(|w| w[1].0 - w[0].0).collect();
        assert!(steps.windows(2).all(|w| w[1] <= 2 * w[0]), "{steps:?}");
        assert!(steps[4..].iter().all(|step| *step == 40), "{steps:?}");
    }

    #[test]
    fn the_format_is_named_as_browsers_do() {
        let named = |entry| Format::new(entry, 90_000).map(|format| format.codec);
        let format = format();
        assert_eq!(format.codec, "avc1.4d001e");
        assert_eq!((format.width, format.height), (640, 360));
        // As the P5D-5F-PV describes its main stream.
        let hevc = [1, 1, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 150, 0xf0];
        let name = named(entry(b"hvc1", b"hvcC", &hevc));
        assert_eq!(name.as_deref(), Some("hvc1.1.6.L150"));
        let hevc = [1, 0x22, 0x20, 0, 0, 0, 0xb0, 0, 1, 0, 0, 0, 93];
        let name = named(entry(b"hvc1", b"hvcC", &hevc));
        assert_eq!(name.as_deref(), Some("hvc1.2.4.H93.B0.0.1"));
        for other in [
            entry(b"mp4v", b"esds", &[0; 20]),
            entry(b"hvc1", b"hvcC", &hevc[..5]),
            entry(b"avc1", b"free", &[0; 20]),
            Vec::new(),
        ] {
            assert_eq!(named(other), None);
        }
    }

    fn finished(file: &[u8]) -> io::Result<Vec<u8>> {
        let mut whole = Vec::new();
        finish(Cursor::new(file), &mut whole).map(|()| whole)
    }

    /// A file of pieces, and how long it is without the last one.
    fn file() -> (Vec<u8>, usize) {
        let pieces = pack(&[
            (0, true),
            (250, false),
            (500, false),
            (750, true),
            (1000, false),
        ]);
        let mut file = format().init().to_vec();
        let mut before = 0;
        for piece in &pieces {
            before = file.len();
            file.extend_from_slice(&piece.bytes);
        }
        (file, before)
    }

    #[test]
    fn a_finished_file_lists_every_frame_once() {
        let whole = finished(&file().0).unwrap();
        let stbl = [b"moov", b"trak", b"mdia", b"minf", b"stbl"];
        let table = |name| {
            let table = find(find(&whole, &stbl).unwrap(), &[name]).unwrap();
            let all = table.as_chunks::<4>().0;
            all.iter()
                .skip(1)
                .map(|n| u32::from_be_bytes(*n))
                .collect::<Vec<_>>()
        };
        assert_eq!(table(b"stts"), [2, 4, 250, 1, 100]);
        assert_eq!(table(b"stss"), [2, 1, 4]);
        assert_eq!(table(b"stsz"), [0, 5, 1, 2, 3, 4, 5]);
        assert_eq!(table(b"stsc"), [3, 1, 2, 1, 2, 1, 1, 3, 2, 1]);
        let at = table(b"stco");
        assert_eq!(at[0], 3);
        for (at, content) in at[1..]
            .iter()
            .zip([&[1, 2, 2][..], &[3, 3, 3], &[4, 4, 4, 4, 5]])
        {
            assert!(whole[*at as usize..].starts_with(content));
        }
        assert!(find(&whole, &[b"moov", b"mvex"]).is_none());
        let mdhd = find(&whole, &[b"moov", b"trak", b"mdia", b"mdhd"]).unwrap();
        assert_eq!(
            (number(mdhd, 12), number(mdhd, 16)),
            (Some(1000), Some(1100))
        );
    }

    #[test]
    fn what_a_power_cut_left_is_finished_as_far_as_it_goes() {
        let (file, last) = file();
        let without_last = finished(&file[..last]).unwrap();
        for cut in [last + 3, last + 60, file.len() - 1] {
            assert_eq!(finished(&file[..cut]).unwrap(), without_last, "{cut}");
        }
        let init = format().init();
        for nothing in [&b""[..], b"cut short", &init, &file[init.len()..]] {
            assert!(finished(nothing).is_err());
        }
        // Whatever is in it, it ends.
        for at in 0..file.len() {
            let mut broken = file.clone();
            broken[at] ^= 0xff;
            let _ = finished(&broken);
        }
    }
}
