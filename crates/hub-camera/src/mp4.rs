//! Reads the MP4 that `ffmpeg` writes to a pipe, only as far as the hub
//! needs it: where a piece ends, whether decoding can begin there, and
//! what the video is.

use bytes::Bytes;

/// No part of the MP4 comes near this.
const MAX_BOX_BYTES: usize = 16 * 1024 * 1024;

/// A piece of video: some frames that follow on the piece before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub bytes: Bytes,
    /// Starts with a key frame, so that decoding can begin here.
    pub key: bool,
    pub frames: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Init {
    pub bytes: Bytes,
    /// The video's format as browsers name it, e.g. `avc1.4d001e`. `None`
    /// for one they are not offered.
    pub codec: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Part {
    /// What a player needs before the first piece.
    Init(Init),
    Piece(Piece),
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("what ffmpeg wrote is not the expected MP4")]
pub struct NotMp4;

/// Cuts `ffmpeg`'s output into its parts as the bytes arrive.
#[derive(Debug, Default)]
pub struct Cutter {
    buffer: Vec<u8>,
    init: Vec<u8>,
    /// The table of contents of the next piece.
    moof: Vec<u8>,
}

fn number(bytes: &[u8], at: usize) -> Option<u32> {
    let field = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(field.try_into().ok()?))
}

/// The content of the first box called `name` directly inside `content`.
fn find<'a>(mut content: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
    loop {
        let size = number(content, 0)? as usize;
        let inside = content.get(8..size)?;
        if content[4..8] == *name {
            return Some(inside);
        }
        content = &content[size..];
    }
}

/// Whether a piece starts with a key frame, and how many frames it has.
fn contents(moof: &[u8]) -> Option<(bool, u32)> {
    /// "This frame needs others."
    const NOT_KEY: u32 = 0x1_0000;
    let track = find(moof.get(8..)?, b"traf")?;
    let (header, run) = (find(track, b"tfhd")?, find(track, b"trun")?);
    let (given, run_given) = (number(header, 0)?, number(run, 0)?);
    let length = |given: u32, fields: &[(u32, usize)]| -> usize {
        let present = fields.iter().filter(|(bit, _)| given & bit != 0);
        present.map(|(_, length)| length).sum()
    };
    // After the number of frames; what is said of the first frame itself
    // goes before what is said of all.
    let first = 8 + length(run_given, &[(0x1, 4)]);
    let flags = if run_given & 0x4 != 0 {
        number(run, first)?
    } else if run_given & 0x400 != 0 {
        number(run, first + length(run_given, &[(0x100, 4), (0x200, 4)]))?
    } else if given & 0x20 != 0 {
        number(
            header,
            8 + length(given, &[(0x1, 8), (0x2, 4), (0x8, 4), (0x10, 4)]),
        )?
    } else {
        0
    };
    Some((flags & NOT_KEY == 0, number(run, 4)?))
}

/// Where the content of the box at `path` lies in `bytes`.
fn locate(bytes: &[u8], path: &[&[u8; 4]]) -> Option<std::ops::Range<usize>> {
    let mut inside = 0..bytes.len();
    for name in path {
        let mut at = inside.start;
        inside = loop {
            let size = number(&bytes[..inside.end], at)? as usize;
            let end = at.checked_add(size).filter(|end| *end <= inside.end)?;
            if size < 8 {
                return None;
            }
            if bytes[at + 4..at + 8] == **name {
                break at + 8..end;
            }
            at = end;
        };
    }
    Some(inside)
}

/// Reads the format from a `moov` box. H.265 is relabelled on the way:
/// `ffmpeg` calls it `hev1`, which Safari does not play, and `hvc1` differs
/// only in promising that the decoder's settings are in the box, which
/// they are.
fn name_codec(moov: &mut [u8]) -> Option<String> {
    /// Before the first description: version, flags and their number.
    const LIST_HEAD: usize = 8;
    /// Of a description, before the boxes in it: size, picture size etc.
    const HEAD: usize = 8 + 78;
    let list = locate(
        moov,
        &[b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsd"],
    )?;
    let start = list.start + LIST_HEAD;
    let size = number(&moov[..list.end], start)? as usize;
    let entry = moov.get_mut(start..start.checked_add(size)?)?;
    let settings = |name| {
        let boxes = entry.get(HEAD..)?;
        boxes.get(locate(boxes, &[name])?)
    };
    match entry.get(4..8)? {
        b"avc1" => {
            let [_, profile, limits, level, ..] = settings(b"avcC")? else {
                return None;
            };
            Some(format!("avc1.{profile:02x}{limits:02x}{level:02x}"))
        }
        b"hev1" | b"hvc1" => {
            let name = hevc_name(settings(b"hvcC")?)?;
            entry[4..8].copy_from_slice(b"hvc1");
            Some(name)
        }
        _ => None,
    }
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

impl Cutter {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Part>, NotMp4> {
        self.buffer.extend_from_slice(bytes);
        let mut parts = Vec::new();
        while let Some(size) = number(&self.buffer, 0) {
            let size = size as usize;
            if !(8..=MAX_BOX_BYTES).contains(&size) {
                return Err(NotMp4);
            }
            if self.buffer.len() < size {
                break;
            }
            let whole: Vec<u8> = self.buffer.drain(..size).collect();
            match &whole[4..8] {
                b"ftyp" => self.init = whole,
                b"moov" => {
                    let mut bytes = std::mem::take(&mut self.init);
                    let start = bytes.len();
                    bytes.extend_from_slice(&whole);
                    let codec = name_codec(&mut bytes[start..]);
                    parts.push(Part::Init(Init {
                        bytes: bytes.into(),
                        codec,
                    }));
                }
                b"moof" => self.moof = whole,
                b"mdat" => {
                    let (key, frames) = contents(&self.moof).ok_or(NotMp4)?;
                    let mut bytes = std::mem::take(&mut self.moof);
                    bytes.extend_from_slice(&whole);
                    parts.push(Part::Piece(Piece {
                        bytes: bytes.into(),
                        key,
                        frames,
                    }));
                }
                // An index at the end, and the like.
                _ => {}
            }
        }
        Ok(parts)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn boxed(name: &[u8; 4], content: &[u8]) -> Vec<u8> {
        let size = (content.len() as u32 + 8).to_be_bytes();
        [&size[..], name, content].concat()
    }

    fn numbers(all: &[u32]) -> Vec<u8> {
        all.iter().flat_map(|n| n.to_be_bytes()).collect()
    }

    /// As ffmpeg writes them: "not a key frame" for all, and an exception
    /// for the first if it is one.
    pub fn piece(key: bool, frames: u32, size: usize) -> Vec<u8> {
        let header = numbers(&[0x2_0038, 1, 6000, 900, 0x101_0000]);
        let run = if key {
            numbers(&[0x205, frames, 108, 0x200_0000, 900])
        } else {
            numbers(&[0x201, frames, 108, 900])
        };
        let track = [boxed(b"tfhd", &header), boxed(b"trun", &run)].concat();
        let moof = [boxed(b"mfhd", &[0; 8]), boxed(b"traf", &track)].concat();
        [boxed(b"moof", &moof), boxed(b"mdat", &vec![7; size])].concat()
    }

    pub fn init() -> Vec<u8> {
        [boxed(b"ftyp", b"iso5"), boxed(b"moov", b"tracks")].concat()
    }

    pub fn cut(bytes: &[u8]) -> Vec<Part> {
        Cutter::default().push(bytes).unwrap()
    }

    #[test]
    fn output_is_cut_wherever_the_bytes_happen_to_break() {
        let all = [
            init(),
            piece(true, 7, 100),
            piece(false, 8, 50),
            boxed(b"mfra", b""),
        ]
        .concat();
        let mut cutter = Cutter::default();
        let parts: Vec<Part> = all
            .chunks(3)
            .flat_map(|bytes| cutter.push(bytes).unwrap())
            .collect();
        let expected = |key, frames, size| {
            Part::Piece(Piece {
                bytes: piece(key, frames, size).into(),
                key,
                frames,
            })
        };
        assert_eq!(
            parts,
            [
                Part::Init(Init {
                    bytes: init().into(),
                    codec: None
                }),
                expected(true, 7, 100),
                expected(false, 8, 50)
            ]
        );
        assert_eq!(cut(&all), parts);
    }

    #[test]
    fn frames_may_carry_their_own_flags() {
        let moof = |run: &[u32]| {
            let track = [
                boxed(b"tfhd", &numbers(&[0, 1])),
                boxed(b"trun", &numbers(run)),
            ];
            boxed(b"moof", &boxed(b"traf", &track.concat()))
        };
        let run = |flags| [0xf01, 1, 108, 6000, 900, flags, 0];
        assert_eq!(contents(&moof(&run(0x200_0000))), Some((true, 1)));
        assert_eq!(contents(&moof(&run(0x101_0000))), Some((false, 1)));
        // Cut short.
        assert_eq!(contents(&moof(&run(0)[..4])), None);
        assert_eq!(contents(&[]), None);
    }

    #[test]
    fn anything_else_is_noticed() {
        for wrong in [&b"\xff\xd8\xff\xe0pretend"[..], &[0; 8]] {
            assert_eq!(Cutter::default().push(wrong), Err(NotMp4));
        }
        // A piece without its table.
        assert_eq!(Cutter::default().push(&boxed(b"mdat", b"")), Err(NotMp4));
    }

    /// A `moov` around one description of the video.
    fn moov(name: &[u8; 4], settings: &[u8; 4], content: &[u8]) -> Vec<u8> {
        let entry = [&[0; 78][..], &boxed(settings, content)].concat();
        let mut inner = [&[0, 0, 0, 0, 0, 0, 0, 1][..], &boxed(name, &entry)].concat();
        for name in [b"stsd", b"stbl", b"minf", b"mdia", b"trak"] {
            // Something else comes first, as in real files.
            inner = [boxed(b"free", b"x"), boxed(name, &inner)].concat();
        }
        boxed(b"moov", &inner)
    }

    #[test]
    fn the_format_is_named_as_browsers_do() {
        let codec = |moov: &[u8]| match cut(moov).remove(0) {
            Part::Init(init) => (init.codec, init.bytes),
            Part::Piece(_) => panic!("no init"),
        };
        let (name, _) = codec(&moov(b"avc1", b"avcC", &[1, 0x4d, 0, 0x1e, 0xff]));
        assert_eq!(name.as_deref(), Some("avc1.4d001e"));

        // As the P5D-5F-PV describes its main stream.
        let hevc = [1, 1, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 150, 0xf0];
        let (name, bytes) = codec(&moov(b"hev1", b"hvcC", &hevc));
        assert_eq!(name.as_deref(), Some("hvc1.1.6.L150"));
        assert_eq!(bytes, moov(b"hvc1", b"hvcC", &hevc));
        let hevc = [1, 0x22, 0x20, 0, 0, 0, 0xb0, 0, 1, 0, 0, 0, 93];
        let (name, _) = codec(&moov(b"hvc1", b"hvcC", &hevc));
        assert_eq!(name.as_deref(), Some("hvc1.2.4.H93.B0.0.1"));

        for other in [
            moov(b"mp4v", b"esds", &[0; 20]),
            moov(b"hev1", b"hvcC", &hevc[..5]),
            moov(b"avc1", b"free", &[0; 20]),
            boxed(b"moov", b"tracks"),
        ] {
            assert_eq!(codec(&other).0, None);
        }
    }
}
